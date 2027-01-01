// Editor part of the desktop workbench (builder B): editor tabs + breadcrumbs + Monaco (the editor
// component of VS Code), vendored in web/vendor/monaco/vs and loaded lazily with its AMD loader.
//
// * One text model per file (per VS Code window), one code editor + one diff editor instance; tabs
//   swap models and keep each tab's view state (scroll, cursor, folding) like VS Code.
// * Save (Ctrl+S) = fs.write. A source whose fs.read returns `hash` (the PC's own file services,
//   backend.js) saves with `baseHash` and gets E_CONFLICT when the file changed on disk (Compare /
//   Overwrite / Revert); a VS Code window re-reads the file (fs.read) first and asks before
//   overwriting a newer version.
// * VS Code's own diagnostics (diagnostics.list / diagnostics.changed) become Monaco markers;
//   Monaco's built-in TS/JS/JSON/CSS/HTML validation and language workers are switched off.
// * Diff editor for {diffWith: 'HEAD' | '~' (index)} via git.show, and {diffWith: 'disk'} (the file
//   on disk ↔ the unsaved text) via fs.read. Upload/Get (M4 §12.4, desktop app): 'sync:<stream>'
//   (another PC's upload) and 'sync:<stream>:merged' (the merge preview) via sync.preview, and the
//   banner "LAPTOP-A uploaded a newer version · 5 min ago [Compare] [Get]" (the unsaved-changes
//   banner of another device wins). A Graph file (scm.js): 'range:<left>..<right>[|<old path>]'
//   (rangeRef of gitgraph.js), both sides via git.show and read-only: "a.js (1a2b3c4^ ↔ 1a2b3c4)".
// * Pictures (images.js, imageview.js; files of the file services only): an ordinary 'file' tab whose
//   document has state 'image' and `picture` instead of a text model; Monaco is not loaded for it. An
//   SVG is a picture too until "Open as Text", a line is asked for, or it has unsaved text. A changed
//   picture (HEAD, index, a Graph file) is shown before / after instead of in the diff editor.
// * Per VS Code window an editor group (tabs, MRU, closed stack) — switching windows swaps groups.
// * With a shared wb.state (a folder opened through the file services) the tabs and the view state
//   (cursor, scroll) live in the folder's state document, and the tabs are live (Mirror): another
//   device's opened / closed / reordered tabs appear here at once (tabsync.js merge; a tab with
//   unsaved changes here is kept), and with "Follow Active Editor of Other Devices" (per device, on
//   by default) this window shows the editor another device chose, at the line it was at. Each
//   device keeps its own layout, cursor and scroll; nothing is asked and the focus stays here.
// * Hot exit (wb.can('buffers')): unsaved text is backed up with buffer.put (2 s after typing, and at
//   once when the window loses focus); this client's backups come back silently, another device's
//   are offered (Restore / Discard) when the file is opened.

import { h, setChildren, store, debounce, basename, copyText, fmtBytes, relTime, OS } from '../ui.js';
import { registerDirtySource } from '../editor.js';
import * as connModule from '../conn.js';
import { ci, fileIcon, notify, dialog, progressBar, pathKey, relativeTo, kbBoxes, MONACO_BASE, contextMenu, actionBtn } from './base.js';
import { createTabStrip, tabContextMenu, createBreadcrumbs } from './tabs.js';
import { loadSyncLib } from './c-common.js';
import { parseRangeRef, shortRev } from './gitgraph.js';
import { STATE_TABS_MAX, tabKey, isLocalRef, parseTabsDoc, tabsSig, sharedDoc, reconcileTabs } from './tabsync.js';
import { imageTypeOf, typeName, createPicture } from '../images.js';
import { createImageView } from '../imageview.js';

export const THEME = 'termpocket-dark-modern';

/* ======================================================================== Monaco loader */

let monacoPromise = null;

/** Load Monaco once (AMD loader from web/vendor/monaco/vs) → Promise<monaco>. */
export function loadMonaco() {
  if (monacoPromise) return monacoPromise;
  monacoPromise = new Promise((resolve, reject) => {
    const boot = () => {
      const req = window.require;
      if (!req || typeof req.config !== 'function') { reject(new Error('Monaco AMD loader did not initialise')); return; }
      req.config({ paths: { vs: MONACO_BASE } });
      req(['vs/editor/editor.main'], (mod) => {
        const monaco = window.monaco || mod;
        try { setupMonaco(monaco); } catch (err) { console.warn('[wb] Monaco setup', err); }
        refineGrammars(monaco).catch((err) => console.warn('[wb] grammar refinement', err)).then(() => resolve(monaco));
      }, (err) => reject(new Error(`Monaco failed to load: ${err && err.message ? err.message : err}`)));
    };
    if (window.require && typeof window.require.config === 'function' && window.require.toUrl) { boot(); return; }
    const s = document.createElement('script');
    s.src = `${MONACO_BASE}/loader.js`;
    s.async = true;
    s.onload = boot;
    s.onerror = () => reject(new Error('The Monaco editor is not installed on the PC (web/vendor/monaco). Run "npm install" (or "npm run vendor") in agent/.'));
    document.head.append(s);
  });
  monacoPromise.catch(() => { monacoPromise = null; });
  return monacoPromise;
}

function setupMonaco(monaco) {
  // Only the base editor worker (word suggestions, diff, links): language services are off, so
  // their big workers (ts.worker is ~7 MB) are never downloaded.
  const env = self.MonacoEnvironment;
  const orig = env && typeof env.getWorker === 'function' ? env.getWorker.bind(env) : null;
  self.MonacoEnvironment = {
    getWorker(id, label) {
      if (orig) return orig(id, 'editorWorkerService');
      return new Worker(`${MONACO_BASE}/editor/editor.worker.js`);
    },
  };
  void 0;
  const L = monaco.languages;
  const off = (obj, keys) => Object.fromEntries(keys.map((k) => [k, false]));
  const tsLike = L.typescript || monaco.typescript;
  try {
    for (const d of [tsLike && tsLike.javascriptDefaults, tsLike && tsLike.typescriptDefaults]) {
      if (!d) continue;
      d.setDiagnosticsOptions({ noSemanticValidation: true, noSyntaxValidation: true, noSuggestionDiagnostics: true });
      if (d.setModeConfiguration) {
        d.setModeConfiguration(off(null, ['completionItems', 'hovers', 'documentSymbols', 'definitions', 'references', 'documentHighlights',
          'rename', 'diagnostics', 'documentRangeFormattingEdits', 'signatureHelp', 'onTypeFormattingEdits', 'codeActions', 'inlayHints']));
      }
    }
  } catch (err) { console.warn('[wb] ts defaults', err); }
  try {
    const json = (L.json || monaco.json);
    const d = json && json.jsonDefaults;
    if (d) {
      d.setDiagnosticsOptions({ validate: false, allowComments: true, schemas: [], enableSchemaRequest: false });
      if (d.setModeConfiguration) {
        d.setModeConfiguration({ ...off(null, ['documentFormattingEdits', 'documentRangeFormattingEdits', 'completionItems', 'hovers', 'documentSymbols', 'colors', 'foldingRanges', 'diagnostics', 'selectionRanges']), tokens: true });
      }
    }
  } catch (err) { console.warn('[wb] json defaults', err); }
  try {
    const css = (L.css || monaco.css);
    for (const d of [css && css.cssDefaults, css && css.scssDefaults, css && css.lessDefaults]) {
      if (!d) continue;
      if (d.setOptions) d.setOptions({ ...(d.options || {}), validate: false });
      if (d.setModeConfiguration) {
        d.setModeConfiguration(off(null, ['completionItems', 'hovers', 'documentSymbols', 'definitions', 'references', 'documentHighlights',
          'rename', 'colors', 'foldingRanges', 'diagnostics', 'selectionRanges', 'documentFormattingEdits', 'documentRangeFormattingEdits']));
      }
    }
  } catch (err) { console.warn('[wb] css defaults', err); }
  try {
    const html = (L.html || monaco.html);
    for (const d of [html && html.htmlDefaults, html && html.handlebarDefaults, html && html.razorDefaults]) {
      if (!d || !d.setModeConfiguration) continue;
      d.setModeConfiguration(off(null, ['completionItems', 'hovers', 'documentSymbols', 'links', 'documentHighlights', 'rename', 'colors',
        'foldingRanges', 'diagnostics', 'selectionRanges', 'documentFormattingEdits', 'documentRangeFormattingEdits']));
    }
  } catch (err) { console.warn('[wb] html defaults', err); }

  monaco.editor.defineTheme(THEME, DARK_MODERN);
}

/**
 * Monarch's JS/TS grammar has one "keyword" class; VS Code's TextMate grammar colours control flow
 * (if/return/import…) purple and function names yellow. Re-register both languages with those two
 * distinctions (everything else is Monaco's own grammar).
 */
const CONTROL_KEYWORDS = ['break', 'case', 'catch', 'continue', 'default', 'do', 'else', 'finally', 'for', 'if', 'return',
  'switch', 'throw', 'try', 'while', 'import', 'export', 'from', 'await', 'yield', 'with'];
async function refineGrammars(monaco) {
  for (const id of ['javascript', 'typescript']) {
    const def = monaco.languages.getLanguages().find((l) => l.id === id);
    if (!def || typeof def.loader !== 'function') continue;
    const mod = await def.loader();
    if (!mod || !mod.language || !mod.language.tokenizer || !Array.isArray(mod.language.tokenizer.common)) continue;
    const base = mod.language;
    const common = base.tokenizer.common.slice();
    const word = { cases: { '@controlKeywords': 'keyword.flow', '@keywords': 'keyword', '@default': 'identifier' } };
    const call = { cases: { '@controlKeywords': 'keyword.flow', '@keywords': 'keyword', '@default': 'function' } };
    common.splice(0, 1, [/#?[a-z_$][\w$]*(?=\s*(?:<[^<>()]*>)?\s*\()/, call], [/#?[a-z_$][\w$]*/, word]);
    const language = { ...base, controlKeywords: CONTROL_KEYWORDS, tokenizer: { ...base.tokenizer, common } };
    if (mod.conf) monaco.languages.setLanguageConfiguration(id, mod.conf);
    monaco.languages.setMonarchTokensProvider(id, language);
  }
}

/** VS Code "Dark Modern" for Monaco (Dark+ token colours on Dark Modern chrome). */
const DARK_MODERN = {
  base: 'vs-dark',
  inherit: true,
  rules: [
    { token: '', foreground: 'CCCCCC' },
    { token: 'comment', foreground: '6A9955' },
    { token: 'keyword', foreground: '569CD6' },
    { token: 'keyword.flow', foreground: 'C586C0' },
    { token: 'keyword.control', foreground: 'C586C0' },
    { token: 'string', foreground: 'CE9178' },
    { token: 'string.escape', foreground: 'D7BA7D' },
    { token: 'string.key.json', foreground: '9CDCFE' },
    { token: 'string.value.json', foreground: 'CE9178' },
    { token: 'number', foreground: 'B5CEA8' },
    { token: 'regexp', foreground: 'D16969' },
    { token: 'type', foreground: '4EC9B0' },
    { token: 'type.identifier', foreground: '4EC9B0' },
    { token: 'identifier', foreground: '9CDCFE' },
    { token: 'variable', foreground: '9CDCFE' },
    { token: 'variable.predefined', foreground: '4FC1FF' },
    { token: 'variable.parameter', foreground: '9CDCFE' },
    { token: 'constant', foreground: '4FC1FF' },
    { token: 'predefined', foreground: 'DCDCAA' },
    { token: 'function', foreground: 'DCDCAA' },
    { token: 'annotation', foreground: 'DCDCAA' },
    { token: 'delimiter', foreground: 'D4D4D4' },
    { token: 'operator', foreground: 'D4D4D4' },
    { token: 'tag', foreground: '569CD6' },
    { token: 'metatag', foreground: '569CD6' },
    { token: 'attribute.name', foreground: '9CDCFE' },
    { token: 'attribute.value', foreground: 'CE9178' },
    { token: 'attribute.value.number', foreground: 'B5CEA8' },
    { token: 'attribute.value.unit', foreground: 'B5CEA8' },
    { token: 'attribute.value.hex', foreground: 'CE9178' },
    { token: 'tag.css', foreground: 'D7BA7D' },
    { token: 'tag.scss', foreground: 'D7BA7D' },
    { token: 'attribute.name.css', foreground: '9CDCFE' },
    { token: 'key', foreground: '9CDCFE' },
    { token: 'keyword.md', foreground: '569CD6', fontStyle: 'bold' },
    { token: 'keyword.table.header.md', foreground: '569CD6' },
    { token: 'strong', fontStyle: 'bold' },
    { token: 'emphasis', fontStyle: 'italic' },
    { token: 'string.link.md', foreground: 'CE9178' },
    { token: 'variable.md', foreground: '3794FF' },
    { token: 'variable.source.md', foreground: 'CE9178' },
    { token: 'invalid', foreground: 'F44747' },
  ],
  colors: {
    'editor.background': '#1F1F1F',
    'editor.foreground': '#CCCCCC',
    'editorLineNumber.foreground': '#6E7681',
    'editorLineNumber.activeForeground': '#CCCCCC',
    'editorCursor.foreground': '#AEAFAD',
    'editor.selectionBackground': '#264F78',
    'editor.inactiveSelectionBackground': '#3A3D41',
    'editor.selectionHighlightBackground': '#ADD6FF26',
    'editor.wordHighlightBackground': '#575757B8',
    'editor.wordHighlightStrongBackground': '#004972B8',
    'editor.findMatchBackground': '#9E6A03',
    'editor.findMatchHighlightBackground': '#EA5C0055',
    'editor.lineHighlightBorder': '#282828',
    'editor.lineHighlightBackground': '#00000000',
    'editorIndentGuide.background1': '#404040',
    'editorIndentGuide.activeBackground1': '#707070',
    'editorWhitespace.foreground': '#E3E4E229',
    'editorBracketHighlight.foreground1': '#FFD700',
    'editorBracketHighlight.foreground2': '#DA70D6',
    'editorBracketHighlight.foreground3': '#179FFF',
    'editorBracketMatch.background': '#0064001A',
    'editorBracketMatch.border': '#888888',
    'editorError.foreground': '#F14C4C',
    'editorWarning.foreground': '#CCA700',
    'editorInfo.foreground': '#3794FF',
    'editorGutter.addedBackground': '#2EA043',
    'editorGutter.modifiedBackground': '#0078D4',
    'editorGutter.deletedBackground': '#F85149',
    'editorOverviewRuler.border': '#010409',
    'editorWidget.background': '#202020',
    'editorWidget.border': '#313131',
    'editorWidget.foreground': '#CCCCCC',
    'editorSuggestWidget.background': '#202020',
    'editorSuggestWidget.border': '#454545',
    'editorSuggestWidget.selectedBackground': '#04395E',
    'editorHoverWidget.background': '#202020',
    'editorHoverWidget.border': '#454545',
    'editorStickyScroll.background': '#1F1F1F',
    'editorStickyScrollHover.background': '#2A2D2E',
    'editorGroupHeader.tabsBackground': '#181818',
    'focusBorder': '#0078D4',
    'foreground': '#CCCCCC',
    'widget.shadow': '#0000005C',
    'input.background': '#313131',
    'input.border': '#3C3C3C',
    'input.foreground': '#CCCCCC',
    'input.placeholderForeground': '#989898',
    'inputOption.activeBackground': '#2489DB82',
    'inputOption.activeBorder': '#2488DB',
    'inputValidation.errorBackground': '#5A1D1D',
    'inputValidation.errorBorder': '#BE1100',
    'list.activeSelectionBackground': '#04395E',
    'list.activeSelectionForeground': '#FFFFFF',
    'list.hoverBackground': '#2A2D2E',
    'list.highlightForeground': '#2AAAFF',
    'list.focusOutline': '#0078D4',
    'quickInput.background': '#222222',
    'quickInput.foreground': '#CCCCCC',
    'quickInputList.focusBackground': '#04395E',
    'pickerGroup.border': '#3C3C3C',
    'menu.background': '#1F1F1F',
    'menu.foreground': '#CCCCCC',
    'menu.selectionBackground': '#0078D4',
    'menu.selectionForeground': '#FFFFFF',
    'menu.separatorBackground': '#454545',
    'menu.border': '#454545',
    'scrollbar.shadow': '#000000',
    'scrollbarSlider.background': '#79797966',
    'scrollbarSlider.hoverBackground': '#646464B3',
    'scrollbarSlider.activeBackground': '#BFBFBF66',
    'peekView.border': '#3794FF',
    'peekViewEditor.background': '#1F1F1F',
    'peekViewResult.background': '#1F1F1F',
    'peekViewTitle.background': '#252526',
    'diffEditor.insertedTextBackground': '#9CCC2C33',
    'diffEditor.removedTextBackground': '#FF000033',
    'diffEditor.insertedLineBackground': '#9BB95533',
    'diffEditor.removedLineBackground': '#FF000033',
    'diffEditor.diagonalFill': '#CCCCCC33',
    'textLink.foreground': '#4DAAFC',
    'textLink.activeForeground': '#4DAAFC',
    'badge.background': '#616161',
    'badge.foreground': '#F8F8F8',
    'button.background': '#0078D4',
    'button.foreground': '#FFFFFF',
    'button.hoverBackground': '#026EC1',
    'keybindingLabel.foreground': '#CCCCCC',
    'minimap.selectionHighlight': '#264F78',
  },
};

/* ================================================================= languages / helpers */

const VSCODE_TO_MONACO = {
  jsonc: 'json', json5: 'json', jsonl: 'json', shellscript: 'shell', javascriptreact: 'javascript',
  typescriptreact: 'typescript', dotenv: 'ini', properties: 'ini', ignore: 'plaintext', log: 'plaintext',
  'git-commit': 'plaintext', 'git-rebase': 'plaintext', dockercompose: 'yaml', vue: 'html', 'django-html': 'html',
  jinja: 'html', 'cuda-cpp': 'cpp', c: 'cpp', makefile: 'plaintext', 'code-text-binary': 'plaintext', csv: 'plaintext',
  xsl: 'xml', svg: 'xml', toml: 'ini', terraform: 'hcl', 'search-result': 'plaintext', snippets: 'json',
};
const LANG_NAMES = {
  javascript: 'JavaScript', typescript: 'TypeScript', javascriptreact: 'JavaScript JSX', typescriptreact: 'TypeScript JSX',
  json: 'JSON', jsonc: 'JSON with Comments', jsonl: 'JSON Lines', markdown: 'Markdown', html: 'HTML', css: 'CSS', scss: 'SCSS',
  less: 'Less', python: 'Python', powershell: 'PowerShell', shellscript: 'Shell Script', yaml: 'YAML', plaintext: 'Plain Text',
  php: 'PHP', sql: 'SQL', bat: 'Batch', xml: 'XML', ignore: 'Ignore', dotenv: 'Dotenv', ini: 'Ini', csharp: 'C#', cpp: 'C++',
  c: 'C', java: 'Java', go: 'Go', rust: 'Rust', dockerfile: 'Docker', log: 'Log', properties: 'Properties', ruby: 'Ruby',
  'git-commit': 'Git Commit Message', lua: 'Lua', perl: 'Perl', r: 'R', swift: 'Swift', kotlin: 'Kotlin', dart: 'Dart',
  graphql: 'GraphQL', handlebars: 'Handlebars', vue: 'Vue', toml: 'TOML', makefile: 'Makefile', csv: 'CSV', svg: 'SVG',
  'code-text-binary': 'Binary',
};
export function languageName(id) {
  if (!id) return 'Plain Text';
  return LANG_NAMES[id] || id.charAt(0).toUpperCase() + id.slice(1);
}

function monacoLanguage(monaco, vscodeId, path) {
  const known = new Set(monaco.languages.getLanguages().map((l) => l.id));
  const id = VSCODE_TO_MONACO[vscodeId] || vscodeId;
  if (id && known.has(id)) return id;
  const base = basename(path).toLowerCase();
  const ext = base.includes('.') ? base.slice(base.lastIndexOf('.')) : '';
  for (const l of monaco.languages.getLanguages()) {
    if ((l.filenames || []).some((f) => f.toLowerCase() === base)) return l.id;
    if (ext && (l.extensions || []).some((e) => e.toLowerCase() === ext)) return l.id;
  }
  return 'plaintext';
}

const norm = (t) => String(t ?? '').replace(/\r\n?/g, '\n');
function hashKey(s) {
  let x = 2166136261;
  for (let i = 0; i < s.length; i++) { x ^= s.charCodeAt(i); x = Math.imul(x, 16777619); }
  return (x >>> 0).toString(36);
}

const NOT_FOUND_RE = /not found|ENOENT|does not exist|FileNotFound|EntryNotFound/i;

/** A diff ref of Upload/Get: 'sync:<stream>' (theirs) or 'sync:<stream>:merged' → {stream, which}, else null. */
function parseSyncRef(ref) {
  if (typeof ref !== 'string' || !ref.startsWith('sync:')) return null;
  const merged = ref.endsWith(':merged');
  const stream = ref.slice(5, merged ? -7 : undefined);
  return stream ? { stream, which: merged ? 'merged' : 'theirs' } : null;
}
/** The /ws frame limit is 16 MiB (server.js MAX_PAYLOAD): a bigger frame closes the socket. */
const MAX_SAVE_JSON = 15 * 1024 * 1024;
const BUFFER_MAX_BYTES = 4 * 1024 * 1024; // buffer.put limit per file (services §3.12)
const BACKUP_DELAY_MS = 2000;
const VIEWSTATE_MAX = 200;
// Live tabs of a shared folder (Mirror).
const SHARED_WRITE_MS = 50; // tab changes are coalesced this long, then sent at once
const FOLLOW_WAIT_MS = 250; // another device's active editor is followed after this (the newest wins)
const TYPING_MS = 2000; // … but not while this editor has focus and was typed in this recently
const BUSY_RETRY_MS = 200; // a tab drag / Ctrl+Tab / Save dialog here: try again this much later
const SCROLL_INPUT_MS = 1500; // a scroll this soon after input on the editor is the user's

/**
 * A cursor change made by the user (typing, clicks, undo / redo, commands) — not by code
 * (setPosition 'api', a view state 'restoreState', a new model 'viewModel', an edit made elsewhere).
 */
const userMove = (e) => !!e && !['api', 'restoreState', 'viewModel'].includes(e.source)
  && !(e.source === 'modelChange' && e.reason !== 5 && e.reason !== 6); // CursorChangeReason Undo / Redo

/** UTF-8 byte length of a string (without building the bytes). */
function utf8Length(s) {
  let n = 0;
  for (let i = 0; i < s.length; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) n += 1;
    else if (c < 0x800) n += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length) { n += 4; i++; } else n += 3;
  }
  return n;
}
/**
 * The JSON string of `s` is over `max` bytes as sent (UTF-8). JSON.stringify keeps non-ASCII text
 * as is, so its .length (UTF-16 units) undercounts: 6 M CJK characters are 18 MB on the wire.
 */
function jsonBytesOver(s, max) {
  const json = JSON.stringify(String(s));
  if (json.length > max) return true;
  if (json.length * 3 <= max) return false;
  return utf8Length(json) > max;
}
function overBufferLimit(s) {
  if (s.length > BUFFER_MAX_BYTES) return true;
  if (s.length * 3 <= BUFFER_MAX_BYTES) return false;
  return utf8Length(s) > BUFFER_MAX_BYTES;
}

/**
 * This client's origin id for buffer.put (D17): conn.js's originId() (one per browser profile /
 * desktop WebView); the same localStorage key when that module does not provide it.
 */
const ORIGIN_RE = /^[A-Za-z0-9_-]{8,64}$/;
let localOrigin = '';
function originId() {
  try {
    if (typeof connModule.originId === 'function') {
      const o = connModule.originId();
      if (typeof o === 'string' && ORIGIN_RE.test(o)) return o;
    }
  } catch { /* fall back */ }
  if (localOrigin) return localOrigin;
  try {
    const saved = localStorage.getItem('termpocket.origin');
    if (saved && ORIGIN_RE.test(saved)) { localOrigin = saved; return saved; }
  } catch { /* storage blocked */ }
  const abc = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-';
  const bytes = new Uint8Array(16);
  if (globalThis.crypto && typeof globalThis.crypto.getRandomValues === 'function') globalThis.crypto.getRandomValues(bytes);
  else for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  localOrigin = [...bytes].map((b) => abc[b & 63]).join('');
  try { localStorage.setItem('termpocket.origin', localOrigin); } catch { /* storage blocked: per session */ }
  return localOrigin;
}

/* ===================================================================== editor service */

/**
 * @param wb  the workbench API (shell.js)
 * @param part  the editor part element
 */
export function createEditorService(wb, part) {
  const groups = new Map(); // windowKey → {tabs, activeKey, mru, closed}
  const docs = new Map(); // `${winKey}|${pathKey}` → Doc
  const diffOrig = new Map(); // tab key → {model, state, error}, or {pictures: [before, after], pictureView} of a picture
  const activeListeners = new Set();
  const tabsListeners = new Set();
  // wb.editors.onDirtyChange (H5): the set of unsaved documents changed; one call per animation frame.
  const dirtyListeners = new Set();
  let dirtyRaf = 0;
  function dirtyChanged() {
    if (dirtyRaf || !dirtyListeners.size) return;
    dirtyRaf = requestAnimationFrame(() => {
      dirtyRaf = 0;
      const paths = currentDirtyDocs().map((d) => d.path);
      for (const fn of [...dirtyListeners]) { try { fn(paths); } catch (err) { console.error(err); } }
    });
  }
  let monaco = null;
  let codeEditor = null;
  let diffEditor = null;
  let imageView = null; // the picture viewer (made with the first picture)
  let noPictures = false; // an older PC: it cannot send pictures (asked again after a reconnect)
  let shown = null; // {kind: 'code'|'diff'|'image'|'placeholder'|'none', key}
  let followPc = store.get('wb.followPc', false) === true;
  // A shared folder: follow the active editor other devices choose (per device, on by default).
  let followDevices = store.get('wb.followDevices', true) !== false;
  let wordWrap = store.get('wb.wordWrap', 'off') === 'on' ? 'on' : 'off';
  let minimap = store.get('wb.minimap', true) !== false;
  let history = [];
  let histIdx = -1;
  let navigating = false;

  /* ------------------------------------------------------------- source capabilities */
  // A VS Code window (source-vscode.js) or the PC's own file services (backend.js). Every behaviour
  // of the file services is guarded, so a VS Code window behaves exactly as before. One source per
  // workbench: the VS Code check is fixed for the service's life.
  const can = (cap) => typeof wb.can === 'function' && wb.can(cap);
  const VSC = typeof wb.can !== 'function' || wb.can('vscode');
  const conn = wb.app && wb.app.conn;
  const buffersOn = () => can('buffers') && !!wb.windowId;
  /** wb.state when it is the folder's shared state document (tabs + view state), else null. */
  const sharedState = () => (wb.state && wb.state.shared === true && typeof wb.state.get === 'function' ? wb.state : null);
  let stateReady = false; // the shared document has been read (never write it before: it would wipe the tabs)
  // Fixed for the service's life like VSC (wb.state is made before the editor service).
  const SHARED = !VSC && !!sharedState();
  /** The Follow toggle of this source: VS Code on the PC, or the other devices of a shared folder. */
  const following = () => (VSC ? followPc : SHARED && followDevices);

  // Live tabs of a shared folder (Mirror): see "tabs in the folder's state document" below.
  let lastShared = null; // the folder's `editors` as last applied or written here (parseTabsDoc)
  let lastSharedSig = '';
  let localActive = false; // the user chose the active editor on this device since lastShared
  let sharedTimer = 0; // a write of this device's tabs is coming (SHARED_WRITE_MS)
  let pendingRemote = null; // {device}: another device's tab change, merged once this device is idle
  let remoteTimer = 0;
  let closing = 0; // closeTab waiting for its Save dialog / the save
  let follow = null; // {key}: another device's active editor, shown after FOLLOW_WAIT_MS
  let followTimer = 0;
  let awaitingShow = false; // the active tab (the shown one was closed there) waits for its follow
  let showLater = false; // a follow while the workbench was hidden: shown when it is visible again
  let lastInput = 0; // keys / pointer / wheel on the editor
  let pointerDown = false;
  let settingView = false; // a model / view state being put into the code editor by code
  const machineName = () => {
    try {
      // The source's own name of the place first (the server copy: "the server copy").
      const own = wb.source && typeof wb.source.hostName === 'function' ? wb.source.hostName() : '';
      if (own) return String(own);
    } catch { /* fall back */ }
    try {
      const n = wb.app && typeof wb.app.machineName === 'function' ? wb.app.machineName() : '';
      if (n) return String(n);
    } catch { /* fall back */ }
    return (conn && conn.info && conn.info.hostname) || 'the PC';
  };

  /* ---------------------------------------------------------------------------- DOM */
  const strip = createTabStrip({
    onActivate: (key) => activate(key, { focus: true }),
    onClose: (key) => closeTab(key),
    onPin: (key) => pin(key),
    onReorder: (from, to, after) => reorder(from, to, after),
    onContext: (key, x, y) => tabMenu(key, x, y),
  });
  const followBtn = actionBtn('eye', VSC ? 'Follow the Active Editor of VS Code on the PC' : 'Follow the Active Editor of Other Devices', () => setFollow(!following()));
  const actions = h('div', { class: 'wb-editor-actions' },
    VSC ? actionBtn('link-external', 'Open in VS Code on the PC', () => openOnPc()) : null,
    VSC || SHARED ? followBtn : null,
    actionBtn('ellipsis', 'More Actions...', (e) => moreMenu(e.currentTarget)));
  const pictureBtn = actionBtn('open-preview', 'Open as Picture', () => openAsPicture());
  pictureBtn.hidden = true;
  actions.prepend(pictureBtn);
  const title = h('div', { class: 'wb-editor-title' }, strip.el, actions);
  const crumbs = createBreadcrumbs(wb, { onPick: (p) => open(p, { preview: true }) });
  const progress = progressBar();
  // Editor notification bar (unsaved changes from another device; the file changed on disk).
  const banner = h('div', { class: 'wb-editor-banner', role: 'status', hidden: true });
  const host = h('div', { class: 'wb-editor-host' });
  const codeHost = h('div', { class: 'wb-monaco', hidden: true });
  const diffHost = h('div', { class: 'wb-monaco diff', hidden: true });
  const imageHost = h('div', { class: 'wb-image', hidden: true });
  const placeholder = h('div', { class: 'wb-editor-placeholder', hidden: true });
  host.append(codeHost, diffHost, imageHost, placeholder);
  imageHost.addEventListener('focusin', () => part.classList.add('focused'));
  imageHost.addEventListener('focusout', () => part.classList.remove('focused'));
  const group = h('div', { class: 'wb-editor-group' }, title, crumbs.el, h('div', { class: 'wb-editor-progress' }, progress.el), banner, host);
  const watermark = h('div', { class: 'wb-watermark' });
  part.append(group, watermark);
  host.addEventListener('contextmenu', (e) => { if (e.target === host || e.target === placeholder) e.preventDefault(); });
  // Input on the editor: a follow waits while someone types here; a scroll after it is the user's.
  const noteInput = () => { lastInput = Date.now(); };
  host.addEventListener('keydown', noteInput, true);
  host.addEventListener('pointerdown', () => { noteInput(); pointerDown = true; }, true);
  host.addEventListener('wheel', noteInput, { capture: true, passive: true });
  host.addEventListener('touchstart', noteInput, { capture: true, passive: true });
  window.addEventListener('pointerup', () => { pointerDown = false; }, true);
  window.addEventListener('pointercancel', () => { pointerDown = false; }, true);

  // Unsaved edits that are backed up on the PC (hot exit) do not block a reload: they come back.
  registerDirtySource(() => [...docs.values()].some((d) => d.dirty && !(buffersOn() && d.model && !d.model.isDisposed() && d.backedUpVersion === d.model.getAlternativeVersionId())));

  /* --------------------------------------------------------------------- group state */
  function grp(key = wb.windowKey) {
    const k = key || '';
    let g = groups.get(k);
    if (!g) {
      g = { key: k, tabs: [], activeKey: null, mru: [], closed: [] };
      // Reopen the editors this window had before the page was reloaded (contents load on activation).
      // A folder with a shared state document gets its tabs from there instead (restoreSharedTabs).
      const saved = k && !(sharedState() && k === (wb.windowKey || '')) ? store.get(`wb.editors.${k}`, null) : null;
      fillTabs(g, saved);
      groups.set(k, g);
    }
    return g;
  }
  /**
   * Add the tabs of a saved `{tabs:[{path, ref?, preview?}], active}` (wb.editors.<key> shape).
   * shared: the folder's document, whose compares with another device's own text ('disk', Upload/Get)
   * mean nothing here.
   */
  function fillTabs(g, saved, { shared = false } = {}) {
    if (!saved || typeof saved !== 'object' || !Array.isArray(saved.tabs)) return;
    for (const t of saved.tabs.slice(0, STATE_TABS_MAX)) {
      if (!t || typeof t.path !== 'string' || !t.path) continue;
      const ref = typeof t.ref === 'string' && t.ref ? t.ref : null;
      if (shared && ref && isLocalRef(ref)) continue;
      const key = ref ? diffTabKey(t.path, ref) : fileTabKey(t.path);
      if (g.tabs.some((x) => x.key === key)) continue;
      g.tabs.push({ key, kind: ref ? 'diff' : 'file', path: t.path, ref, preview: !!t.preview });
    }
    if (!g.activeKey || !g.tabs.some((t) => t.key === g.activeKey)) {
      g.activeKey = g.tabs.some((t) => t.key === saved.active) ? saved.active : (g.tabs[0] ? g.tabs[0].key : null);
    }
    g.mru = g.activeKey ? [g.activeKey, ...g.tabs.map((t) => t.key).filter((x) => x !== g.activeKey)] : [];
  }
  const tabsDoc = (g) => ({
    v: 1,
    tabs: g.tabs.slice(0, STATE_TABS_MAX).map((t) => ({ path: t.path, ref: t.ref || undefined, preview: t.preview || undefined })),
    active: g.tabs.slice(0, STATE_TABS_MAX).some((t) => t.key === g.activeKey) ? g.activeKey : null,
  });
  // wb.editors.<key> in localStorage: every group but the one of a shared folder (writeShared).
  const persistLocal = debounce(() => {
    const st = sharedState();
    const cur = wb.windowKey || '';
    for (const g of groups.values()) {
      if (!g.key || (st && g.key === cur)) continue;
      const { tabs, active } = tabsDoc(g);
      store.set(`wb.editors.${g.key}`, { tabs, active });
    }
  }, 500);
  function persistTabs() {
    persistLocal();
    if (sharedState() && stateReady && !sharedTimer) sharedTimer = setTimeout(writeShared, SHARED_WRITE_MS);
  }
  const docKey = (path, winKey = wb.windowKey) => `${winKey || ''}|${pathKey(path)}`;
  const fileTabKey = (path) => tabKey(path, null);
  const diffTabKey = (path, ref) => tabKey(path, ref);

  /* ---------------------------------------------------------------------- open */

  /**
   * open(path, {line, column, preview = true, diffWith, focus = true, pinned}) → Promise<void>
   */
  async function open(path, opts = {}) {
    if (!path) return;
    const g = grp();
    const ref = opts.diffWith ? String(opts.diffWith) : null;
    const key = ref ? diffTabKey(path, ref) : fileTabKey(path);
    const preview = opts.pinned ? false : opts.preview !== false;
    let tab = g.tabs.find((t) => t.key === key);
    if (tab) {
      if (!preview && tab.preview) tab.preview = false;
    } else {
      tab = { key, kind: ref ? 'diff' : 'file', path, ref, preview };
      const replace = preview ? g.tabs.find((t) => t.preview && !isTabDirty(t)) : null;
      if (replace) {
        const i = g.tabs.indexOf(replace);
        g.tabs.splice(i, 1, tab);
        releaseTab(replace);
      } else {
        const ai = g.tabs.findIndex((t) => t.key === g.activeKey);
        g.tabs.splice(ai >= 0 ? ai + 1 : g.tabs.length, 0, tab);
      }
    }
    await activate(key, { focus: opts.focus !== false, line: opts.line, column: opts.column });
  }

  /**
   * remote: another device's choice (a follow): never focused, no Go Back entry, not this device's
   * choice of active editor, and the tab left keeps its view state here without writing it to the
   * folder; while the workbench is hidden the tab is shown once it is visible again.
   */
  async function activate(key, { focus = false, line, column, fromNav = false, remote = false } = {}) {
    const g = grp();
    const tab = g.tabs.find((t) => t.key === key);
    if (!tab) return;
    saveViewState({ shared: !remote });
    g.activeKey = key;
    g.mru = [key, ...g.mru.filter((k) => k !== key)];
    if (!remote) {
      localActive = true;
      awaitingShow = false; // shown just below
      if (follow) cancelFollow();
      if (!fromNav && !navigating) pushHistory(tab);
      if (line && tab.kind === 'file' && !isPlainPicture(tab.path)) noteSharedLine(tab.path, line, column);
    }
    renderTabs();
    emitActive();
    if (remote && !wb.visible) { showLater = true; renderCrumbs(tab); return; }
    await showTab(tab, { focus: remote ? false : focus, line, column, remote });
  }

  function pushHistory(tab) {
    const entry = { key: tab.key, path: tab.path, ref: tab.ref, winKey: wb.windowKey };
    const cur = history[histIdx];
    if (cur && cur.key === entry.key && cur.winKey === entry.winKey) return;
    history = history.slice(0, histIdx + 1);
    history.push(entry);
    if (history.length > 60) history.shift();
    histIdx = history.length - 1;
  }
  async function navigate(d) {
    let i = histIdx + d;
    while (i >= 0 && i < history.length) {
      const e = history[i];
      if (e.winKey === wb.windowKey) {
        histIdx = i;
        navigating = true;
        try {
          if (grp().tabs.some((t) => t.key === e.key)) await activate(e.key, { focus: true, fromNav: true });
          else await open(e.path, { preview: false, diffWith: e.ref || undefined });
        } finally { navigating = false; }
        return;
      }
      i += d;
    }
  }

  /* ---------------------------------------------------------------------- docs */

  function getDoc(path, { create = true } = {}) {
    const k = docKey(path);
    let d = docs.get(k);
    if (!d && create) {
      d = { key: k, path, winKey: wb.windowKey, state: 'new', model: null, meta: null, original: '', savedVersion: 0, dirty: false, readOnly: false, error: '', viewState: null, loading: null, subs: [] };
      docs.set(k, d);
    }
    return d;
  }

  async function ensureMonaco() {
    if (monaco) return monaco;
    monaco = await loadMonaco();
    return monaco;
  }

  function loadDoc(d) {
    if (d.state === 'ready' || d.state === 'binary' || d.state === 'large') return Promise.resolve(d);
    if (d.loading) return d.loading;
    d.state = 'loading';
    const done = progress.start();
    d.loading = (async () => {
      try {
        const [m, r0] = await Promise.all([ensureMonaco(), wb.call('fs.read', { path: d.path })]);
        // Closed while loading (and maybe reopened as a new doc): never touch the newer doc's model.
        if (docs.get(d.key) !== d) return d;
        const r = r0 || {};
        const { content, ...meta } = r;
        d.meta = meta;
        // The file services answer with `hash`: saves then go through fs.write {baseHash} (E_CONFLICT).
        d.hashed = Object.prototype.hasOwnProperty.call(r, 'hash');
        if (r.path && pathKey(r.path) === pathKey(d.path)) d.path = r.path;
        if (r.binary) { d.state = 'binary'; return d; }
        if (r.truncated && !content) { d.state = 'large'; return d; }
        createDocModel(m, d, String(content ?? ''), r.languageId);
        d.readOnlyReason = readOnlyReasonOf(d, r);
        d.readOnly = !!d.readOnlyReason;
        d.state = 'ready';
        if (r.isDirty && VSC) notify(`${basename(d.path)} has unsaved changes in VS Code on the PC. You are seeing its current text; saving here saves it on the PC.`, { severity: 'info' });
        if (d.readOnlyReason) notify(d.readOnlyReason, { severity: 'warning' });
        refreshMarkers(d);
      } catch (err) {
        d.state = 'error';
        d.error = err && err.message ? err.message : String(err);
      } finally {
        d.loading = null;
        done();
      }
      return d;
    })();
    return d.loading;
  }

  /** Why an fs.read answer is read-only here ('' = editable): only a part of it, or a legacy encoding. */
  function readOnlyReasonOf(d, r) {
    if (r.truncated) return `${basename(d.path)} is larger than 2 MB: only the first part is shown, read-only.`;
    if (r.encoding === 'windows-1252') {
      return VSC ? `${basename(d.path)} is not UTF-8 (Windows 1252): it is shown read-only so its characters are not damaged. Edit it in VS Code on the PC.`
        : 'This file uses a legacy encoding (Windows-1252) and is read-only here.';
    }
    return '';
  }
  /**
   * A re-read (refresh, revert) of an editable document found a file that must be read-only here (it
   * grew past 2 MB, or is no longer UTF-8): lock it, so saving never writes back only a part of it.
   */
  function lockIfReadOnly(d, r) {
    const why = readOnlyReasonOf(d, r);
    if (!why || d.readOnly) return;
    d.readOnly = true;
    d.readOnlyReason = why;
    if (codeEditor && codeEditor.getModel() === d.model) codeEditor.updateOptions({ readOnly: true, readOnlyMessage: { value: why } });
    if (diffEditor) {
      const dm = diffEditor.getModel();
      if (dm && dm.modified === d.model) diffEditor.getModifiedEditor().updateOptions({ readOnly: true });
    }
    renderTabsSoon();
    notify(why, { severity: 'warning' });
  }

  /** The text model of a document (one per file and window), clean at `text`. */
  function createDocModel(m, d, text, languageId) {
    const uri = m.Uri.from({ scheme: 'termpocket', authority: hashKey(d.winKey || 'none'), path: `/${d.path.replace(/\\/g, '/').replace(/^\/+/, '')}` });
    const existing = m.editor.getModel(uri);
    if (existing) existing.dispose();
    d.model = m.editor.createModel(text, monacoLanguage(m, languageId, d.path), uri);
    d.original = norm(text);
    d.savedVersion = d.model.getAlternativeVersionId();
    d.subs.push(d.model.onDidChangeContent(() => onDocEdited(d)));
  }

  function onDocEdited(d) {
    const dirty = !!(d.model && d.model.getAlternativeVersionId() !== d.savedVersion);
    if (dirty !== d.dirty) {
      d.dirty = dirty;
      // Editing a preview editor pins it (VS Code).
      if (dirty) for (const t of grp(d.winKey).tabs) if (t.preview && t.path && pathKey(t.path) === pathKey(d.path)) t.preview = false;
      if (!dirty) d.diskChanged = false;
      renderTabsSoon();
      dirtyChanged();
    }
    if (dirty) scheduleBackup(d);
    emitActiveSoon();
  }

  function isTabDirty(t) {
    if (t.kind === 'diff' && parseRangeRef(t.ref)) return false; // a Graph file: committed versions only
    const d = t.path ? docs.get(docKey(t.path, t.winKey)) : null;
    return !!(d && d.dirty);
  }

  /**
   * Remember what is on disk (fs.read / fs.write answer of the file services): the hash the next save
   * sends as baseHash. Called for EVERY read of an open document, or the next save would raise a
   * false conflict.
   */
  function noteDisk(d, r) {
    if (!d || !r || typeof r !== 'object') return;
    if (!d.meta) d.meta = {};
    if (Object.prototype.hasOwnProperty.call(r, 'hash')) { d.meta.hash = r.hash; d.hashed = true; }
    for (const k of ['mtime', 'size', 'encoding', 'languageId']) if (r[k] !== undefined) d.meta[k] = r[k];
  }

  /** Re-read a clean document from the PC (tab brought to front / workbench shown / fs.changed). */
  async function refreshIfClean(d) {
    if (!d || d.state !== 'ready' || d.dirty || d.saving) return;
    if (d.refreshing) { d.refreshAgain = true; return; } // changed again while reading: read once more
    d.refreshing = true;
    d.refreshAgain = false;
    try {
      const r = await wb.call('fs.read', { path: d.path });
      if (!r || r.binary || !d.model || d.model.isDisposed() || d.saving) return;
      if (norm(r.content) === d.original) { noteDisk(d, r); return; }
      // Typed while the read was running: the text on disk is newer than the one this doc was loaded
      // from. Keep the hash (a save must raise the conflict) and say so.
      if (d.dirty) { setDiskChanged(d, true); return; }
      lockIfReadOnly(d, r);
      applyExternal(d, String(r.content ?? ''));
      noteDisk(d, r);
    } catch { /* keep what we have */ } finally {
      d.refreshing = false;
      if (d.refreshAgain) { d.refreshAgain = false; refreshIfClean(d); }
    }
  }
  function applyExternal(d, text) {
    const m = d.model;
    m.pushEditOperations([], [{ range: m.getFullModelRange(), text }], () => null);
    m.pushStackElement();
    d.original = norm(text);
    d.savedVersion = m.getAlternativeVersionId();
    d.diskChanged = false;
    onDocEdited(d);
  }
  function setDiskChanged(d, on) {
    if (!!d.diskChanged === !!on) return;
    d.diskChanged = !!on;
    renderTabsSoon();
    emitActiveSoon();
  }

  /* --------------------------------------------------------------------- showing */

  let showSeq = 0;
  /** remote: a follow (another device's choice): a file switch shows where that device was in it. */
  async function showTab(tab, { focus, line, column, remote = false } = {}) {
    const my = ++showSeq;
    showLater = false;
    awaitingShow = false;
    renderCrumbs(tab);
    if (tab.kind === 'diff') {
      const range = parseRangeRef(tab.ref);
      if (range) await showRangeDiff(tab, range, my, { focus, line, column });
      else await showDiff(tab, my, { focus, line, column });
      return;
    }
    const d = getDoc(tab.path);
    if (line || d.dirty) d.asText = true; // a search result in an SVG, or its restored unsaved text
    if (wantsPicture(d)) { showPicture(tab, d, { focus }); return; }
    releasePicture(d);
    if (d.state !== 'ready') {
      showPlaceholder('loading');
      await loadDoc(d);
      if (my !== showSeq) return;
    }
    if (d.state !== 'ready') { showPlaceholder(d.state, d); renderTabs(); return; }
    await ensureCodeEditor();
    if (my !== showSeq) return;
    showHost(codeHost);
    if (codeEditor.getModel() !== d.model) {
      settingView = true;
      try {
        codeEditor.setModel(d.model);
        if (remote && !line && sharedViewOf(d)) restoreSharedViewState(d, { follow: true });
        else if (d.viewState) codeEditor.restoreViewState(d.viewState);
        else if (!line) restoreSharedViewState(d);
      } finally { settingView = false; }
    }
    codeEditor.updateOptions({ readOnly: d.readOnly, readOnlyMessage: d.readOnly ? { value: d.readOnlyReason || 'Read-only' } : undefined });
    shown = { kind: 'code', key: tab.key };
    codeEditor.layout();
    if (line) {
      revealPos(codeEditor, line, column);
      // Opened here at a line (a search result, a problem …): where a following device shows it.
      if (!remote) { d.viewMoved = true; saveSharedViewState(d); }
    }
    if (focus) codeEditor.focus();
    renderTabs();
    emitActive();
    renderBanner();
    refreshIfClean(d);
  }

  async function showDiff(tab, my, { focus, line, column }) {
    if (comparesPictures(tab)) {
      const before = tab.ref === '~' || tab.ref === ':0' ? 'Index' : tab.ref;
      showPictureDiff(tab, [
        { path: tab.path, ref: tab.ref, label: before, missing: `There is no such picture in ${before}: it was added.` },
        { path: tab.path, ref: null, label: 'Working Tree', missing: 'The picture was deleted.' },
      ], { focus });
      return;
    }
    if (diffOrig.has(tab.key) && diffOrig.get(tab.key).pictures) releaseDiff(tab.key); // renamed: no picture any more
    showPlaceholder('loading');
    const d = getDoc(tab.path);
    const done = progress.start();
    try {
      await ensureMonaco();
      let o = diffOrig.get(tab.key);
      if (!o || o.state === 'error') {
        const mine = { state: 'loading', model: null, promise: null };
        diffOrig.set(tab.key, mine);
        mine.promise = (async () => {
          try {
            const r = await readOriginal(tab);
            if (diffOrig.get(tab.key) !== mine) return; // the tab was closed meanwhile: no orphan model
            mine.model = monaco.editor.createModel(r.text, monacoLanguage(monaco, null, tab.path));
            mine.binary = r.binary;
            mine.state = 'ready';
          } catch (err) {
            mine.state = 'error';
            mine.error = err && err.message ? err.message : String(err);
            throw err;
          }
        })();
        o = mine;
      } else if (tab.ref === 'disk' && o.state === 'ready' && o.model) {
        // "The file on disk" changes: compare against what is there now.
        const cur = o;
        readOriginal(tab).then((r) => {
          if (diffOrig.get(tab.key) === cur && cur.model && !cur.model.isDisposed() && cur.model.getValue() !== r.text) cur.model.setValue(r.text);
        }).catch(() => { /* keep the last text */ });
      }
      // A second showTab while the first is still fetching waits for the same original model.
      if (o.state === 'loading') await o.promise;
      if (diffOrig.get(tab.key) !== o || !o.model) { done(); return; }
      if (d.state !== 'ready') await loadDoc(d);
      if (d.state === 'error' && /not found|ENOENT|does not exist|FileNotFound|EntryNotFound/i.test(d.error)) {
        // Deleted in the working tree: compare against an empty, read-only model.
        if (!d.model) {
          d.model = monaco.editor.createModel('', o.model.getLanguageId());
          d.state = 'ready';
          d.readOnly = true;
          d.deleted = true;
          d.original = '';
          d.savedVersion = d.model.getAlternativeVersionId();
        }
      }
    } catch (err) {
      const o = diffOrig.get(tab.key);
      if (o) { o.state = 'error'; o.error = err.message; }
      done();
      if (my === showSeq) showPlaceholder('error', { error: err.message, path: tab.path, retry: () => showTab(tab, { focus }) });
      return;
    }
    done();
    if (my !== showSeq) return;
    if (d.state !== 'ready') { showPlaceholder(d.state, d); return; }
    ensureDiffEditor();
    showHost(diffHost);
    const o = diffOrig.get(tab.key);
    diffEditor.setModel({ original: o.model, modified: d.model });
    diffEditor.getModifiedEditor().updateOptions({ readOnly: d.readOnly });
    shown = { kind: 'diff', key: tab.key };
    diffEditor.layout();
    if (line) revealPos(diffEditor.getModifiedEditor(), line, column);
    if (focus) diffEditor.getModifiedEditor().focus();
    renderTabs();
    emitActive();
    renderBanner();
  }

  function ensureDiffEditor() {
    if (diffEditor) return;
    diffEditor = monaco.editor.createDiffEditor(diffHost, {
      ...baseOptions(), originalEditable: false, renderSideBySide: true, enableSplitViewResizing: true,
      ignoreTrimWhitespace: true, renderIndicators: true, renderMarginRevertIcon: false, automaticLayout: true,
    });
    wireEditor(diffEditor.getModifiedEditor(), true);
  }

  /**
   * A file of a Graph row (diffWith rangeRef()): the left side at `left` (the old path of a rename),
   * the right side at `right`, both from git.show and read-only; a side that does not exist there
   * (an added / deleted file, a root commit's parent) is empty. No document of the file is used.
   */
  async function showRangeDiff(tab, range, my, { focus, line, column }) {
    if (comparesPictures(tab)) {
      showPictureDiff(tab, [
        { path: range.oldPath || tab.path, ref: range.left, label: shortRev(range.left), missing: 'The picture was added.' },
        { path: tab.path, ref: range.right, label: shortRev(range.right), missing: 'The picture was deleted.' },
      ], { focus });
      return;
    }
    if (diffOrig.has(tab.key) && diffOrig.get(tab.key).pictures) releaseDiff(tab.key);
    showPlaceholder('loading');
    const done = progress.start();
    try {
      await ensureMonaco();
      let o = diffOrig.get(tab.key);
      if (!o || o.state === 'error') {
        const mine = { state: 'loading', model: null, modModel: null, promise: null };
        diffOrig.set(tab.key, mine);
        mine.promise = (async () => {
          try {
            const show = async (path, ref) => {
              const r = await wb.call('git.show', { path, ref });
              return { text: r && r.exists !== false && !r.binary ? String(r.content ?? '') : '', binary: !!(r && r.binary) };
            };
            const [a, b] = await Promise.all([show(range.oldPath || tab.path, range.left), show(tab.path, range.right)]);
            if (diffOrig.get(tab.key) !== mine) return; // the tab was closed meanwhile: no orphan models
            const lang = monacoLanguage(monaco, null, tab.path);
            mine.model = monaco.editor.createModel(a.text, lang);
            mine.modModel = monaco.editor.createModel(b.text, lang);
            mine.binary = a.binary || b.binary;
            mine.state = 'ready';
          } catch (err) {
            mine.state = 'error';
            mine.error = err && err.message ? err.message : String(err);
            throw err;
          }
        })();
        o = mine;
      }
      // A second showTab while the first is still fetching waits for the same models.
      if (o.state === 'loading') await o.promise;
      if (diffOrig.get(tab.key) !== o || !o.model || !o.modModel) { done(); return; }
    } catch (err) {
      const o = diffOrig.get(tab.key);
      if (o) { o.state = 'error'; o.error = err.message; }
      done();
      if (my === showSeq) showPlaceholder('error', { error: err.message, path: tab.path, retry: () => showTab(tab, { focus }) });
      return;
    }
    done();
    if (my !== showSeq) return;
    const o = diffOrig.get(tab.key);
    if (o.binary && noPictures && imageTypeOf(tab.path)) { showPlaceholder('binary', { path: tab.path }); return; }
    ensureDiffEditor();
    showHost(diffHost);
    diffEditor.setModel({ original: o.model, modified: o.modModel });
    diffEditor.getModifiedEditor().updateOptions({ readOnly: true });
    shown = { kind: 'diff', key: tab.key };
    diffEditor.layout();
    if (line) revealPos(diffEditor.getModifiedEditor(), line, column);
    if (focus) diffEditor.getModifiedEditor().focus();
    renderTabs();
    emitActive();
    renderBanner();
  }

  /**
   * The original (left) side of a diff tab → {text, binary}: git.show for 'HEAD' / '~' (index) / a
   * ref, fs.read for 'disk' (the file as it is on the PC now, against the unsaved text here). Reading
   * the disk side also takes its hash: after comparing, saving overwrites what was compared.
   */
  async function readOriginal(tab) {
    const sref = parseSyncRef(tab.ref);
    if (sref) {
      // Another PC's upload (theirs) or the merge preview, in the PC's line endings (sync.preview).
      const r = await wb.call('sync.preview', { path: tab.path, stream: sref.stream, which: sref.which });
      return { text: r && r.exists !== false && !r.binary ? String(r.content ?? '') : '', binary: !!(r && r.binary) };
    }
    if (tab.ref !== 'disk') {
      const r = await wb.call('git.show', { path: tab.path, ref: tab.ref });
      return { text: r && r.exists !== false && !r.binary ? String(r.content ?? '') : '', binary: !!(r && r.binary) };
    }
    let r;
    try {
      r = await wb.call('fs.read', { path: tab.path });
    } catch (err) {
      if (NOT_FOUND_RE.test(err && err.message)) return { text: '', binary: false };
      throw err;
    }
    const d = docs.get(docKey(tab.path));
    const text = r && !r.binary ? String(r.content ?? '') : '';
    if (d && r && !r.binary && !r.truncated && d.state === 'ready' && d.model && !d.model.isDisposed()) {
      if (d.dirty || norm(text) === d.original) {
        noteDisk(d, r);
        setDiskChanged(d, false);
      } else if (!d.saving) {
        // A clean document holding older text: take the disk's text with its hash (never a hash
        // that describes text this document does not hold, or a save would overwrite unseen changes).
        applyExternal(d, text);
        noteDisk(d, r);
      }
    }
    return { text, binary: !!(r && r.binary) };
  }

  function revealPos(ed, line, column = 1) {
    const pos = { lineNumber: Math.max(1, line | 0), column: Math.max(1, column | 0) };
    ed.setPosition(pos);
    ed.revealPositionInCenterIfOutsideViewport(pos);
  }

  /** One of the four things in the editor area; a picture that is not shown leaves the page. */
  function showHost(el) {
    for (const x of [codeHost, diffHost, imageHost, placeholder]) x.hidden = x !== el;
    if (el !== imageHost && imageView) imageView.clear();
  }

  function showPlaceholder(state, d) {
    showHost(placeholder);
    shown = { kind: 'placeholder', key: grp().activeKey };
    renderBanner();
    if (state === 'loading') { setChildren(placeholder); return; }
    const name = d && d.path ? basename(d.path) : '';
    let msg;
    let btns = [];
    if (state === 'binary') {
      msg = 'The file is not displayed in the text editor because it is either binary or uses an unsupported text encoding.';
      if (noPictures && !VSC && imageTypeOf(d.path)) msg += ` Update TermPocket on ${machineName()} to see pictures here.`;
      if (VSC) btns = [['Open in VS Code on the PC', () => openOnPc(d.path)]];
    } else if (state === 'large') {
      msg = `The file is not displayed in the text editor because it is very large (${fmtBytes((d.meta && d.meta.size) || 0)}).`;
      if (VSC) btns = [['Open in VS Code on the PC', () => openOnPc(d.path)]];
    } else {
      const err = (d && d.error) || 'unknown error';
      const notFound = NOT_FOUND_RE.test(err);
      msg = notFound ? `The editor could not be opened because the file was not found.` : `The editor could not be opened due to an unexpected error: ${err}`;
      btns = [['Try Again', () => { if (d && d.retry) d.retry(); else retryDoc(d); }]];
    }
    setChildren(placeholder, h('div', { class: 'wb-placeholder-inner' },
      h('div', { class: 'wb-placeholder-msg' }, msg),
      name ? h('div', { class: 'wb-placeholder-file' }, name) : null,
      h('div', { class: 'wb-placeholder-actions' }, btns.map(([label, fn]) => h('a', { href: '#', class: 'wb-link', onClick: (e) => { e.preventDefault(); fn(); } }, label)))));
  }
  function retryDoc(d) {
    if (!d) return;
    d.state = 'new';
    d.error = '';
    const t = grp().tabs.find((x) => x.key === grp().activeKey);
    if (t) showTab(t, { focus: true });
  }

  /* -------------------------------------------------------------------- pictures */
  // d.picture (createPicture, images.js) loads itself and says what it is; the viewer draws it. Only the
  // picture on screen follows its file: the others are looked at again when they are shown.

  const isSvg = (path) => { const t = imageTypeOf(path); return !!t && t.kind === 'svg'; };
  /** A picture with no text of its own (all but SVG), of a source that can send pictures. */
  const isPlainPicture = (path) => !VSC && !noPictures && !!imageTypeOf(path) && !isSvg(path);
  /** The file's own tab shows a picture, not text. */
  function wantsPicture(d) {
    if (VSC || noPictures || d.dirty || !imageTypeOf(d.path)) return false;
    return !(isSvg(d.path) && d.asText);
  }
  /**
   * A compare that shows two pictures. An SVG stays a text compare (its text is the change), and so do
   * the compares with the unsaved text and with another PC's upload.
   */
  const comparesPictures = (tab) => !isLocalRef(tab.ref) && isPlainPicture(tab.path);

  function newPicture(path, ref) {
    return createPicture({
      call: (m, p) => wb.call(m, p), path, ref, local: !!(wb.app && wb.app.local), onChange: pictureChanged,
    });
  }
  function ensureImageView() {
    if (!imageView) { imageView = createImageView(); imageHost.append(imageView.el); }
    return imageView;
  }
  /** What the viewer shows now: {pictures, owner} (owner keeps the zoom: a document or a compare), or null. */
  function shownPictures() {
    if (!shown || shown.kind !== 'image') return null;
    const o = diffOrig.get(shown.key);
    if (o) return o.pictures ? { pictures: o.pictures, owner: o } : null;
    const t = grp().tabs.find((x) => x.key === shown.key);
    const d = t ? docs.get(docKey(t.path)) : null;
    return d && d.picture ? { pictures: [d.picture], owner: d } : null;
  }

  function showPicture(tab, d, { focus }) {
    if (!d.picture) d.picture = newPicture(d.path, null);
    if (d.state !== 'ready') d.state = 'image'; // 'ready': an SVG whose text a compare has open
    putPictures(tab, [{ picture: d.picture }], {
      state: d.pictureView, focus,
      actions: isSvg(d.path) ? [{ label: 'Open as Text', run: () => openAsText(tab) }] : [],
    });
  }
  function showPictureDiff(tab, sides, { focus }) {
    let o = diffOrig.get(tab.key);
    if (!o || !o.pictures) {
      releaseDiff(tab.key);
      o = { pictures: sides.map((s) => newPicture(s.path, s.ref)), pictureView: null };
      diffOrig.set(tab.key, o);
    }
    putPictures(tab, sides.map((s, i) => ({ picture: o.pictures[i], label: s.label, missing: s.missing })), { state: o.pictureView, focus });
  }
  function putPictures(tab, panes, { state, focus, actions }) {
    const view = ensureImageView();
    showHost(imageHost);
    shown = { kind: 'image', key: tab.key };
    view.show(panes, { state, actions });
    if (focus) view.focus();
    renderTabs();
    emitActive();
    renderBanner();
    for (const { picture } of panes) {
      if (picture.state === 'new' || picture.state === 'error') loadPicture(picture);
      else if (picture.state === 'ready' || picture.state === 'missing') picture.changed(); // changed while it was not shown?
    }
  }
  function loadPicture(picture) {
    const done = progress.start();
    picture.load().finally(done);
  }
  /** onChange of every picture. */
  function pictureChanged(picture) {
    if (picture.state === 'old') { picturesUnknown(); return; }
    const now = shownPictures();
    if (!now || !now.pictures.includes(picture)) return;
    imageView.update();
    if (picture.state !== 'loading') emitActiveSoon();
  }
  /** An older PC answered: show what this editor shows without pictures. */
  function picturesUnknown() {
    if (noPictures) return;
    noPictures = true;
    const g = grp();
    const at = shown && shown.kind === 'image' ? g.tabs.find((t) => t.key === shown.key) : null;
    for (const d of docs.values()) releasePicture(d);
    for (const [key, o] of [...diffOrig]) if (o.pictures) releaseDiff(key);
    if (at && at.key === g.activeKey) showTab(at, {});
  }
  function releasePicture(d) {
    if (!d || !d.picture) return;
    d.picture.release();
    d.picture = null;
    d.pictureView = null;
    if (d.state === 'image') d.state = 'new';
  }
  /** Drop what a compare tab holds: its text models, or its pictures. */
  function releaseDiff(key) {
    const o = diffOrig.get(key);
    if (!o) return;
    diffOrig.delete(key);
    if (o.model && diffEditor) { const m = diffEditor.getModel(); if (m && m.original === o.model) diffEditor.setModel(null); }
    if (o.pictures) for (const p of o.pictures) p.release();
    if (o.model) o.model.dispose();
    if (o.modModel) o.modModel.dispose();
  }

  /** An SVG's text instead of its picture (the viewer's button, another device's unsaved text). */
  function openAsText(tab) {
    const d = getDoc(tab.path);
    d.asText = true;
    return showTab(tab, { focus: true });
  }
  /** The active SVG's picture instead of its text. */
  function openAsPicture() {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    const d = t && t.kind === 'file' ? docs.get(docKey(t.path)) : null;
    if (!d || !canOpenAsPicture(t)) return;
    if (d.dirty) { notify(`Save '${basename(d.path)}' first: the picture is drawn from the saved file.`, { severity: 'info' }); return; }
    saveViewState();
    d.asText = false;
    showTab(t, { focus: true });
  }
  /** The tab shows the text of an SVG that could be shown as a picture. */
  function canOpenAsPicture(t) {
    if (!t || t.kind !== 'file' || VSC || noPictures || !isSvg(t.path)) return false;
    const d = docs.get(docKey(t.path));
    return !!d && !wantsPicture(d);
  }

  function baseOptions() {
    // VS Code's editor font per OS: Menlo 12/18 on a Mac, Consolas 14/19 on Windows, Droid Sans Mono on Linux.
    const font = OS === 'mac'
      ? { fontFamily: "Menlo, Monaco, 'Courier New', monospace", fontSize: 12, lineHeight: 18 }
      : OS === 'linux'
        ? { fontFamily: "'Droid Sans Mono', 'monospace', monospace", fontSize: 14, lineHeight: 19 }
        : { fontFamily: "Consolas, 'Courier New', monospace", fontSize: 14, lineHeight: 19 };
    return {
      theme: THEME,
      ...font,
      letterSpacing: 0,
      automaticLayout: true,
      minimap: { enabled: minimap, renderCharacters: true, showSlider: 'mouseover', scale: 1 },
      wordWrap,
      glyphMargin: true,
      folding: true,
      showFoldingControls: 'mouseover',
      renderLineHighlight: 'line',
      scrollBeyondLastLine: true,
      bracketPairColorization: { enabled: true },
      guides: { indentation: true, bracketPairs: false, highlightActiveIndentation: true },
      stickyScroll: { enabled: true },
      fixedOverflowWidgets: true,
      smoothScrolling: false,
      renderWhitespace: 'selection',
      occurrencesHighlight: 'singleFile',
      wordBasedSuggestions: 'currentDocument',
      'semanticHighlighting.enabled': false,
      scrollbar: { verticalScrollbarSize: 14, horizontalScrollbarSize: 10, useShadows: true },
      lineNumbersMinChars: 5,
      lineDecorationsWidth: 10,
      cursorBlinking: 'blink',
      mouseWheelZoom: false,
      contextmenu: true,
      links: true,
      colorDecorators: true,
      dragAndDrop: true,
      tabCompletion: 'off',
    };
  }

  async function ensureCodeEditor() {
    if (codeEditor) return codeEditor;
    await ensureMonaco();
    if (codeEditor) return codeEditor;
    codeEditor = monaco.editor.create(codeHost, { ...baseOptions(), model: null });
    wireEditor(codeEditor, false);
    return codeEditor;
  }

  function wireEditor(ed, isDiff) {
    // The folder's view state follows the user's moves only: never a position set by code (a view
    // state restored, a follow, an edit from elsewhere), so two devices never write it back and forth.
    ed.onDidChangeCursorSelection((e) => { emitActiveSoon(); if (!isDiff && userMove(e)) movedByUser(); });
    ed.onDidChangeModelOptions && ed.onDidChangeModelOptions(() => emitActiveSoon());
    ed.onDidFocusEditorWidget && ed.onDidFocusEditorWidget(() => part.classList.add('focused'));
    ed.onDidBlurEditorWidget && ed.onDidBlurEditorWidget(() => part.classList.remove('focused'));
    if (!isDiff && ed.onDidScrollChange) ed.onDidScrollChange(() => { if (pointerDown || Date.now() - lastInput < SCROLL_INPUT_MS) movedByUser(); });
    // Ctrl+S etc. also reach the workbench dispatcher (capture phase); nothing to add here.
  }
  /** The document shown in the code editor (not a compare), or null. */
  function shownCodeDoc() {
    if (!shown || shown.kind !== 'code' || !codeEditor) return null;
    const t = grp().tabs.find((x) => x.key === shown.key);
    const d = t ? docs.get(docKey(t.path)) : null;
    return d && d.model && codeEditor.getModel() === d.model ? d : null;
  }
  function movedByUser() {
    if (settingView) return;
    const d = shownCodeDoc();
    if (!d) return;
    d.viewMoved = true;
    sharedViewStateSoon();
  }
  const editorHasFocus = () => {
    try {
      return !!((codeEditor && codeEditor.hasWidgetFocus()) || (diffEditor && diffEditor.getModifiedEditor().hasWidgetFocus())
        || (shown && shown.kind === 'image' && imageHost.contains(document.activeElement)));
    } catch { return false; }
  };

  function currentEditor() {
    if (!shown) return null;
    if (shown.kind === 'code') return codeEditor;
    if (shown.kind === 'diff') return diffEditor && diffEditor.getModifiedEditor();
    return null;
  }

  /** Keep the view state of the shown file (here; shared: also in the folder when the user moved). */
  function saveViewState({ shared = true } = {}) {
    const pics = shownPictures();
    if (pics) { pics.owner.pictureView = imageView.state(); return; } // zoom and place, on this device only
    const d = shownCodeDoc();
    if (!d) return;
    d.viewState = codeEditor.saveViewState();
    if (shared) saveSharedViewState(d);
  }

  /* ------------------------------------------------- view state in the folder's state */
  // `viewState`: {<pathKey>: {line, column, scrollTop, top, at}} (≤ 200 entries, oldest dropped;
  // scrollTop in pixels, top = the first visible line, which other fonts can use), written after the
  // user moved in a file: on tab switch and at most every second while scrolling or typing; applied
  // when a tab is shown and this window has no view state of its own for it, and on a follow.
  let viewStateTimer = 0;
  function sharedViewStateSoon() {
    if (viewStateTimer || !sharedState() || !stateReady) return;
    viewStateTimer = setTimeout(() => {
      viewStateTimer = 0;
      const d = shownCodeDoc();
      if (d) saveSharedViewState(d);
    }, 1000);
  }
  /** The folder's document as read from the PC (never written before: it would replace the folder's). */
  function sharedLoaded(st) { return !!st && stateReady && st.loaded !== false; }
  function saveSharedViewState(d) {
    const st = sharedState();
    if (!sharedLoaded(st) || !codeEditor || !d || !d.path || !d.viewMoved) return;
    const pos = codeEditor.getPosition();
    if (!pos) return;
    d.viewMoved = false;
    let top;
    try {
      const vr = codeEditor.getVisibleRanges();
      top = vr && vr[0] ? vr[0].startLineNumber : undefined;
    } catch { top = undefined; }
    putSharedView(st, d.path, { line: pos.lineNumber, column: pos.column, scrollTop: Math.round(codeEditor.getScrollTop() || 0), top, at: Date.now() });
  }
  /**
   * A file opened here at a line (a search result, a problem …): its view state entry is written at
   * once, so it goes with the tab change and a following device shows that line (the full entry
   * follows once the file is shown).
   */
  function noteSharedLine(path, line, column) {
    const st = sharedState();
    if (!sharedLoaded(st) || !path || !(line >= 1)) return;
    putSharedView(st, path, { line: line | 0, column: Math.max(1, column | 0), at: Date.now() });
  }
  /** Put one file's entry into the folder's view state (≤ VIEWSTATE_MAX entries, the oldest dropped). */
  function putSharedView(st, path, entry) {
    const cur = st.get('viewState');
    const map = cur && typeof cur === 'object' && !Array.isArray(cur) ? { ...cur } : {};
    const k = pathKey(path);
    const old = map[k];
    if (old && old.line === entry.line && old.column === entry.column && old.scrollTop === entry.scrollTop && old.top === entry.top) return;
    map[k] = entry;
    const keys = Object.keys(map);
    if (keys.length > VIEWSTATE_MAX) {
      keys.sort((a, b) => (Number(map[a] && map[a].at) || 0) - (Number(map[b] && map[b].at) || 0));
      for (const x of keys.slice(0, keys.length - VIEWSTATE_MAX)) delete map[x];
    }
    st.set('viewState', map);
  }
  /** The folder's view state entry of a document, or null. */
  function sharedViewOf(d) {
    const st = sharedState();
    if (!st || !stateReady || !d || !d.path) return null;
    const map = st.get('viewState');
    const v = map && typeof map === 'object' ? map[pathKey(d.path)] : null;
    return v && typeof v === 'object' ? v : null;
  }
  /**
   * Put the cursor and scroll position of the folder's view state into the code editor. follow: on
   * another device's choice, its first visible line (never its pixels: fonts differ) with the cursor
   * line in view.
   */
  function restoreSharedViewState(d, { follow: isFollow = false } = {}) {
    if (!codeEditor || !d.model) return;
    const v = sharedViewOf(d);
    if (!v) return;
    const lineCount = d.model.getLineCount();
    const lineNumber = Math.min(Math.max(1, Number(v.line) | 0), lineCount);
    const column = Math.min(Math.max(1, Number(v.column) | 0), d.model.getLineMaxColumn(lineNumber));
    const pos = { lineNumber, column };
    codeEditor.setPosition(pos);
    const top = Number(v.top);
    if (Number.isFinite(top) && top >= 1) {
      codeEditor.setScrollTop(codeEditor.getTopForLineNumber(Math.min(top | 0, lineCount)));
      if (isFollow) codeEditor.revealPositionInCenterIfOutsideViewport(pos);
    } else if (!isFollow && Number.isFinite(Number(v.scrollTop))) codeEditor.setScrollTop(Math.max(0, Number(v.scrollTop)));
    else codeEditor.revealPositionInCenterIfOutsideViewport(pos);
  }

  /* ---------------------------------------------------------------------- tabs */

  function tabInfo(t, g) {
    const d = t.path ? docs.get(docKey(t.path, g.key)) : null;
    const name = basename(t.path);
    const dupes = g.tabs.filter((x) => x !== t && basename(x.path).toLowerCase() === name.toLowerCase());
    let description = '';
    if (dupes.length) {
      const roots = wb.workspace.folders.map((f) => f.path);
      const rel = relativeTo(t.path, roots);
      const dir = (rel != null ? rel : t.path).split(/[\\/]+/).slice(0, -1);
      description = dir.length ? dir[dir.length - 1] : '';
    }
    // The modified (right) side is always the working-tree file, as in VS Code's 'Open Changes'.
    // 'disk': the file on the PC ↔ the unsaved text here (the save conflict's Compare).
    const disk = t.kind === 'diff' && t.ref === 'disk';
    const sref = t.kind === 'diff' ? parseSyncRef(t.ref) : null;
    const range = t.kind === 'diff' ? parseRangeRef(t.ref) : null;
    let label = t.kind === 'diff' ? (disk ? `${name} (On Disk ↔ Unsaved)` : `${name} (Working Tree)`) : name;
    let tooltip;
    if (sref) {
      // Upload/Get: another PC's version (or the merge preview) ↔ the working tree.
      const who = syncMachine(sref.stream);
      label = sref.which === 'merged' ? `${name} (merge preview ↔ Working Tree)` : `${name} (${who} ↔ Working Tree)`;
      tooltip = `${t.path} (${sref.which === 'merged' ? `merge preview with ${who}'s upload` : `uploaded by ${who}`}) ↔ ${t.path} (Working Tree)`;
    } else if (disk) tooltip = `${t.path} (on ${machineName()}) ↔ ${t.path} (your unsaved changes)`;
    else if (range) {
      // A Graph file: VS Code's "a.js (1a2b3c4^ ↔ 1a2b3c4)", read-only, never dirty.
      label = `${name} (${shortRev(range.left)} ↔ ${shortRev(range.right)})`;
      tooltip = `${range.oldPath || t.path} (${range.left}) ↔ ${t.path} (${range.right})`;
      return {
        key: t.key, path: t.path, label, description, icon: fileIcon(t.path), dirty: false, preview: t.preview,
        active: t.key === g.activeKey, readOnly: true, tooltip,
      };
    } else if (t.kind === 'diff') tooltip = `${t.path} (${t.ref === '~' || t.ref === ':0' ? 'Index' : t.ref}) ↔ ${t.path} (Working Tree)`;
    else {
      tooltip = t.path + (d && d.dirty ? ' • Modified' : '') + (d && d.diskChanged ? ' • Changed on disk' : '')
        + (t.held ? ' • Closed on another device (kept here: unsaved changes)' : '');
    }
    return {
      key: t.key, path: t.path, label, description, icon: fileIcon(t.path), dirty: !!(d && d.dirty), preview: t.preview,
      active: t.key === g.activeKey, readOnly: !!(d && d.readOnly && d.state === 'ready'), tooltip,
    };
  }

  function renderTabs() {
    const g = grp();
    strip.render(g.tabs.map((t) => tabInfo(t, g)));
    const empty = !g.tabs.length;
    group.hidden = empty;
    watermark.hidden = !empty;
    if (empty) {
      renderWatermark();
      shown = null;
      showHost(null);
      if (codeEditor) codeEditor.setModel(null);
      if (diffEditor) diffEditor.setModel(null);
    }
    followBtn.classList.toggle('checked', following());
    pictureBtn.hidden = !canOpenAsPicture(g.tabs.find((t) => t.key === g.activeKey));
    persistTabs();
    for (const fn of [...tabsListeners]) { try { fn(); } catch (err) { console.error(err); } }
  }
  let tabsRaf = 0;
  function renderTabsSoon() {
    if (tabsRaf) return;
    tabsRaf = requestAnimationFrame(() => { tabsRaf = 0; renderTabs(); });
  }

  function renderCrumbs(tab) {
    crumbs.render(tab ? tab.path : null, wb.workspace.folders.map((f) => f.path));
  }

  function pin(key) {
    const t = grp().tabs.find((x) => x.key === key);
    if (t && t.preview) { t.preview = false; renderTabs(); }
  }

  function reorder(from, to, after) {
    const g = grp();
    const a = g.tabs.findIndex((t) => t.key === from);
    if (a < 0) return;
    const [t] = g.tabs.splice(a, 1);
    let b = g.tabs.findIndex((x) => x.key === to);
    if (b < 0) b = g.tabs.length - 1;
    g.tabs.splice(after ? b + 1 : b, 0, t);
    t.preview = false;
    renderTabs();
  }

  /** Close a tab; asks to save a dirty file whose last tab this is. Resolves false if cancelled. */
  async function closeTab(key, { force = false } = {}) {
    const g = grp();
    const t = g.tabs.find((x) => x.key === key);
    if (!t) return true;
    const d = t.path ? docs.get(docKey(t.path)) : null;
    const lastRef = !g.tabs.some((x) => x !== t && x.path && pathKey(x.path) === pathKey(t.path));
    if (!force && d && d.dirty && lastRef) {
      closing++; // another device's tab changes wait for the answer (applyRemoteEditors)
      try {
        if (g.activeKey !== key) await activate(key);
        const choice = await dialog({
          message: `Do you want to save the changes you made to ${basename(t.path)}?`,
          detail: 'Your changes will be lost if you don\'t save them.',
          buttons: ['Save', 'Don\'t Save', 'Cancel'], type: 'warning', cancelId: 2,
        });
        if (choice === 2) return false;
        if (choice === 0 && !(await saveDoc(d))) return false;
        if (choice === 1) dropBuffer(d);
      } finally { closing--; }
    } else if (force && d && d.dirty && lastRef) {
      dropBuffer(d); // the file was deleted here: its unsaved text goes with it
    }
    // Found again: the tab list may have changed while this waited (never splice(-1, 1)).
    const i = g.tabs.indexOf(t);
    if (i < 0) return true;
    if (g.activeKey === key) saveViewState();
    g.tabs.splice(i, 1);
    g.mru = g.mru.filter((k) => k !== key);
    g.closed.push({ path: t.path, ref: t.ref });
    if (g.closed.length > 20) g.closed.shift();
    releaseTab(t);
    if (g.activeKey === key) {
      g.activeKey = null;
      const next = g.mru.find((k) => g.tabs.some((x) => x.key === k)) || (g.tabs[Math.min(i, g.tabs.length - 1)] || {}).key;
      if (next) await activate(next, { focus: true });
      else { renderTabs(); emitActive(); renderCrumbs(null); }
    } else renderTabs();
    return true;
  }

  /** Drop model / diff original of a tab that is gone (when no other tab needs them). */
  function releaseTab(t) {
    const g = grp();
    if (shown && shown.kind === 'image' && shown.key === t.key) { imageView.clear(); shown = null; }
    if (t.kind === 'diff') releaseDiff(t.key);
    if (!t.path) return;
    if (t.kind === 'file') releasePicture(docs.get(docKey(t.path))); // a compare of the same file may stay
    if (g.tabs.some((x) => x.path && pathKey(x.path) === pathKey(t.path))) return;
    const d = docs.get(docKey(t.path));
    if (!d) return;
    clearTimeout(d.backupTimer);
    if (codeEditor && codeEditor.getModel() === d.model) codeEditor.setModel(null);
    if (diffEditor) { const m = diffEditor.getModel(); if (m && (m.modified === d.model || m.original === d.model)) diffEditor.setModel(null); }
    for (const s of d.subs) { try { s.dispose(); } catch { /* ignore */ } }
    if (monaco && d.model && !d.model.isDisposed()) monaco.editor.setModelMarkers(d.model, 'vscode', []);
    if (d.model) d.model.dispose();
    docs.delete(d.key);
    if (d.dirty) dirtyChanged();
  }

  async function closeMany(keys) {
    for (const k of keys) { if (!(await closeTab(k))) return false; }
    return true;
  }

  function tabMenu(key, x, y) {
    const g = grp();
    const t = g.tabs.find((z) => z.key === key);
    if (!t) return;
    const i = g.tabs.indexOf(t);
    tabContextMenu(x, y, {
      path: t.path,
      roots: wb.workspace.folders.map((f) => f.path),
      preview: t.preview,
      hasOthers: g.tabs.length > 1,
      hasRight: i < g.tabs.length - 1,
      close: () => closeTab(key),
      closeOthers: () => closeMany(g.tabs.filter((z) => z.key !== key).map((z) => z.key)),
      closeRight: () => closeMany(g.tabs.slice(i + 1).map((z) => z.key)),
      closeSaved: () => closeMany(g.tabs.filter((z) => !isTabDirty(z)).map((z) => z.key)),
      closeAll: () => closeMany(g.tabs.map((z) => z.key)),
      pin: () => pin(key),
      reveal: () => { wb.activity.show('explorer'); if (wb.explorer) wb.explorer.reveal(t.path, { focus: true }); },
      openOnPc: VSC ? () => openOnPc(t.path) : null,
    });
  }

  function moreMenu(anchor) {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    const picture = !!shown && shown.kind === 'image';
    contextMenu({ anchor }, [
      { label: 'Close All', kb: 'ctrl+k w', disabled: !g.tabs.length, onSelect: () => closeMany(g.tabs.map((z) => z.key)) },
      { label: 'Close Saved', kb: 'ctrl+k u', disabled: !g.tabs.length, onSelect: () => closeMany(g.tabs.filter((z) => !isTabDirty(z)).map((z) => z.key)) },
      'sep',
      picture ? null : { label: 'Word Wrap', kb: 'alt+z', checked: wordWrap === 'on', onSelect: () => toggleWordWrap() },
      picture ? null : { label: 'Minimap', checked: minimap, onSelect: () => toggleMinimap() },
      picture && t && t.kind === 'file' && isSvg(t.path) ? { label: 'Open as Text', onSelect: () => openAsText(t) } : null,
      canOpenAsPicture(t) ? { label: 'Open as Picture', onSelect: () => openAsPicture() } : null,
      VSC ? { label: 'Follow Active Editor on PC', checked: followPc, onSelect: () => setFollow(!followPc) }
        : SHARED ? { label: 'Follow Active Editor of Other Devices', checked: followDevices, onSelect: () => setFollow(!followDevices) } : null,
      'sep',
      { label: 'Revert File', disabled: !t || picture, onSelect: () => revertActive() },
      { label: 'Reveal in Explorer View', disabled: !t, onSelect: () => { wb.activity.show('explorer'); wb.explorer.reveal(t.path, { focus: true }); } },
      t && t.kind === 'diff' ? { label: 'Open File', onSelect: () => open(t.path, { preview: false }) } : null,
    ], { minWidth: 230 });
  }

  /* ---------------------------------------------------------------------- save */

  async function saveDoc(d) {
    if (!d || d.state !== 'ready' || !d.model) return true;
    if (d.readOnly) { notify(d.readOnlyReason || `${basename(d.path)} is read-only here.`, { severity: 'warning' }); return false; }
    if (d.saving) return d.saving;
    if (d.hashed) {
      d.saving = saveHashed(d).finally(() => { d.saving = null; });
      return d.saving;
    }
    d.saving = (async () => {
      const content = d.model.getValue();
      const version = d.model.getAlternativeVersionId();
      const done = progress.start();
      try {
        // fs.write replaces the whole file: make sure nobody changed it on the PC since we loaded it.
        let fresh = null;
        try { fresh = await wb.call('fs.read', { path: d.path }); } catch (err) {
          if (!/not found|ENOENT|does not exist|FileNotFound|EntryNotFound/i.test(err.message)) throw err;
        }
        if (fresh && !fresh.binary && !fresh.truncated && norm(fresh.content) !== d.original) {
          done();
          const choice = await dialog({
            message: `Failed to save '${basename(d.path)}': The content of the file is newer.`,
            detail: 'The file was changed on the PC (in VS Code or another program) since it was opened here. Overwrite those changes with yours?',
            buttons: ['Overwrite', 'Cancel'], type: 'warning', cancelId: 1,
          });
          if (choice !== 0) return false;
        }
        await wb.call('fs.write', { path: d.path, content });
        d.original = norm(content);
        d.savedVersion = version;
        if (d.meta) d.meta.isDirty = false;
        onDocEdited(d);
        renderTabs();
        return true;
      } catch (err) {
        notify(`Failed to save '${basename(d.path)}': ${err.message}`, { severity: 'error' });
        return false;
      } finally {
        done();
        d.saving = null;
      }
    })();
    return d.saving;
  }

  /**
   * Safe save on the file services: fs.write {baseHash} (the hash of the text this doc was loaded
   * from). E_CONFLICT (changed on disk since) → Compare / Overwrite / Revert / Cancel.
   */
  async function saveHashed(d) {
    const name = basename(d.path);
    const content = d.model.getValue();
    const version = d.model.getAlternativeVersionId();
    if (jsonBytesOver(content, MAX_SAVE_JSON)) {
      notify(`This file is too large to save from here ('${name}', ${fmtBytes(utf8Length(content))}).`, { severity: 'error' });
      return false;
    }
    let baseHash = d.meta && typeof d.meta.hash === 'string' ? d.meta.hash : null;
    let done = progress.start();
    try {
      for (let attempt = 0; attempt < 3; attempt++) {
        let r;
        try {
          r = await wb.call('fs.write', { path: d.path, content, baseHash });
        } catch (err) {
          if (err && err.code === 'E_CONFLICT') {
            done();
            const data = err.data && typeof err.data === 'object' ? err.data : {};
            const exists = data.exists !== false;
            const choice = await dialog({
              message: exists ? `'${name}' was changed on ${machineName()} since you opened it.` : `'${name}' was deleted on ${machineName()} since you opened it.`,
              detail: exists
                ? 'Compare shows the file on disk next to your changes. Overwrite replaces it with your version; Revert discards your changes.'
                : 'Overwrite creates it again with your version; Revert closes your changes.',
              buttons: ['Compare', 'Overwrite', 'Revert', 'Cancel'], type: 'warning', cancelId: 3,
            });
            if (choice === 0) { open(d.path, { diffWith: 'disk', preview: false }); return false; }
            if (choice === 2) { await revertDoc(d); return false; }
            if (choice !== 1) return false;
            if (exists && typeof data.hash !== 'string') {
              notify(`'${name}' cannot be overwritten from here: the file on disk is too large to compare.`, { severity: 'error' });
              return false;
            }
            baseHash = exists ? data.hash : null;
            done = progress.start();
            continue;
          }
          if (err && err.code === 'E_NOTTEXT') {
            d.readOnly = true;
            d.readOnlyReason = `${name} is not UTF-8 text on disk: it is read-only here so its contents are not damaged.`;
            if (codeEditor && codeEditor.getModel() === d.model) codeEditor.updateOptions({ readOnly: true, readOnlyMessage: { value: d.readOnlyReason } });
            renderTabs();
            notify(d.readOnlyReason, { severity: 'warning' });
            return false;
          }
          throw err;
        }
        d.original = norm(content);
        d.savedVersion = version;
        noteDisk(d, r);
        d.diskChanged = false;
        onDocEdited(d);
        renderTabs();
        // Typed on while saving: the backup goes on; else there is nothing left to back up.
        if (!d.dirty) dropBuffer(d);
        return true;
      }
      notify(`Failed to save '${name}': the file keeps changing on ${machineName()}. Try again in a moment.`, { severity: 'error' });
      return false;
    } catch (err) {
      notify(`Failed to save '${name}': ${err && err.message ? err.message : String(err)}`, { severity: 'error' });
      return false;
    } finally {
      done();
    }
  }

  /** Discard the unsaved text: the file as it is on disk now (fs.read), and its backup goes. */
  async function revertDoc(d) {
    if (!d || d.state !== 'ready' || !d.model || d.model.isDisposed()) return;
    let r;
    try {
      r = await wb.call('fs.read', { path: d.path });
    } catch (err) {
      if (d.hashed && NOT_FOUND_RE.test(err && err.message)) {
        // Deleted on the PC (the conflict dialog's "Revert closes your changes"): drop the unsaved
        // text and its backup, and close the file's tabs.
        dropBuffer(d);
        await closeDocTabs(d.path);
        return;
      }
      notify(err && err.message ? err.message : String(err), { severity: 'error' });
      return;
    }
    if (!r || r.binary || !d.model || d.model.isDisposed()) return;
    lockIfReadOnly(d, r);
    applyExternal(d, String(r.content ?? ''));
    noteDisk(d, r);
    dropBuffer(d);
  }

  /** Close every tab of a file without asking (its unsaved text is gone on purpose). */
  async function closeDocTabs(path) {
    const g = grp();
    for (const t of g.tabs.filter((x) => x.path && pathKey(x.path) === pathKey(path))) await closeTab(t.key, { force: true });
  }

  function activeDoc() {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    if (t && t.kind === 'diff' && parseRangeRef(t.ref)) return null; // read-only committed versions: nothing to save
    return t && t.path ? docs.get(docKey(t.path)) : null;
  }

  async function saveActive() {
    const d = activeDoc();
    if (!d) return false;
    if (!d.dirty) { const t = grp().tabs.find((x) => x.key === grp().activeKey); if (t) t.preview = false; renderTabs(); return true; }
    return saveDoc(d);
  }
  async function saveAll() {
    let ok = true;
    for (const d of docs.values()) if (d.winKey === wb.windowKey && d.dirty) ok = (await saveDoc(d)) && ok;
    return ok;
  }
  async function revertActive() {
    const d = activeDoc();
    if (!d || d.state !== 'ready') return;
    await revertDoc(d);
  }

  async function openOnPc(path) {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    const p = path || (t && t.path);
    if (!p) return;
    const ed = currentEditor();
    const pos = !path && ed && ed.getPosition();
    try {
      await wb.call('editor.open', { path: p, line: pos ? pos.lineNumber : undefined, column: pos ? pos.column : undefined, preview: false });
      notify(`Opened ${basename(p)} in VS Code on the PC.`, { severity: 'info', timeout: 2500 });
    } catch (err) { notify(`Could not open ${basename(p)} on the PC: ${err.message}`, { severity: 'error' }); }
  }

  /* ---------------------------------------------------------------------- markers */

  const SEV = { error: 8, warning: 4, info: 2, hint: 1 };
  async function refreshMarkers(d) {
    if (!d || !d.model || !monaco || d.model.isDisposed()) return;
    if (typeof wb.can === 'function' && !wb.can('diagnostics')) return;
    let list;
    try { list = await wb.call('diagnostics.list', { path: d.path }); } catch { return; }
    if (!d.model || d.model.isDisposed()) return;
    const markers = (Array.isArray(list) ? list : []).filter((x) => pathKey(x.path) === pathKey(d.path)).map((x) => {
      const startLineNumber = Math.max(1, x.line | 0);
      const startColumn = Math.max(1, x.column | 0);
      let endLineNumber = x.endLine ? Math.max(startLineNumber, x.endLine | 0) : startLineNumber;
      let endColumn = x.endColumn ? x.endColumn | 0 : 0;
      if (!endColumn || (endLineNumber === startLineNumber && endColumn <= startColumn)) {
        const word = startLineNumber <= d.model.getLineCount() ? d.model.getWordAtPosition({ lineNumber: startLineNumber, column: startColumn }) : null;
        endLineNumber = startLineNumber;
        endColumn = word ? word.endColumn : startColumn + 1;
      }
      const tags = [];
      if (x.unnecessary || (Array.isArray(x.tags) && x.tags.includes('unnecessary'))) tags.push(1);
      if (x.deprecated || (Array.isArray(x.tags) && x.tags.includes('deprecated'))) tags.push(2);
      const code = x.code && typeof x.code === 'object' ? String(x.code.value ?? '') : x.code != null ? String(x.code) : undefined;
      return { severity: SEV[x.severity] || 2, message: String(x.message || ''), source: x.source || undefined, code, startLineNumber, startColumn, endLineNumber, endColumn, tags };
    });
    monaco.editor.setModelMarkers(d.model, 'vscode', markers);
  }
  const refreshAllMarkers = debounce(() => {
    let n = 0;
    for (const d of docs.values()) if (d.winKey === wb.windowKey && d.state === 'ready' && n++ < 40) refreshMarkers(d);
  }, 700);

  /* ---------------------------------------------------------------------- active */

  function emitActive() {
    const a = active();
    for (const fn of [...activeListeners]) { try { fn(a); } catch (err) { console.error('[wb] active listener failed', err); } }
  }
  let activeRaf = 0;
  function emitActiveSoon() {
    if (activeRaf) return;
    activeRaf = requestAnimationFrame(() => { activeRaf = 0; emitActive(); });
  }

  /** {path, languageId, languageName, line, column, …} of the active editor, or null. */
  function active() {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    if (!t) return null;
    const d = docs.get(docKey(t.path));
    const ed = currentEditor();
    const model = d && d.model;
    const pos = ed && model && ed.getModel() === model ? ed.getPosition() : null;
    const sel = ed && model && ed.getModel() === model ? ed.getSelections() || [] : [];
    const opts = model && !model.isDisposed() ? model.getOptions() : null;
    const languageId = (d && d.meta && d.meta.languageId) || (model ? model.getLanguageId() : 'plaintext');
    const pics = shown && shown.key === t.key ? shownPictures() : null;
    if (pics) {
      // No text: no line, no encoding … (the status bar shows the picture's size instead).
      const pic = pics.pictures.length === 1 ? pics.pictures[0].pic : null;
      return {
        path: t.path, kind: t.kind, ref: t.ref || null, languageId: '', languageName: '', line: 1, column: 1, selectionLength: 0, selections: 0,
        lineCount: 0, eol: '', tabSize: 0, insertSpaces: true, encoding: '', dirty: false, diskChanged: false, readOnly: true, state: 'image',
        picture: pic ? { width: pic.width, height: pic.height, size: pic.size, type: typeName(pic.type) } : {},
      };
    }
    return {
      path: t.path,
      kind: t.kind,
      ref: t.ref || null,
      languageId,
      languageName: languageName(languageId),
      line: pos ? pos.lineNumber : 1,
      column: pos ? pos.column : 1,
      selectionLength: model ? sel.reduce((n, s) => n + model.getValueLengthInRange(s), 0) : 0,
      selections: sel.length,
      lineCount: model && !model.isDisposed() ? model.getLineCount() : 0,
      eol: model && !model.isDisposed() && model.getEOL() === '\r\n' ? 'CRLF' : 'LF',
      tabSize: opts ? opts.tabSize : 4,
      insertSpaces: opts ? opts.insertSpaces : true,
      encoding: (d && d.meta && d.meta.encoding) || 'utf8',
      dirty: !!(d && d.dirty),
      diskChanged: !!(d && d.diskChanged),
      readOnly: !!(d && d.readOnly),
      state: d ? d.state : 'new',
    };
  }

  /* ---------------------------------------------------------------------- watermark */

  function renderWatermark() {
    const entries = [
      ['Show All Commands', 'ctrl+shift+p'],
      ['Go to File', 'ctrl+p'],
      ['Find in Files', 'ctrl+shift+f'],
      ['Toggle Terminal', 'ctrl+`'],
      ['Switch Window', null, 'workbench.action.switchWindow'],
    ].filter(([, kb, cmd]) => kb || wb.commands.has(cmd)); // e.g. no Switch Window without VS Code windows
    setChildren(watermark,
      h('div', { class: 'wb-letterpress', 'aria-hidden': 'true' }, letterpress()),
      h('div', { class: 'wb-watermark-box' }, h('dl', null, entries.map(([label, kb, cmd]) => h('div', { class: 'wb-watermark-entry' },
        h('dt', null, label),
        h('dd', null, kb ? kbBoxes(kb) : h('a', { href: '#', class: 'wb-link', onClick: (e) => { e.preventDefault(); wb.commands.run(cmd); } }, 'Choose…')))))));
  }

  /* ---------------------------------------------------------------------- misc commands */

  function setFollow(on) {
    // Following VS Code needs a VS Code window (editor.active / editor.changed): off for other sources.
    if (!VSC) {
      followPc = false;
      if (SHARED) setFollowDevices(on);
      return;
    }
    followPc = !!on;
    store.set('wb.followPc', followPc);
    followBtn.classList.toggle('checked', followPc);
    followBtn.title = followPc ? 'Following the active editor of VS Code on the PC (click to stop)' : 'Follow the Active Editor of VS Code on the PC';
    if (followPc) {
      wb.call('editor.active', {}).then((a) => { if (a && a.path && followPc) followTo(a); }).catch(() => {});
    }
  }
  function followTo(a) {
    const cur = active();
    if (!cur || pathKey(cur.path) !== pathKey(a.path)) open(a.path, { preview: true, focus: false, line: a.line, column: a.column });
  }
  /** A shared folder: follow (or not) the active editor other devices choose; on → catch up now. */
  function setFollowDevices(on) {
    followDevices = !!on;
    store.set('wb.followDevices', followDevices);
    followBtn.classList.toggle('checked', followDevices);
    followBtn.title = followDevices ? 'Following the active editor of other devices (click to stop)' : 'Follow the Active Editor of Other Devices';
    if (!followDevices) { cancelFollow(); return; }
    const want = stateReady && lastShared ? lastShared.active : null;
    if (want && want !== grp().activeKey) followSoon(want);
  }
  function toggleWordWrap() {
    wordWrap = wordWrap === 'on' ? 'off' : 'on';
    store.set('wb.wordWrap', wordWrap);
    for (const ed of [codeEditor, diffEditor && diffEditor.getModifiedEditor(), diffEditor && diffEditor.getOriginalEditor()]) if (ed) ed.updateOptions({ wordWrap });
  }
  function toggleMinimap() {
    minimap = !minimap;
    store.set('wb.minimap', minimap);
    if (codeEditor) codeEditor.updateOptions({ minimap: { enabled: minimap } });
  }

  // Ctrl+Tab: most recently used editors (hold Ctrl and press Tab again to go further back).
  let cycle = null;
  function cycleMru(dir) {
    const g = grp();
    if (g.tabs.length < 2) return;
    if (!cycle) cycle = { list: g.mru.filter((k) => g.tabs.some((t) => t.key === k)), i: 0 };
    cycle.i = (cycle.i + dir + cycle.list.length) % cycle.list.length;
    const key = cycle.list[cycle.i];
    const t = g.tabs.find((x) => x.key === key);
    if (!t) return;
    saveViewState();
    g.activeKey = key;
    renderTabs();
    showTab(t, { focus: true });
  }
  window.addEventListener('keyup', (e) => {
    if (cycle && (e.key === 'Control' || !e.ctrlKey)) {
      const g = grp();
      const key = cycle.list[cycle.i];
      cycle = null;
      if (key) {
        g.mru = [key, ...g.mru.filter((k) => k !== key)];
        const t = g.tabs.find((x) => x.key === key);
        if (t) { pushHistory(t); localActive = true; if (follow) cancelFollow(); persistTabs(); }
      }
    }
  }, true);

  function step(d) {
    const g = grp();
    if (!g.tabs.length) return;
    const i = g.tabs.findIndex((t) => t.key === g.activeKey);
    const n = g.tabs[(i + d + g.tabs.length) % g.tabs.length];
    activate(n.key, { focus: true });
  }

  const reg = (id, title, fn, o) => wb.commands.register(id, title, fn, o);
  reg('workbench.action.files.save', 'Save', () => saveActive(), { keybinding: 'ctrl+s', category: 'File', input: true });
  reg('workbench.action.files.saveAll', 'Save All', () => saveAll(), { category: 'File' });
  reg('workbench.action.files.revert', 'Revert File', () => revertActive(), { category: 'File' });
  reg('workbench.action.closeActiveEditor', 'Close Editor', () => { const g = grp(); if (g.activeKey) closeTab(g.activeKey); }, { keybinding: ['ctrl+w', 'ctrl+f4'], category: 'View' });
  reg('workbench.action.closeAllEditors', 'Close All Editors', () => closeMany(grp().tabs.map((t) => t.key)), { category: 'View' });
  reg('workbench.action.closeUnmodifiedEditors', 'Close Saved Editors in Group', () => closeMany(grp().tabs.filter((t) => !isTabDirty(t)).map((t) => t.key)), { category: 'View' });
  reg('workbench.action.reopenClosedEditor', 'Reopen Closed Editor', () => { const c = grp().closed.pop(); if (c) open(c.path, { preview: false, diffWith: c.ref || undefined }); }, { keybinding: 'ctrl+shift+t', category: 'View' });
  reg('workbench.action.nextEditor', 'Open Next Editor', () => step(1), { keybinding: 'ctrl+pagedown', category: 'View' });
  reg('workbench.action.previousEditor', 'Open Previous Editor', () => step(-1), { keybinding: 'ctrl+pageup', category: 'View' });
  reg('workbench.action.quickOpenPreviousRecentlyUsedEditorInGroup', 'Quick Open Previous Recently Used Editor in Group', () => cycleMru(1), { keybinding: 'ctrl+tab', category: 'View' });
  reg('workbench.action.quickOpenLeastRecentlyUsedEditorInGroup', 'Quick Open Least Recently Used Editor in Group', () => cycleMru(-1), { keybinding: 'ctrl+shift+tab', category: 'View' });
  reg('workbench.action.keepEditor', 'Keep Editor', () => { const g = grp(); if (g.activeKey) pin(g.activeKey); }, { category: 'View' });
  reg('workbench.action.navigateBack', 'Go Back', () => navigate(-1), { keybinding: 'alt+left', category: 'Go' });
  reg('workbench.action.navigateForward', 'Go Forward', () => navigate(1), { keybinding: 'alt+right', category: 'Go' });
  reg('editor.action.toggleWordWrap', 'Toggle Word Wrap', () => toggleWordWrap(), { keybinding: 'alt+z', category: 'View', checked: () => wordWrap === 'on' });
  reg('editor.action.toggleMinimap', 'Toggle Minimap', () => toggleMinimap(), { category: 'View' });
  if (VSC) {
    reg('termpocket.toggleFollowPc', 'Toggle Follow Active Editor on PC', () => setFollow(!followPc), { category: 'TermPocket' });
    reg('termpocket.openOnPc', 'Open Active File in VS Code on the PC', () => openOnPc(), { category: 'TermPocket' });
  } else if (SHARED) {
    reg('termpocket.toggleFollowDevices', 'Toggle Follow Active Editor of Other Devices', () => setFollow(!followDevices), { category: 'TermPocket' });
  }
  reg('workbench.action.files.copyPathOfActiveFile', 'Copy Path of Active File', async () => { const a = active(); if (a) await copyText(a.path); }, { keybinding: 'shift+alt+c', category: 'File' });
  reg('workbench.files.action.showActiveFileInExplorer', 'Reveal Active File in Explorer View', () => { const a = active(); if (a) { wb.activity.show('explorer'); wb.explorer.reveal(a.path, { focus: true }); } }, { category: 'File' });
  // Monaco editor actions exposed to the menu bar / palette (run in the active editor).
  const edAct = (id, title, category = 'Edit') => reg(id, title, () => {
    const ed = currentEditor();
    if (!ed) return;
    ed.focus();
    if (id === 'editor.action.undo') ed.trigger('wb', 'undo', null);
    else if (id === 'editor.action.redo') ed.trigger('wb', 'redo', null);
    else if (id === 'editor.action.selectAll') ed.setSelection(ed.getModel().getFullModelRange());
    else { const a = ed.getAction(id); if (a) a.run(); else ed.trigger('wb', id, null); }
  }, { category, hidden: true });
  for (const [id, t] of [['editor.action.undo', 'Undo'], ['editor.action.redo', 'Redo'], ['editor.action.clipboardCutAction', 'Cut'],
    ['editor.action.clipboardCopyAction', 'Copy'], ['editor.action.clipboardPasteAction', 'Paste'], ['actions.find', 'Find'],
    ['editor.action.startFindReplaceAction', 'Replace'], ['editor.action.commentLine', 'Toggle Line Comment'],
    ['editor.action.blockComment', 'Toggle Block Comment'], ['editor.action.selectAll', 'Select All'],
    ['editor.action.smartSelect.expand', 'Expand Selection'], ['editor.action.smartSelect.shrink', 'Shrink Selection'],
    ['editor.action.copyLinesUpAction', 'Copy Line Up'], ['editor.action.copyLinesDownAction', 'Copy Line Down'],
    ['editor.action.moveLinesUpAction', 'Move Line Up'], ['editor.action.moveLinesDownAction', 'Move Line Down'],
    ['editor.action.insertCursorAbove', 'Add Cursor Above'], ['editor.action.insertCursorBelow', 'Add Cursor Below'],
    ['editor.action.addSelectionToNextFindMatch', 'Add Selection To Next Find Match'], ['editor.action.selectHighlights', 'Select All Occurrences of Find Match'],
    ['editor.action.marker.nextInFiles', 'Go to Next Problem in Files (Error, Warning, Info)'], ['editor.action.marker.prevInFiles', 'Go to Previous Problem in Files (Error, Warning, Info)'],
    ['editor.action.formatDocument', 'Format Document']]) edAct(id, t);

  /* ------------------------------------------------------------------ hot exit (buffers) */
  // buffer.put {path, baseHash, content, origin} 2 s after the last edit, and at once when the window
  // loses focus or is hidden; buffer.drop after a save, a revert or "Don't Save". At start this
  // client's backups (same origin, D17) come back silently, keeping the hash they were made from (a
  // file changed on disk since then gives E_CONFLICT on save); another device's backups are offered
  // in the editor (Restore / Discard) when their file is shown.
  const foreign = new Map(); // pathKey → buffer.list entry made by another client
  const dismissed = new Set(); // pathKeys whose offer this window closed (the backup stays)
  // Upload/Get (desktop app only): the sync model of this window, once sync.js is loaded.
  let syncLib = null;
  let syncM = null;
  const syncDismissed = new Set(); // "<stream id>\n<pathKey>" whose "newer version" banner was closed
  const tooBigSaid = new Set();
  let ownRestored = false;
  let restoring = null;
  const curWinKey = () => wb.windowKey || '';
  // The workbench was disposed (its DOM left the document after having been in it): stop backing up.
  let wasConnected = false;
  const alive = () => {
    if (part.isConnected) { wasConnected = true; return true; }
    return !wasConnected;
  };

  function scheduleBackup(d) {
    if (!d || !buffersOn() || (d.winKey || '') !== curWinKey()) return;
    clearTimeout(d.backupTimer);
    d.backupTimer = setTimeout(() => { d.backupTimer = 0; backup(d); }, BACKUP_DELAY_MS);
  }

  /** Back up the unsaved text of `d` → Promise<boolean> (true: backed up, or nothing to back up). */
  function backup(d) {
    if (!d || !buffersOn() || docs.get(d.key) !== d || !d.dirty || !d.model || d.model.isDisposed()) return Promise.resolve(true);
    clearTimeout(d.backupTimer);
    d.backupTimer = 0;
    const version = d.model.getAlternativeVersionId();
    if (d.backedUpVersion === version) return Promise.resolve(true);
    if (d.backupPending && d.backupPendingVersion === version) return d.backupPending;
    const content = d.model.getValue();
    if (overBufferLimit(content)) {
      const k = pathKey(d.path);
      if (!tooBigSaid.has(k)) {
        tooBigSaid.add(k);
        notify(`'${basename(d.path)}' is too large (over 4 MB) to keep a backup of its unsaved changes: save it to keep them.`, { severity: 'warning' });
      }
      return Promise.resolve(false);
    }
    const gen = d.bufGen || 0;
    const path = d.path;
    const baseHash = d.meta && typeof d.meta.hash === 'string' ? d.meta.hash : null;
    // One buffer call of a document at a time: the PC may run concurrent calls in any order, and an
    // older put landing last would leave a stale backup (or a drop would remove a newer one).
    const prev = d.backupPending;
    const p = (async () => {
      if (prev) { try { await prev; } catch { /* its own failure */ } }
      try {
        await wb.call('buffer.put', { path, baseHash, content, origin: originId() });
        if ((d.bufGen || 0) === gen) d.backedUpVersion = version;
        // One backup per file: another device's offer for it is gone now.
        if (foreign.delete(pathKey(path))) renderBanner();
        return true;
      } catch (err) {
        console.warn('[wb] buffer.put failed', path, err && err.message);
        return false;
      } finally {
        if (d.backupPending === p) d.backupPending = null;
      }
    })();
    d.backupPending = p;
    d.backupPendingVersion = version;
    return p;
  }

  /** Forget the backup of `d` (saved, reverted, closed without saving). Waits for a put in flight. */
  function dropBuffer(d) {
    if (!d) return;
    clearTimeout(d.backupTimer);
    d.backupTimer = 0;
    d.backedUpVersion = null;
    d.bufGen = (d.bufGen || 0) + 1;
    if (!buffersOn()) return;
    const path = d.path;
    if (foreign.delete(pathKey(path))) renderBanner();
    // Queued behind a put in flight, and a later put waits for it (backup() chains on backupPending).
    const p = Promise.resolve(d.backupPending)
      .catch(() => {})
      .then(() => wb.call('buffer.drop', { path }))
      .then(() => true, (err) => { console.warn('[wb] buffer.drop failed', path, err && err.message); return true; })
      .finally(() => { if (d.backupPending === p) d.backupPending = null; });
    d.backupPending = p;
    d.backupPendingVersion = null;
  }

  function currentDirtyDocs() {
    const k = curWinKey();
    return [...docs.values()].filter((d) => (d.winKey || '') === k && d.dirty);
  }

  /** wb.editors.backupAll: every dirty document backed up within timeoutMs → true (none dirty: true). */
  function backupAll({ timeoutMs = 3000 } = {}) {
    const dirty = currentDirtyDocs();
    if (!dirty.length) return Promise.resolve(true);
    if (!buffersOn()) return Promise.resolve(false);
    const all = Promise.all(dirty.map((d) => backup(d).catch(() => false))).then((r) => r.every(Boolean));
    let timer = 0;
    const timeout = new Promise((resolve) => { timer = setTimeout(() => resolve(false), Math.max(0, Number(timeoutMs) || 0)); });
    return Promise.race([all, timeout]).finally(() => clearTimeout(timer));
  }

  function backupNow() {
    if (!alive() || !buffersOn()) return;
    for (const d of currentDirtyDocs()) backup(d);
  }
  window.addEventListener('blur', backupNow);
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') backupNow(); });

  /**
   * Put a backup's text into an open, loaded document: undoable, dirty, saving against the hash the
   * backup was made from. `own`: this client's backup (already on the PC, no new put needed).
   */
  function applyBuffer(d, content, baseHash, { own = false } = {}) {
    const m = d.model;
    m.pushEditOperations([], [{ range: m.getFullModelRange(), text: content }], () => null);
    m.pushStackElement();
    if (!d.meta) d.meta = {};
    d.meta.hash = baseHash;
    d.hashed = true;
    if (own) d.backedUpVersion = m.getAlternativeVersionId();
    onDocEdited(d);
    renderTabs();
    const diskHash = d.diskHash;
    if (baseHash !== diskHash) {
      setDiskChanged(d, true);
      notify(`'${basename(d.path)}' changed on disk since these unsaved changes were made.`, {
        severity: 'warning',
        actions: [{ label: 'Compare', run: () => open(d.path, { diffWith: 'disk', preview: false }) }],
      });
    }
  }

  /** A document for a backup whose file no longer exists: empty and clean, saved create-only. */
  function readyMissingDoc(m, d) {
    createDocModel(m, d, '', null);
    d.meta = { hash: null };
    d.hashed = true;
    d.readOnly = false;
    d.readOnlyReason = '';
    d.error = '';
    d.state = 'ready';
  }

  /** Restore one of this client's backups (silently): open its tab if needed, put the text back. */
  async function restoreOwn(e) {
    let b;
    try {
      b = await wb.call('buffer.get', { path: e.path });
    } catch (err) {
      if (err && err.code === 'E_NOTFOUND') return;
      throw err;
    }
    if (!b || typeof b.content !== 'string' || !alive()) return;
    const g = grp();
    if (!g.tabs.some((t) => t.kind === 'file' && pathKey(t.path) === pathKey(e.path))) {
      const key = fileTabKey(e.path);
      g.tabs.push({ key, kind: 'file', path: e.path, ref: null, preview: false });
      if (!g.activeKey) { g.activeKey = key; g.mru = [key, ...g.mru.filter((k) => k !== key)]; }
      renderTabs();
    }
    const d = getDoc(e.path);
    await loadDoc(d);
    if (docs.get(d.key) !== d) return;
    if (d.state === 'error' && NOT_FOUND_RE.test(d.error)) readyMissingDoc(await ensureMonaco(), d);
    if (d.state !== 'ready' || d.readOnly || d.dirty || !d.model) return; // binary / large / legacy, or typed here already
    d.diskHash = d.meta && typeof d.meta.hash === 'string' ? d.meta.hash : null;
    if (norm(b.content) === d.original) { dropBuffer(d); return; } // nothing unsaved after all
    applyBuffer(d, b.content, typeof b.baseHash === 'string' ? b.baseHash : null, { own: true });
    const g2 = grp();
    const at = g2.tabs.find((t) => t.key === g2.activeKey);
    if (at && at.kind === 'file' && pathKey(at.path) === pathKey(d.path)) showTab(at, {});
  }

  function setForeign(list) {
    const mine = originId();
    foreign.clear();
    for (const e of Array.isArray(list) ? list : []) {
      if (!e || typeof e.path !== 'string' || !e.path) continue;
      if (mine && e.origin === mine) continue;
      foreign.set(pathKey(e.path), e);
    }
  }

  /** Once per workbench (retried on reconnect when it failed): own backups back, others offered. */
  function restoreBuffers() {
    if (ownRestored || restoring || !buffersOn() || !alive()) return restoring || Promise.resolve();
    restoring = (async () => {
      let list;
      try { list = await wb.call('buffer.list', {}); } catch { return; } // offline: again on 'ready'
      ownRestored = true;
      const mine = originId();
      const own = (Array.isArray(list) ? list : []).filter((e) => e && typeof e.path === 'string' && e.path && mine && e.origin === mine);
      setForeign(list);
      for (const e of own) {
        try { await restoreOwn(e); } catch (err) { console.warn('[wb] restoring unsaved changes failed', e.path, err && err.message); }
      }
      renderBanner();
    })().finally(() => { restoring = null; });
    return restoring;
  }

  const refreshForeignSoon = debounce(async () => {
    if (!buffersOn() || !alive()) return;
    let list;
    try { list = await wb.call('buffer.list', {}); } catch { return; }
    setForeign(list);
    renderBanner();
  }, 500);

  async function restoreForeign(e) {
    const k = pathKey(e.path);
    const d = docs.get(docKey(e.path));
    if (d && d.picture) {
      const g = grp();
      const t = g.tabs.find((x) => x.key === g.activeKey);
      if (t && t.kind === 'file' && pathKey(t.path) === k) await openAsText(t);
    }
    if (!d || d.state !== 'ready' || !d.model) return;
    const who = e.device || 'another device';
    if (d.dirty) {
      const choice = await dialog({
        message: `Replace your unsaved changes to '${basename(d.path)}' with those from ${who}?`,
        detail: 'Your changes here will be lost.',
        buttons: ['Replace', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (choice !== 0) return;
    }
    let b;
    try {
      b = await wb.call('buffer.get', { path: e.path });
    } catch (err) {
      if (err && err.code === 'E_NOTFOUND') { foreign.delete(k); renderBanner(); notify(`The unsaved changes from ${who} are no longer there.`, { severity: 'info' }); return; }
      notify(`Could not restore the unsaved changes from ${who}: ${err && err.message ? err.message : String(err)}`, { severity: 'error' });
      return;
    }
    if (!b || typeof b.content !== 'string' || !d.model || d.model.isDisposed()) return;
    foreign.delete(k);
    d.diskHash = d.meta && typeof d.meta.hash === 'string' ? d.meta.hash : null;
    // Taken over here: backed up again under this client's origin by the next scheduled backup.
    applyBuffer(d, b.content, typeof b.baseHash === 'string' ? b.baseHash : null);
    renderBanner();
  }

  function discardForeign(e) {
    foreign.delete(pathKey(e.path));
    renderBanner();
    wb.call('buffer.drop', { path: e.path }).catch((err) => notify(`Could not discard the unsaved changes: ${err && err.message ? err.message : String(err)}`, { severity: 'error' }));
  }

  /** The editor notification of the active file: another device's unsaved changes (Restore / Discard). */
  function renderBanner() {
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    const d = t && t.kind === 'file' ? docs.get(docKey(t.path)) : null;
    const text = !!d && (d.state === 'ready' || (d.state === 'image' && isSvg(d.path)));
    const e = text && buffersOn() && shown && shown.key === t.key && !d.readOnly ? foreign.get(pathKey(t.path)) : null;
    if (!e || dismissed.has(pathKey(t.path))) {
      if (renderSyncBanner(t, d)) return;
      banner.hidden = true;
      setChildren(banner);
      return;
    }
    const ago = relTime(Number(e.savedAt) || 0);
    const btn = (label, cls, fn) => h('button', { type: 'button', class: ['wb-btn', cls, 'small'], onClick: fn }, label);
    setChildren(banner,
      h('span', { class: 'wb-editor-banner-icon' }, ci('info')),
      h('span', { class: 'wb-editor-banner-text' }, `Unsaved changes from ${e.device || 'another device'}${ago ? `, ${ago}` : ''}`),
      h('span', { class: 'wb-editor-banner-actions' },
        btn('Restore', 'primary', () => restoreForeign(e)),
        btn('Discard', 'secondary', () => discardForeign(e))),
      actionBtn('close', 'Hide (keeps the unsaved changes on the PC)', () => { dismissed.add(pathKey(e.path)); renderBanner(); }));
    banner.hidden = false;
  }

  /**
   * Upload/Get banner of the active file (§12.4): a newer version uploaded by another PC (clean /
   * merge / conflict: Compare, Get, ×) or the conflict-markers hint. → whether it is shown.
   */
  function renderSyncBanner(t, d) {
    if (!t || t.kind !== 'file' || !d || (d.state !== 'ready' && d.state !== 'image') || !shown || shown.key !== t.key) return false;
    if (!syncM || !syncLib || !syncLib.syncOn(wb)) return false;
    const st = syncM.status;
    if (!st || !st.key || st.key.state !== 'set') return false;
    const hit = syncM.streamFile(t.path);
    if (!hit || !['clean', 'merge', 'conflict', 'markers'].includes(hit.file.state)) return false;
    const dkey = `${hit.stream.id}\n${pathKey(t.path)}`;
    if (syncDismissed.has(dkey)) return false;
    const who = hit.stream.machine && hit.stream.machine.name ? String(hit.stream.machine.name) : 'Another PC';
    const btn = (label, cls, fn) => h('button', { type: 'button', class: ['wb-btn', cls, 'small'], onClick: fn }, label);
    const close = actionBtn('close', 'Hide', () => { syncDismissed.add(dkey); renderBanner(); });
    if (hit.file.state === 'markers') {
      setChildren(banner,
        h('span', { class: 'wb-editor-banner-icon' }, ci('warning')),
        h('span', { class: 'wb-editor-banner-text' }, 'Conflict markers from Get: edit the file and remove the <<<<<<< ||||||| ======= >>>>>>> lines.'),
        close);
    } else {
      const ago = syncLib.agoText(hit.stream.at);
      const path = t.path;
      const streamId = hit.stream.id;
      setChildren(banner,
        h('span', { class: 'wb-editor-banner-icon' }, ci('cloud-download')),
        h('span', { class: 'wb-editor-banner-text' }, `${who} uploaded a newer version${ago ? ` · ${ago}` : ''}`),
        h('span', { class: 'wb-editor-banner-actions' },
          isPlainPicture(path) ? null : btn('Compare', 'secondary', () => { open(path, { diffWith: `sync:${streamId}`, preview: false }); }),
          btn('Get', 'primary', () => {
            try { Promise.resolve(wb.commands.run('termpocket.scm.getFile', path)).catch((err) => notify(String(err && err.message ? err.message : err), { severity: 'error' })); } catch (err) { console.warn('[wb] Get', err); }
          })),
        close);
    }
    banner.hidden = false;
    return true;
  }
  /** The name of the PC that uploaded stream `id` (tab labels), else "Upload". */
  function syncMachine(id) {
    const hit = syncM ? syncM.stream(id) : null;
    const n = hit && hit.stream && hit.stream.machine ? hit.stream.machine.name : '';
    return typeof n === 'string' && n.trim() ? n.trim() : 'Upload';
  }
  loadSyncLib(wb).then((lib) => {
    if (!lib || !alive()) return;
    syncLib = lib;
    syncM = lib.syncModel(wb);
    syncM.on(() => { if (!alive()) return; renderBanner(); renderTabsSoon(); });
    renderBanner();
    renderTabsSoon();
  }).catch((err) => console.warn('[wb] Upload/Get in the editor', err));

  /* ------------------------------------------------------------- changes on disk */
  // fs.changed (file services): a clean open document is re-read; a dirty one is marked "changed on
  // disk" when its file's hash moved (the next save raises the conflict anyway).
  const diskPaths = new Set();
  let diskOverflow = false;
  const handleDiskChanges = debounce(() => {
    const all = diskOverflow;
    const keys = new Set(diskPaths);
    diskOverflow = false;
    diskPaths.clear();
    const k = curWinKey();
    const pics = shownPictures();
    if (pics) for (const p of pics.pictures) if (p.ref == null && (all || keys.has(pathKey(p.path)))) p.changed();
    for (const d of [...docs.values()]) {
      if ((d.winKey || '') !== k || d.state !== 'ready' || !d.model || d.deleted) continue;
      if (!all && !keys.has(pathKey(d.path))) continue;
      if (!d.dirty) refreshIfClean(d);
      else checkDisk(d);
    }
  }, 150);
  async function checkDisk(d) {
    if (!d.hashed) { setDiskChanged(d, true); return; }
    try {
      const r = await wb.call('fs.read', { path: d.path });
      if (!d.dirty) return;
      setDiskChanged(d, !r || r.hash !== (d.meta && d.meta.hash));
    } catch (err) {
      if (NOT_FOUND_RE.test(err && err.message)) setDiskChanged(d, true);
    }
  }
  wb.onVsc('fs.changed', (p) => {
    if (!p || typeof p !== 'object') return;
    if (p.overflow) diskOverflow = true;
    for (const c of Array.isArray(p.changes) ? p.changes : []) if (c && typeof c.path === 'string') diskPaths.add(pathKey(c.path));
    handleDiskChanges();
  });
  wb.onVsc('buffer.changed', (p) => {
    if (!p || typeof p.path !== 'string' || !buffersOn()) return;
    const self = conn && conn.info && conn.info.clientId;
    if (p.by && self && p.by.client === self) return;
    if (p.op === 'drop') { if (foreign.delete(pathKey(p.path))) renderBanner(); return; }
    refreshForeignSoon(); // the event has no origin: buffer.list has it
  });

  /* ------------------------------------------------- tabs in the folder's state document */
  // Read once the shared document is there (wb.state.ready); never written before (it would replace
  // the folder's tabs with this window's empty list). Then live (Mirror): every device of the folder
  // shows the same tabs.
  // * Another device's `editors` change is merged into this device's tabs (tabsync.js reconcileTabs,
  //   against lastShared): tab objects are kept by key, nothing is asked, a tab with unsaved changes
  //   here is held. It waits while this device is busy with its tabs (a Save dialog of closeTab, a
  //   Ctrl+Tab cycle, a tab drag); this device's own writes wait for it meanwhile.
  // * This device's changes are written ~50 ms later (and sent at once) when they differ from
  //   lastShared; `active` only when the user chose it here, so a device that does not follow never
  //   pushes its own active editor back.
  // * Follow: another device's new active editor is shown after FOLLOW_WAIT_MS (the newest wins),
  //   never focused, never while this editor has focus and was typed in the last 2 s, and while the
  //   workbench is hidden only once it is visible again.
  async function initSharedState() {
    const st = sharedState();
    if (st) {
      try { await st.ready; } catch { /* the document stays local */ }
      if (!alive() || !sharedState()) return;
      stateReady = true;
      const g = grp();
      const hadShown = !!(shown && shown.key);
      const doc = st.get('editors');
      fillTabs(g, doc, { shared: true });
      lastShared = parseTabsDoc(doc);
      lastSharedSig = tabsSig(lastShared);
      if (typeof st.onChange === 'function') st.onChange(onSharedChange);
      renderTabs();
      const t = g.tabs.find((x) => x.key === g.activeKey);
      if (t && !hadShown) showTab(t, {});
    }
    restoreBuffers();
  }
  Promise.resolve().then(initSharedState).catch((err) => console.warn('[wb] editor state', err));

  function onSharedChange(keys, by) {
    if (!alive() || !by || by.self || !Array.isArray(keys) || !keys.includes('editors')) return;
    pendingRemote = { device: String(by.device || '') };
    clearTimeout(remoteTimer);
    remoteTimer = setTimeout(applyRemoteEditors, 0);
  }
  /** This device is in the middle of something with its tabs: another device's change waits. */
  const editorBusy = () => closing > 0 || cycle != null || (typeof strip.isDragging === 'function' && strip.isDragging());

  /**
   * Write this device's tabs into the folder's `editors` when they differ from lastShared. `active`
   * (the first of these that is among the tabs written): this device's when the user chose it here
   * since lastShared, the shared one, this device's.
   */
  function writeShared() {
    sharedTimer = 0;
    const st = sharedState();
    if (!st || !stateReady || !alive()) return;
    if (pendingRemote) return; // merged first: applyRemoteEditors renders, and that writes the result
    // The first state.get failed (offline): never replace the folder's tabs with these; once the
    // document arrives the merge (another device's change) or the next tab change writes them.
    if (!sharedLoaded(st)) return;
    const g = groups.get(curWinKey());
    if (!g) return;
    const doc = sharedDoc(g.tabs, null);
    const written = new Set(doc.tabs.map((t) => tabKey(t.path, t.ref || null)));
    doc.active = [localActive ? g.activeKey : null, lastShared && lastShared.active, g.activeKey].find((k) => k && written.has(k)) || null;
    localActive = false;
    const sig = tabsSig(doc);
    if (sig === lastSharedSig) return;
    try { st.set('editors', doc); } catch (err) { console.warn('[wb] editors state', err && err.message); return; }
    lastShared = parseTabsDoc(doc);
    lastSharedSig = sig;
    st.flush();
  }
  /** A tab change of this device still waiting for its write: now (hidden, the page goes away). */
  function writeSharedNow() {
    if (!sharedTimer) return;
    clearTimeout(sharedTimer);
    writeShared();
  }
  window.addEventListener('pagehide', writeSharedNow);
  document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'hidden') writeSharedNow(); });

  /** Merge another device's `editors` into this device's tabs (never asks, never takes the focus). */
  function applyRemoteEditors() {
    clearTimeout(remoteTimer);
    remoteTimer = 0;
    const st = sharedState();
    if (!pendingRemote || !st || !stateReady || !alive()) return;
    if (editorBusy()) { remoteTimer = setTimeout(applyRemoteEditors, BUSY_RETRY_MS); return; }
    const device = pendingRemote.device || 'another device';
    pendingRemote = null;
    const g = grp();
    const remote = parseTabsDoc(st.get('editors'));
    const sig = tabsSig(remote);
    if (sig === lastSharedSig) { persistTabs(); return; } // nothing new; a held-back write of this device goes now
    const base = lastShared;
    const res = reconcileTabs({ base, local: g.tabs, remote, dirty: (t) => isTabDirty(t) });
    const byKey = new Map(g.tabs.map((t) => [t.key, t]));
    const next = res.tabs.map((e) => {
      const t = byKey.get(e.key);
      if (!t) return { key: e.key, kind: e.ref ? 'diff' : 'file', path: e.path, ref: e.ref, preview: e.preview };
      t.preview = e.preview;
      if (e.held && !t.held) {
        notify(`'${basename(t.path)}' was closed on ${device}; kept here because it has unsaved changes.`, { severity: 'info' });
      }
      if (e.held) t.held = true; else delete t.held;
      return t;
    });
    const keys = new Set(next.map((t) => t.key));
    const prevActive = g.activeKey;
    const prevIndex = g.tabs.findIndex((t) => t.key === prevActive);
    const gone = g.tabs.filter((t) => !keys.has(t.key));
    g.tabs.splice(0, g.tabs.length, ...next);
    g.mru = [...g.mru.filter((k) => keys.has(k)), ...next.map((t) => t.key).filter((k) => !g.mru.includes(k))];
    for (const t of gone) releaseTab(t); // closed on the other device: not in Reopen Closed Editor
    lastShared = remote;
    lastSharedSig = sig;

    const remoteActive = res.active;
    const activeMoved = !!remoteActive && remoteActive !== (base && base.active);
    if (!prevActive || !keys.has(prevActive)) {
      // The shown editor was closed there (or none was shown): the other device's choice when
      // following, else this device's most recent one.
      g.activeKey = null;
      const pick = (following() && remoteActive) || g.mru.find((k) => keys.has(k))
        || (next[Math.min(Math.max(prevIndex, 0), next.length - 1)] || {}).key || null;
      if (pick && pick === remoteActive && following()) {
        // Shown after the follow wait like any follow (Explorer previews there cost one read here).
        g.activeKey = pick;
        g.mru = [pick, ...g.mru.filter((k) => k !== pick)];
        renderTabs();
        emitActive();
        renderCrumbs(next.find((t) => t.key === pick) || null);
        showSeq++; // a show still loading (of a tab closed there) must not replace the placeholder
        if (wb.visible) showPlaceholder('loading');
        awaitingShow = true;
        followSoon(pick);
      } else if (pick) activate(pick, { remote: true });
      else { renderTabs(); emitActive(); renderCrumbs(null); }
      return;
    }
    renderTabs();
    // localActive: the user chose an editor here that is not written yet (it goes next): newer than
    // this change, so it is not followed (both devices end on the choice made here).
    if (!activeMoved || !following() || localActive) return;
    if (remoteActive !== g.activeKey) followSoon(remoteActive);
    else cancelFollow(); // already there: the newest wins
  }

  /** Show another device's active editor after FOLLOW_WAIT_MS (the newest wins). */
  function followSoon(key) {
    clearTimeout(followTimer);
    follow = { key };
    followTimer = setTimeout(runFollow, FOLLOW_WAIT_MS);
  }
  /** This device's own choice (or the toggle) is newer than a follow still waiting. */
  function cancelFollow() {
    clearTimeout(followTimer);
    followTimer = 0;
    follow = null;
    showAwaited();
  }
  function runFollow() {
    followTimer = 0;
    const f = follow;
    if (!f || !alive()) return;
    const g = grp();
    if (!following() || !g.tabs.some((t) => t.key === f.key)) { follow = null; showAwaited(); return; }
    if (g.activeKey === f.key && !awaitingShow && shown && shown.key === f.key) { follow = null; return; }
    // Never under the hands of someone typing here, nor during a drag / Ctrl+Tab / Save dialog.
    const since = Date.now() - lastInput;
    const typing = !awaitingShow && since < TYPING_MS && editorHasFocus();
    if (typing || editorBusy() || pendingRemote) {
      followTimer = setTimeout(runFollow, typing ? TYPING_MS - since + 50 : BUSY_RETRY_MS);
      return;
    }
    follow = null;
    activate(f.key, { remote: true });
  }
  /** The active tab a merge chose, waiting for a follow that was dropped: shown now. */
  function showAwaited() {
    if (!awaitingShow) return;
    awaitingShow = false;
    const g = grp();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    if (!t) return;
    if (wb.visible) showTab(t, { remote: true });
    else showLater = true;
  }

  /* ---------------------------------------------------------------------- events */

  wb.onVsc('diagnostics.changed', () => refreshAllMarkers());
  wb.onVsc('editor.changed', (p) => { if (followPc && p && p.active && p.active.path) followTo(p.active); });
  wb.onWindowChange(() => {
    saveViewState();
    cycle = null;
    const g = grp();
    renderTabs();
    const t = g.tabs.find((x) => x.key === g.activeKey);
    if (t) showTab(t, {});
    else { renderCrumbs(null); emitActive(); }
    refreshAllMarkers();
  });
  wb.onWorkspaceChange(() => { const g = grp(); renderCrumbs(g.tabs.find((x) => x.key === g.activeKey) || null); renderTabsSoon(); });
  wb.onVisibilityChange((v) => {
    if (!v) {
      saveViewState();
      backupNow();
      writeSharedNow();
      return;
    }
    if (showLater) {
      // Another device's choice made while hidden.
      const g = grp();
      const t = g.tabs.find((x) => x.key === g.activeKey);
      if (t) showTab(t, { remote: true });
    }
    const d = activeDoc();
    if (d) refreshIfClean(d);
    recheckPictures();
    if (codeEditor) codeEditor.layout();
  });
  let gone = false;
  /** The workbench is thrown away: its pictures go (their reads stop, their memory is freed). */
  function dispose() {
    if (gone) return;
    gone = true;
    if (typeof offReady === 'function') offReady();
    for (const d of docs.values()) releasePicture(d);
    for (const [key, o] of [...diffOrig]) if (o.pictures) releaseDiff(key);
  }
  /** The pictures on screen after the workbench was hidden or the connection was gone. */
  function recheckPictures() {
    const pics = shownPictures();
    if (pics) for (const p of pics.pictures) if (p.state === 'ready' || p.state === 'missing' || p.lost) p.changed();
  }
  const offReady = wb.app.conn.on('ready', () => {
    if (gone) return;
    noPictures = false; // the PC may have been updated
    if (alive()) recheckPictures();
    refreshAllMarkers();
    if (!buffersOn() || !alive()) return;
    if (!ownRestored) restoreBuffers();
    else refreshForeignSoon();
    // Unsaved text typed while offline: back it up now that the PC answers again.
    for (const d of currentDirtyDocs()) if (d.backedUpVersion !== (d.model && !d.model.isDisposed() ? d.model.getAlternativeVersionId() : null)) scheduleBackup(d);
  });

  renderTabs();
  setFollow(VSC ? followPc : followDevices);

  /* ---------------------------------------------------------------------- API */
  return {
    open,
    active,
    dispose,
    onActiveChange(fn) { activeListeners.add(fn); return () => activeListeners.delete(fn); },
    /** Tab list changes (open/close/dirty/activate) — the explorer's OPEN EDITORS section. */
    onTabsChange(fn) { tabsListeners.add(fn); return () => tabsListeners.delete(fn); },
    tabs: () => { const g = grp(); return g.tabs.map((t) => tabInfo(t, g)); },
    activate: (key) => activate(key, { focus: true }),
    closeKey: (key) => closeTab(key),
    saveActive,
    saveAll,
    /** Hot exit: back up every unsaved document → Promise<boolean> (true: all backed up, or none dirty). */
    backupAll,
    /** Number of documents with unsaved changes in this window. */
    dirtyCount: () => currentDirtyDocs().length,
    /** H5: absolute paths of this window's documents with unsaved changes (as isDirty takes them). */
    dirtyPaths: () => currentDirtyDocs().map((d) => d.path),
    /**
     * The unsaved text of this window's documents: [{path, content, baseHash}] (baseHash: the hash of
     * the text they were loaded from, or null). The Code tab carries them into the server copy.
     */
    dirtyTexts: () => currentDirtyDocs().filter((d) => d.model && !d.model.isDisposed()).map((d) => ({
      path: d.path,
      content: d.model.getValue(),
      baseHash: d.meta && typeof d.meta.hash === 'string' ? d.meta.hash : null,
    })),
    /** H5: fn(paths) when the set of unsaved documents changes (one call per animation frame) → off. */
    onDirtyChange(fn) { dirtyListeners.add(fn); return () => { dirtyListeners.delete(fn); }; },
    closeActive: () => { const g = grp(); return g.activeKey ? closeTab(g.activeKey) : Promise.resolve(true); },
    /** Close every tab of a path (after delete); force = drop unsaved edits. */
    async closePath(path, { force = false } = {}) {
      const g = grp();
      for (const t of g.tabs.filter((x) => x.path && (pathKey(x.path) === pathKey(path) || pathKey(x.path).startsWith(pathKey(path) + '\\') || pathKey(x.path).startsWith(pathKey(path) + '/')))) {
        await closeTab(t.key, { force });
      }
    },
    /** A file or folder was renamed: re-key its tabs and models (keeps unsaved edits). */
    renamePath(from, to) {
      const g = grp();
      const fk = pathKey(from);
      const remap = (p) => {
        const k = pathKey(p);
        if (k === fk) return to;
        if (k.startsWith(fk + '\\') || k.startsWith(fk + '/')) return to + p.slice(from.replace(/[\\/]+$/, '').length);
        return null;
      };
      for (const t of g.tabs) {
        const np = t.path && remap(t.path);
        if (!np) continue;
        const d = docs.get(docKey(t.path));
        if (d) {
          const oldPath = d.path;
          docs.delete(d.key);
          d.path = np;
          if (d.picture) d.picture.path = np;
          d.key = docKey(np);
          docs.set(d.key, d);
          if (d.dirty) dirtyChanged();
          // The backup of unsaved text is keyed by path: move it with the file.
          if (d.dirty && buffersOn()) {
            const pending = d.backupPending;
            dropBuffer(d); // the new path has no backup yet
            Promise.resolve(pending)
              .then(() => wb.call('buffer.drop', { path: oldPath }))
              .catch((err) => console.warn('[wb] buffer.drop failed', oldPath, err && err.message));
            scheduleBackup(d);
          }
        }
        const oldKey = t.key;
        t.path = np;
        t.key = t.kind === 'diff' ? diffTabKey(np, t.ref) : fileTabKey(np);
        // The diff's original side is keyed by tab: move it (else it leaks and is fetched again).
        const o = diffOrig.get(oldKey);
        if (o && oldKey !== t.key) { diffOrig.delete(oldKey); diffOrig.set(t.key, o); }
        if (o && o.pictures) for (const p of o.pictures) if (p.ref == null) p.path = np;
        if (g.activeKey === oldKey) g.activeKey = t.key;
        g.mru = g.mru.map((k) => (k === oldKey ? t.key : k));
        if (shown && shown.key === oldKey) shown.key = t.key;
      }
      renderTabs();
      const at = g.tabs.find((x) => x.key === g.activeKey);
      renderCrumbs(at || null);
      emitActive();
    },
    isDirty: (path) => { const d = docs.get(docKey(path)); return !!(d && d.dirty); },
    /** Paths with unsaved edits (this window) that are `path` or inside the folder `path`. */
    dirtyUnder(path) {
      const k = pathKey(path);
      const out = [];
      for (const d of docs.values()) {
        if (d.winKey !== wb.windowKey || !d.dirty) continue;
        const dk = pathKey(d.path);
        if (dk === k || dk.startsWith(k + '\\') || dk.startsWith(k + '/')) out.push(d.path);
      }
      return out;
    },
    /** Most recently used paths of this window's editors (quick open "recently opened"). */
    recent: () => {
      const g = grp();
      const seen = new Set();
      const out = [];
      for (const k of g.mru) { const t = g.tabs.find((x) => x.key === k); if (t && !seen.has(pathKey(t.path))) { seen.add(pathKey(t.path)); out.push(t.path); } }
      for (const t of g.tabs) if (!seen.has(pathKey(t.path))) { seen.add(pathKey(t.path)); out.push(t.path); }
      for (const c of [...g.closed].reverse()) if (!seen.has(pathKey(c.path))) { seen.add(pathKey(c.path)); out.push(c.path); }
      return out;
    },
    focus() { const ed = currentEditor(); if (ed) ed.focus(); else if (shownPictures()) imageView.focus(); },
    /** Reveal a position in the active editor (palette ':' go to line). */
    revealLine(line, column) {
      const ed = currentEditor();
      if (ed) { revealPos(ed, line, column); ed.focus(); return; }
      const a = active();
      if (a && a.kind === 'file' && a.state === 'image' && isSvg(a.path)) open(a.path, { line, column });
    },
    /** Promise<monaco> (loads it). */
    get monaco() { return ensureMonaco(); },
    /** The Monaco editor of the active tab (code editor or the modified side of a diff), or null. */
    get editor() { return currentEditor(); },
    get followPc() { return followPc; },
    /** The Follow toggle (VS Code on the PC, or the other devices of a shared folder). */
    setFollowPc: setFollow,
    /** A shared folder: this device shows the active editor other devices choose (wb.followDevices). */
    get followDevices() { return SHARED && followDevices; },
    refreshMarkers: () => refreshAllMarkers(),
  };
}

/** Large grey app mark for the empty editor (letterpress, as in VS Code). Static markup. */
function letterpress() {
  // The TermPocket mark (">_" under the pocket's lip), one colour like VS Code's letterpress.
  const tpl = document.createElement('template');
  tpl.innerHTML = '<svg viewBox="0 0 512 512" width="100%" height="100%" fill="none" stroke="currentColor" stroke-linecap="round" stroke-linejoin="round">'
    + '<path d="M102.4 169H409.6" stroke-width="30"/>'
    + '<path d="M120.3 200V348.2a53.8 53.8 0 0 0 53.8 53.8H337.9a53.8 53.8 0 0 0 53.8-53.8V200" stroke-width="12"/>'
    + '<g transform="translate(256 291.8) scale(0.6) translate(-256 -256)" stroke-width="47"><path d="M130.6 161.3 233 256 130.6 350.7"/><path d="M271.4 350.7H381.4"/></g></svg>';
  return tpl.content.firstElementChild;
}
