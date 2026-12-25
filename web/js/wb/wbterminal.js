// TERMINAL panel view (builder C), VS Code style: the active terminal fills the panel, the
// terminal tabs list sits on the right (icon + name, hover trash, context menu, resizable).
// Terminals are THAT VS Code window's (terminals.list / terminals.changed):
//   * mirrored ones (isMirror + ptyId) → the agent PTY view (termview.js, full history, input);
//   * ordinary ones → the Live view (vsterm.js: terminals.attach / term.raw / terminals.input).
// Both views are reused as-is, embedded into a pane (openView embed), with their own header hidden
// by CSS and the Dark Modern terminal colours passed as ctx.termTheme.
// "+" = terminals.create (mirrored by default, so it has its whole history here); the chevron
// offers an ordinary VS Code terminal; trash = terminals.dispose.
//
// Without a VS Code window (source without the 'vscode' capability, e.g. the desktop app's
// workspace source, backend.js) the panel lists the machine's durable terminals instead (pty.*
// through the backend's terminals.* shim): create / attach / kill / rename, all in the agent PTY
// view. Closing the panel or the window only detaches; the terminals keep running.
// With a folder open (wb.windowId = the workspace id) the list is that folder's terminals only, as in
// VS Code. "Show Other Terminals on This PC" (a check item in the "…" menu, the "∨" menu and a tab's
// context menu; off by default, store wbTermShowOthers) adds the machine's other terminals as a
// collapsible "Other terminals on this PC" group under them (click: attach here without moving it;
// context menu: Move to this Folder = terminals.assign). While it is off, terminals.others is never
// asked and the `others` of terminals.changed are ignored. The order and the active terminal live in
// the folder's state document (wb.state key `terminals`), adopted live when another device changes them.
// Terminals v2 (feature `pty2`): a terminal ended by a reboot is dormant ("(ended by restart 09:12)",
// Restart Terminal / Restart All Terminals / Remove Terminal), killing asks only when something runs
// (terminals.procs), "New Claude Terminal", the "After a Restart" setting (terminals.policy), and new
// terminals are created at the panel's size (no fit afterwards).
// Names (PROTOCOL §10.17): a durable terminal's tab shows its sessionLabel() (backend.js `name`: the
// user's name, else the running program's OSC 0/2 title, else the shell), and so does a mirrored VS Code
// terminal once its session has a user name or a program title; pty.changed re-labels the tabs.
// "Reset name" (feature `ptyTitle`) drops the user's name. "Arabic/RTL Display" toggles the shared
// RTL setting (rtlview.js).
// Shells (workspace source): the "+" dropdown lists the PC's shells (pty.shells: "New Terminal: Git Bash",
// "New Terminal: PowerShell", …, the default one marked) and "Set Default Shell…", a quick pick that stores
// the choice in config.json (pty.setDefaultShell); "+" itself starts the default shell. An older PC without
// pty.shells keeps the plain menu.
// Always-on (desktop app: workbench.js app.alwaysOn): while the PC of this window's folder is offline —
// also in a copy on this computer linked to an offline PC — its terminals of that folder are listed
// under "Terminals on <PC>" from the shelf (sync.shelf.list on this computer: the last output each one
// left on the relay, "WINDOWS-PC (offline) · last output 14:02"); one opens read-only (termview.js
// readOnly, sync.shelf.get). The list goes when the PC is back.

import { h, store, clamp, resizer, debounce, VSCODE_TERM_THEME, VSCODE_TERM_LOOK, OS, termFont, termFontSize, termFontKey } from '../ui.js';
import { openTermView, hasFeature } from '../termview.js';
import {
  endedText, isRestorable, sessionLabel, renamePrefill, canResetName, shellChoices, newTerminalItems, defaultShellPicks,
} from '../termseq.js';
import { getRtlSetting, toggleRtlSetting, RTL_MENU_LABEL } from '../rtlview.js';
import { openVsTermView, setMirrorDefault, getMirrorDefault, MIRROR_PROFILE } from '../vsterm.js';
import {
  ensureCss, useShell, cicon, createTree, contextMenu, onVsc, registerCommand, actionBtn, windowFolders, errText,
  notify, reportError, confirm,
  once,
} from './c-common.js';
import { shelfRowText, shelfBannerText } from './alwayson.js';

const TABS_W_KEY = 'wbTermTabsW';
const MIRROR_TIP_KEY = 'wbTermMirrorTip'; // the one-time "make new terminals phone-visible" tip was shown
const CALL_TIMEOUT_MS = 15000;
const CREATE_TIMEOUT_MS = 30000; // terminals.create: pty.create {ws} resolves the workspace first
const CREATED_MAX = 200;         // termpocket.ptyCreated.<uid>: the terminals this device created (newest kept)

/**
 * Remember that this device created the terminal `uid` (store termpocket.ptyCreated.<uid> = 1, at
 * most CREATED_MAX, the oldest dropped). An older PC (no size ranks) lets the creator own the size.
 */
function noteCreated(uid) {
  if (typeof uid !== 'string' || !uid) return;
  const prev = store.get('ptyCreated.index', []);
  const list = (Array.isArray(prev) ? prev : []).filter((u) => typeof u === 'string' && u && u !== uid);
  list.push(uid);
  while (list.length > CREATED_MAX) store.del(`ptyCreated.${list.shift()}`);
  store.set(`ptyCreated.${uid}`, 1);
  store.set('ptyCreated.index', list);
}
const createdHere = (uid) => typeof uid === 'string' && !!uid && store.get(`ptyCreated.${uid}`, 0) === 1;
/** The Zoom to Fit key a viewer handles in the terminal (termview.js desktopKeys). */
const zoomFitKey = () => (OS === 'mac' ? '⌘0' : 'Ctrl+0');
const OTHERS_KEY = 'wbTermOthersCollapsed';
const SHOW_OTHERS_KEY = 'wbTermShowOthers'; // the "Other terminals on this PC" group is listed (off by default)
const SHOW_OTHERS_LABEL = 'Show Other Terminals on This PC';
const NARROW_W = 80;
const SHELLS_TIMEOUT_MS = 5000;
const SHELLS_TTL_MS = 60000; // the PC's shells are asked again after this long (or after Set Default Shell)

/** VS Code "Dark Modern" terminal colours (panel background #181818) — shared with the Terminals tab. */
export { VSCODE_TERM_THEME };

/** The workbench drives a VS Code window (else: the machine's own terminals, see above). */
const vscodeMode = (wb) => typeof wb.can !== 'function' || wb.can('vscode');

/** " (ended by restart 09:12)" / " (exited)" after a durable terminal's name, or ''. */
function termDesc(t) {
  if (!t.pty) return '';
  if (t.dormant) return ` (${endedText(t.dormant, { lower: true })})`;
  return t.exited ? ' (exited)' : '';
}

/** "Ended by restart 09:12 — Restart starts it again in C:\proj and resumes Claude". */
function dormantTip(d) {
  if (d.restorable === false) return `${endedText(d)} — it ran a program, not a shell, so it is not started again`;
  return `${endedText(d)} — Restart starts it again in ${d.lastCwd || 'its folder'}${d.claude ? ' and resumes Claude' : ''}`;
}

function callT(wb, m, p, ms = CALL_TIMEOUT_MS) {
  return new Promise((resolve, reject) => {
    const who = vscodeMode(wb) ? 'VS Code' : 'The PC';
    const t = setTimeout(() => reject(new Error(`${who} did not answer ${m} within ${Math.round(ms / 1000)} s`)), ms);
    Promise.resolve().then(() => wb.call(m, p)).then((r) => { clearTimeout(t); resolve(r); }, (e) => { clearTimeout(t); reject(e); });
  });
}

/* ------------------------------------------------------------------ view */

function mountTerminal(wb, container, hooks, panelCtx) {
  ensureCss();
  const app = wb.app;
  const conn = app.conn;
  const vsc = vscodeMode(wb); // fixed for the workbench's life (one source per workbench)
  let terms = [];          // terminals.list of the current window
  let loaded = false;
  let loading = false;
  let listError = null;
  let sessions = [];       // pty.list (for mirrored terminals)
  let others = [];         // terminals.others: the machine's terminals outside this folder (only while shown)
  let othersCollapsed = !!store.get(OTHERS_KEY, false);
  let othersShown = store.get(SHOW_OTHERS_KEY, false) === true;
  // Always-on: the offline PC's shelf terminals of this folder (see the header).
  const ao = !vsc && app && app.alwaysOn && typeof app.alwaysOn.offlinePc === 'function' && app.thisComputer ? app.alwaysOn : null;
  let shelf = [];          // [{tid: 'shelf:<id>', shelf: true, id, ws, name, cwd, cols, rows, at}], newest output first
  let shelfPc = null;      // {engineId, name, ws}: the offline PC they are of
  let shelfSeq = 0;
  let shelfWatch = null;   // {id, off}: sync.shelf.changed of that PC (this computer's engine)
  let termState = null;    // wb.state 'terminals' {order, active} last read or written
  let stateReady = false;
  let lastSavedState = '';
  let activeTid = null;
  let pendingSelect = null; // tid created from here: select it when it shows up
  // The terminal last shown per VS Code window. While the agent restarts the window list empties and
  // the window comes back: the panel then returns to the same terminal (not VS Code's active one).
  const lastActive = new Map(); // windowId → tid
  let restoreTid = null;    // consumed by the first list after a window change
  let visible = false;
  let disposed = false;
  let windowId = wb.windowId;
  let seq = 0;
  const views = new Map(); // tid → { pane, api, kind, state }
  const fitOnOpen = new Set(); // tids of mirrored terminals created here: fit them to the panel once
  const offs = [];
  /** The PC's terminal host speaks terminals v2 (dormant / restore / procs / policy / Claude). */
  const pty2 = () => !vsc && hasFeature(conn, 'pty2');
  /** The host names terminals by the program's title and resets user names (PROTOCOL §10.17). */
  const ptyTitle = () => hasFeature(conn, 'ptyTitle');
  /** The pty session behind a mirrored VS Code terminal (pty.list / pty.changed), or null. */
  const mirrorSession = (t) => (t && t.isMirror && t.ptyId ? sessions.find((s) => s.id === t.ptyId) || null : null);
  /**
   * The name a tab shows: a durable terminal's sessionLabel (backend.js), a mirrored terminal's session
   * label once the host names it (a user name or a program title), else VS Code's own name.
   */
  function labelOf(t) {
    if (!t) return 'Terminal';
    const ms = mirrorSession(t);
    if (ms && (ms.titleSet === true || (typeof ms.programTitle === 'string' && ms.programTitle))) return sessionLabel(ms);
    return t.name || 'Terminal';
  }
  /** The user named this terminal (Reset name can drop that name). */
  const userNamed = (t) => (t && t.pty ? t.titleSet === true : !!(mirrorSession(t) && mirrorSession(t).titleSet === true));
  let restoringAll = false;
  /** pty.shells as shellChoices() made it (null: not loaded, or an older PC), and when it was asked. */
  let shells = null;
  let shellsAt = 0;
  let shellsLoading = null;

  const ctx = {
    conn,
    vs: app.vs,
    getSession: (id) => sessions.find((s) => s.id === id) || sessionOfOther(id),
    get windowsPty() { return app.windowsPty; },
    // VS Code's terminal look: Dark Modern colours, the editor font of the OS (Consolas 14 px on
    // Windows, Menlo 12 px on a Mac; ui.js termFont), line height 1, a steady block cursor.
    look: 'vscode',
    termTheme: VSCODE_TERM_THEME,
    termFont: termFont(),
    // Size owners on a PC without size ranks (termview.js): this window is on the terminal's PC, or
    // this device created the terminal.
    local: !!(app && app.local),
    createdHere,
    // The Live view's "reload this window" confirmation, in VS Code's modal style.
    confirm: ({ title, message, confirmText }) => confirm({ message: title, detail: message, primary: confirmText, type: 'info' }),
    // "Open a phone-visible terminal" (Live view notice): create a mirrored one here and switch to it.
    openPhoneVisible: () => createTerminal({ mirror: true }),
  };

  /* ---------------------------------------------------------------- DOM */

  const main = h('div', { class: 'wbc-term-main' });
  const empty = h('div', { class: 'wbc-term-empty', hidden: true });
  main.append(empty);
  const sash = h('div', { class: 'wbc-term-sash', role: 'separator', 'aria-orientation': 'vertical', 'aria-label': 'Resize terminal tabs' });
  const newBtn = actionBtn('add', 'New Terminal (Ctrl+Shift+`)', () => createTerminal({ mirror: true }));
  const moreBtn = actionBtn('chevronDown', vsc ? 'Launch Profile...' : 'More Terminal Actions...', (e) => profileMenu(e.currentTarget));
  const killBtn = actionBtn('trash', 'Kill the Active Terminal Instance', () => { if (activeTid && !isShelf(activeTid)) killTerminal(activeTid); });
  // VS Code shows these in the panel's title bar (next to maximize / close).
  const tabsBar = h('div', { class: 'wbc-panel-actions wbc-term-actions' }, newBtn, moreBtn, killBtn,
    actionBtn('ellipsis', 'Views and More Actions...', (e) => moreMenu(e.currentTarget)));
  const actionsInTitle = !!(panelCtx && panelCtx.actions instanceof Element);
  if (actionsInTitle) panelCtx.actions.append(tabsBar);
  const tabsScroll = h('div', { class: 'wbc-scroll' });
  const tabs = h('div', { class: 'wbc-term-tabs', role: 'region', 'aria-label': 'Terminal tabs' },
    actionsInTitle ? null : h('div', { class: 'wbc-term-tabs-bar' }, tabsBar), tabsScroll);
  const root = h('div', { class: 'wbc-view wbc-term', 'aria-label': 'Terminal' }, main, sash, tabs);
  container.append(root);

  const tabsW = () => clamp(Number(store.get(TABS_W_KEY, 170)) || 170, 46, 480);
  tabs.style.width = `${tabsW()}px`;
  resizer(sash, {
    get: () => tabs.getBoundingClientRect().width,
    set: (w) => { tabs.style.width = `${w}px`; renderTabs(); },
    min: 46,
    max: 480,
    invert: true,
    onEnd: (w) => store.set(TABS_W_KEY, Math.round(w)),
  });

  const tree = createTree({
    label: 'Terminals',
    roots: () => terms.map((t) => ({ id: t.tid, t })),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', n.id === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const v = views.get(t.tid);
      row.title = tabTooltip(t);
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon(t.isMirror ? 'remote' : 'terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, labelOf(t)),
        termDesc(t) ? h('span', { class: ['wbc-term-desc', t.dormant && 'dormant'] }, termDesc(t)) : null,
        v && v.state ? h('span', { class: ['wbc-term-dot', v.state === 'err' ? 'err' : 'warn'], title: v.state === 'err' ? 'Disconnected' : 'Needs attention' }) : null,
        h('span', { class: 'wbc-row-end wbc-hover-actions' },
          actionBtn('trash', 'Kill Terminal', () => killTerminal(t.tid))));
    },
    onOpen: (n) => select(n.id, { focus: true }),
    onContext: (n, e) => tabMenu(n.t, e.clientX, e.clientY),
    onKey: (n, e) => {
      if (e.key === 'Delete') { killTerminal(n.id); return true; }
      if (e.key === 'F2') { renameTerminal(n.t); return true; }
      return false;
    },
  });
  tree.el.classList.add('wbc-term-list');
  tabsScroll.append(tree.el);

  // "Other terminals on this PC" (a folder is open, Show Other Terminals on This PC is on): a header that
  // collapses, and its own list.
  const othersChevron = h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('chevronRight', { size: 16 }));
  const othersCount = h('span', { class: 'wbc-term-others-count' });
  const othersHead = h('div', {
    class: 'wbc-term-others-head', role: 'button', tabindex: '0', title: 'Terminals of other folders, or of no folder, on this PC',
  }, othersChevron, h('span', { class: 'wbc-label' }, 'Other terminals on this PC'), othersCount);
  othersHead.addEventListener('click', () => setOthersCollapsed(!othersCollapsed));
  othersHead.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); setOthersCollapsed(!othersCollapsed); }
  });
  const othersTree = createTree({
    label: 'Other terminals on this PC',
    roots: () => (othersCollapsed ? [] : others.map((t) => ({ id: `o:${t.tid}`, t }))),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', 'wbc-term-other', n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const v = views.get(t.tid);
      row.title = tabTooltip(t);
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon('terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, labelOf(t)),
        h('span', { class: 'wbc-term-desc' }, ` — ${folderLabel(t)}`),
        termDesc(t) ? h('span', { class: ['wbc-term-desc', t.dormant && 'dormant'] }, termDesc(t)) : null,
        v && v.state ? h('span', { class: ['wbc-term-dot', v.state === 'err' ? 'err' : 'warn'], title: v.state === 'err' ? 'Disconnected' : 'Needs attention' }) : null);
    },
    onOpen: (n) => select(n.t.tid, { focus: true }),
    onContext: (n, e) => otherMenu(n.t, e.clientX, e.clientY),
    onKey: (n, e) => {
      if (e.key === 'Delete') { killTerminal(n.t.tid); return true; }
      return false;
    },
  });
  othersTree.el.classList.add('wbc-term-list', 'wbc-term-others-list');
  const othersBox = h('div', { class: 'wbc-term-others', hidden: true }, othersHead, othersTree.el);
  tabsScroll.append(othersBox);

  // "Terminals on <PC>" (always-on): the offline PC's shelf terminals of this folder, read only.
  const shelfLabel = h('span', { class: 'wbc-label' });
  const shelfCount = h('span', { class: 'wbc-term-others-count' });
  const shelfHead = h('div', { class: 'wbc-term-others-head wbc-term-shelf-head' },
    h('span', { class: 'wbc-term-others-chevron', 'aria-hidden': 'true' }, cicon('debug-disconnect', { size: 16 })), shelfLabel, shelfCount);
  const shelfTree = createTree({
    label: 'Terminals of the offline PC',
    roots: () => shelf.map((t) => ({ id: t.tid, t })),
    twistieless: true,
    rowClass: (n) => ['wbc-term-tab', 'wbc-term-other', 'wbc-term-shelf', n.t.tid === activeTid && 'active-term', narrow() && 'narrow'],
    renderRow: (n, row) => {
      const t = n.t;
      const pcName = shelfPc ? shelfPc.name : 'The PC';
      row.title = [t.name, `${pcName} is offline: open it to read its last output (read only).`, t.cwd ? `Started in: ${t.cwd}` : ''].filter(Boolean).join('\n');
      row.append(
        h('span', { class: 'wbc-term-ico' }, cicon('terminal', { size: 16 })),
        h('span', { class: 'wbc-label', dir: 'auto' }, t.name),
        h('span', { class: 'wbc-term-desc' }, ` — ${shelfRowText(pcName, t.at)}`));
    },
    onOpen: (n) => select(n.t.tid, { focus: true }),
  });
  shelfTree.el.classList.add('wbc-term-list', 'wbc-term-others-list');
  const shelfBox = h('div', { class: 'wbc-term-others wbc-term-shelf-box', hidden: true }, shelfHead, shelfTree.el);
  tabsScroll.append(shelfBox);

  /** A folder is open (the PC's file services): this panel shows that folder's terminals only. */
  const folderMode = () => !vsc && !!wb.windowId;
  /** The machine's other terminals are listed: a folder is open and Show Other Terminals on This PC is on. */
  const othersOn = () => folderMode() && othersShown;
  const folderLabel = (t) => t.wsName || (t.ws ? 'another folder' : 'no folder');
  const isShelf = (tid) => typeof tid === 'string' && tid.startsWith('shelf:');
  /**
   * Every terminal this panel can show: the folder's own, then the others (empty unless shown), then the
   * offline PC's shelf.
   */
  const findTerm = (tid) => terms.find((t) => t.tid === tid) || others.find((t) => t.tid === tid) || shelf.find((t) => t.tid === tid) || null;
  /** termview.js metadata of another folder's terminal (until pty.changed brings its session). */
  function sessionOfOther(id) {
    const t = others.find((x) => x.ptyId === id || x.tid === id);
    if (!t) return null;
    return {
      id: t.ptyId || t.tid, title: t.userTitle || t.name, titleSet: t.titleSet === true, programTitle: t.programTitle || null, cwd: t.cwd, shell: t.shell, pid: t.pid, exited: t.exited,
      exitCode: t.exitCode, createdAt: t.createdAt, mirror: !!t.inVscode,
      uid: t.uid || undefined, dormant: t.dormant || null, restored: t.restored || null, size: t.size || undefined,
      profile: t.profile, startedAt: t.startedAt || undefined,
    };
  }
  function setOthersCollapsed(on) {
    othersCollapsed = !!on;
    store.set(OTHERS_KEY, othersCollapsed);
    renderOthers();
  }
  /**
   * Show Other Terminals on This PC. On: the group is asked for at once. Off: it goes at once; the view of
   * another folder's terminal shown here is closed (detached: the terminal keeps running) and the folder's
   * first terminal is shown instead. The keyboard focus stays in the panel: in the group, it goes to the
   * folder's list; in the closed view, to the terminal shown instead.
   */
  function setOthersShown(on) {
    othersShown = !!on;
    store.set(SHOW_OTHERS_KEY, othersShown);
    if (othersShown) { loadOthers(); return; }
    othersSeq++; // a terminals.others still on its way is dropped
    loadOthersSoon.cancel();
    const ae = document.activeElement;
    const inGroup = !!ae && othersBox.contains(ae);
    const v = activeTid && others.some((t) => t.tid === activeTid) ? views.get(activeTid) : null;
    const inView = !!ae && !!v && v.pane.contains(ae);
    setOthers([]);
    render();
    if (inGroup) tree.focus();
    else if (inView) requestAnimationFrame(() => { if (!disposed) api.focus(); });
  }
  /** The "Show Other Terminals on This PC" check item for a menu (a folder is open), or nothing. */
  function othersItems() {
    if (!folderMode()) return [];
    return ['sep', { label: SHOW_OTHERS_LABEL, checked: othersShown, onSelect: () => setOthersShown(!othersShown) }];
  }

  const narrow = () => tabs.getBoundingClientRect().width < NARROW_W && tabs.getBoundingClientRect().width > 0;

  function tabTooltip(t) {
    const lines = [labelOf(t)];
    const ms = t.pty ? t : mirrorSession(t);
    if (ms && ms.titleSet !== true && typeof ms.programTitle === 'string' && ms.programTitle) lines.push('Title set by the running program');
    if (t.pty) {
      if (t.dormant) lines.push(dormantTip(t.dormant));
      else lines.push(t.exited ? `Exited${t.exitCode != null ? ` with code ${t.exitCode}` : ''}` : 'Runs on the PC: closing this window or the app does not end it');
      if (t.profile === 'claude') lines.push('Claude terminal: after a restart it resumes the conversation');
      if (t.inVscode) lines.push('Also shown in a VS Code window');
      if (t.shell) lines.push(`Shell: ${t.shell}`);
      if (t.pid) lines.push(`Process ID (PID): ${t.pid}`);
      if (t.cwd) lines.push(`Started in: ${t.cwd}`);
      if (folderMode() && others.includes(t)) lines.push(`Folder: ${folderLabel(t)} (Move to this Folder from its menu)`);
      return lines.join('\n');
    }
    if (t.isMirror) lines.push('Phone-visible (mirrored by TermPocket): exactly as in VS Code, with its whole history');
    else lines.push(t.hasShellIntegration ? 'VS Code terminal (live view through shell integration)' : 'VS Code terminal without shell integration: its screen is read on open and after typing');
    if (t.pid) lines.push(`Process ID (PID): ${t.pid}`);
    if (t.cwd) lines.push(`Current working directory: ${t.cwd}`);
    return lines.join('\n');
  }

  /* ---------------------------------------------------------------- data */

  async function refresh({ quiet = false } = {}) {
    const my = ++seq;
    const wid = wb.windowId;
    windowId = wid;
    if (!wid && vsc) { terms = []; loaded = true; listError = null; render(); return; }
    loading = !quiet;
    if (!quiet) render();
    try {
      // With a folder, pty.list {ws}: only this folder's sessions (never other folders' terminals).
      const [list, ptys] = await Promise.all([
        callT(wb, 'terminals.list', {}),
        conn.request('pty.list', folderMode() ? { ws: wb.windowId } : undefined).catch(() => sessions),
      ]);
      if (my !== seq || disposed) return;
      sessions = Array.isArray(ptys) ? ptys : sessions;
      setTerms(Array.isArray(list) ? list : []);
      listError = null;
      loadOthers();
    } catch (err) {
      if (my !== seq || disposed) return;
      listError = errText(err);
    }
    loaded = true;
    loading = false;
    render();
  }

  function setTerms(list) {
    terms = orderTerms(list.filter((t) => t && t.tid));
    const ids = new Set(terms.map((t) => t.tid));
    closeStaleViews();
    if (pendingSelect && ids.has(pendingSelect)) {
      const tid = pendingSelect;
      pendingSelect = null;
      activeTid = tid;
    }
    if (restoreTid) {
      if (!activeTid && ids.has(restoreTid)) activeTid = restoreTid;
      restoreTid = null;
    }
    if (!activeTid || !findTerm(activeTid)) {
      // The folder's state document names the active terminal (it may have been read before the list).
      const saved = termState && termState.active && ids.has(termState.active) ? termState.active : null;
      const vsActive = terms.find((t) => t.active);
      activeTid = saved || (vsActive || terms[0] || {}).tid || null;
    }
  }

  /** Close the views of terminals that are in neither list any more. */
  function closeStaleViews() {
    for (const [tid, v] of [...views]) if (!findTerm(tid)) closeView(tid, v);
  }

  /** The other terminals (none unless shown); an active one that went: the folder's first, or none. */
  function setOthers(list) {
    const next = othersOn() && Array.isArray(list) ? list.filter((t) => t && t.tid && !terms.some((x) => x.tid === t.tid)) : [];
    others = next;
    closeStaleViews();
    if (activeTid && !findTerm(activeTid)) activeTid = (terms[0] || {}).tid || null;
  }

  /**
   * terminals.others (a folder is open and the group is shown; otherwise never asked). Never fails
   * loudly: the group just stays as it was.
   */
  let othersSeq = 0;
  async function loadOthers() {
    if (!othersOn()) { if (others.length) { setOthers([]); render(); } return; }
    const my = ++othersSeq;
    try {
      const list = await callT(wb, 'terminals.others', {});
      if (my !== othersSeq || disposed) return;
      setOthers(list);
      render();
    } catch (err) {
      console.warn('[wb] terminals.others failed', err && err.message);
    }
  }
  const loadOthersSoon = debounce(() => { loadOthers(); }, 250);

  /** Always-on: the offline PC's shelf terminals of this folder (none while no PC is offline). */
  async function loadShelf() {
    if (!ao || disposed) return;
    const my = ++shelfSeq;
    let pc = null;
    try { pc = ao.offlinePc(); } catch { pc = null; }
    if (!pc || typeof pc.engineId !== 'string' || !pc.engineId || typeof pc.ws !== 'string' || !pc.ws) { setShelf(null, []); return; }
    try {
      const r = await app.thisComputer.call('sync.shelf.list', { machineId: pc.engineId }, { timeout: CALL_TIMEOUT_MS });
      if (my !== shelfSeq || disposed) return;
      const list = (r && Array.isArray(r.terms) ? r.terms : [])
        .filter((t) => t && typeof t.id === 'string' && t.id && t.ws === pc.ws)
        .map((t) => ({
          tid: `shelf:${t.id}`, shelf: true, id: t.id, ws: t.ws, name: (typeof t.title === 'string' && t.title.trim()) || 'Terminal',
          cwd: typeof t.cwd === 'string' ? t.cwd : '', cols: t.cols, rows: t.rows, at: Number(t.at) || 0,
        }))
        .sort((a, b) => b.at - a.at);
      setShelf(pc, list);
    } catch (err) {
      if (my !== shelfSeq || disposed) return;
      // This computer's engine has no shelf (an older one), or none for that PC yet: nothing to list.
      console.warn('[wb] sync.shelf.list failed', err && err.message);
      setShelf(pc, []);
    }
  }
  const loadShelfSoon = debounce(() => { loadShelf(); }, 500);
  function setShelf(pc, list) {
    shelfPc = pc;
    shelf = list;
    const want = pc ? pc.engineId : null;
    if (shelfWatch && shelfWatch.id !== want) { try { shelfWatch.off(); } catch { /* ignore */ } shelfWatch = null; }
    if (want && !shelfWatch) {
      let off = null;
      try { off = app.thisComputer.on('sync.shelf.changed', (p) => { if (!p || !p.machineId || p.machineId === want) loadShelfSoon(); }); } catch { off = null; }
      if (typeof off === 'function') shelfWatch = { id: want, off };
    }
    // A newer snapshot of an open terminal: its view is made again with it.
    for (const [tid, v] of [...views]) {
      if (v.kind !== 'shelf') continue;
      const t = shelf.find((x) => x.tid === tid);
      if (!t || t.at !== v.at) closeView(tid, v);
    }
    closeStaleViews();
    if (activeTid && !findTerm(activeTid)) activeTid = (terms[0] || {}).tid || null;
    render();
  }

  /* ---------------------------------------------------------------- order (wb.state) */

  function stateStore() {
    const st = wb.state;
    return folderMode() && st && st.shared === true && typeof st.get === 'function' ? st : null;
  }
  /** The terminals in the order of the state document; unknown ones after, as listed. */
  function orderTerms(list) {
    const order = termState && Array.isArray(termState.order) ? termState.order.map(String) : null;
    if (!order || !order.length) return list;
    const idx = new Map(order.map((id, i) => [id, i]));
    return list.map((t, i) => ({ t, i }))
      .sort((a, b) => (idx.has(a.t.tid) ? idx.get(a.t.tid) : 1e9 + a.i) - (idx.has(b.t.tid) ? idx.get(b.t.tid) : 1e9 + b.i))
      .map((x) => x.t);
  }
  function normState(v) {
    const o = v && typeof v === 'object' ? v : {};
    return {
      order: Array.isArray(o.order) ? o.order.filter((x) => typeof x === 'string' && x).slice(0, 2000) : [],
      active: typeof o.active === 'string' && o.active ? o.active : null,
    };
  }
  /** Write {order, active} when it changed (only with a loaded list: never an empty one by accident). */
  function saveTermState() {
    const st = stateStore();
    if (!st || !stateReady || !loaded || listError) return;
    // A shelf terminal shown (always-on) leaves the folder's active terminal as it was.
    const keep = isShelf(activeTid) && termState ? termState.active : null;
    const doc = {
      order: terms.map((t) => String(t.tid)),
      active: activeTid && terms.some((t) => t.tid === activeTid) ? String(activeTid) : keep,
    };
    const j = JSON.stringify(doc);
    if (j === lastSavedState) return;
    lastSavedState = j;
    termState = doc;
    try { st.set('terminals', doc); } catch (err) { console.warn('[wb] terminals state', err && err.message); }
  }
  /** Take the state document's order and active terminal (at start, and live from other devices). */
  function adoptTermState() {
    const st = stateStore();
    if (!st) return;
    termState = normState(st.get('terminals'));
    lastSavedState = JSON.stringify(termState);
    terms = orderTerms(terms);
    if (termState.active && terms.some((t) => t.tid === termState.active)) activeTid = termState.active;
    render();
  }
  async function initTermState() {
    const st = stateStore();
    if (!st) return;
    try { await st.ready; } catch { /* stays local */ }
    if (disposed || !stateStore()) return;
    stateReady = true;
    adoptTermState();
    if (typeof st.onChange === 'function') {
      const off = st.onChange((keys, by) => {
        if (disposed || (by && by.self) || !Array.isArray(keys) || !keys.includes('terminals')) return;
        adoptTermState();
      });
      if (typeof off === 'function') offs.push(off);
    }
  }

  /* ---------------------------------------------------------------- views */

  function ensureView(t) {
    if (t.shelf) return ensureShelfView(t);
    let v = views.get(t.tid);
    // Mirrored (or a durable terminal of the machine) → agent PTY view; a mirrored terminal whose PTY
    // is still starting (no ptyId yet) waits; ordinary → Live view. A view of the wrong kind (or of
    // another PTY) is replaced.
    const kind = t.isMirror || t.pty ? (t.ptyId ? 'pty' : 'wait') : 'vst';
    if (v && (v.kind !== kind || (kind === 'pty' && v.ptyId !== t.ptyId))) { closeView(t.tid, v); v = null; }
    if (v) return v;
    const pane = h('div', { class: 'wbc-term-pane', hidden: true });
    main.append(pane);
    v = { pane, api: null, kind, ptyId: t.ptyId || null, state: null };
    views.set(t.tid, v);
    if (kind === 'wait') {
      pane.append(h('div', { class: 'wbc-message dim' }, 'Starting the mirrored terminal…'));
      return v;
    }
    const onState = (tone) => {
      const next = tone === 'err' || tone === 'warn' ? tone : null;
      if (next !== v.state) { v.state = next; renderTabs(); }
    };
    try {
      if (v.kind === 'pty') {
        v.api = openTermView(ctx, {
          id: t.ptyId, title: labelOf(t),
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === v) { views.delete(t.tid); pane.remove(); } } },
          onState,
        });
        // A terminal created from this panel takes the panel's size (resizes its VS Code twin too).
        if (fitOnOpen.delete(t.tid) && v.api && v.api.fit) {
          setTimeout(() => { if (views.get(t.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 700);
        }
      } else {
        v.api = openVsTermView(ctx, {
          windowId, tid: t.tid, name: t.name, hasShellIntegration: t.hasShellIntegration,
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === v) { views.delete(t.tid); pane.remove(); } } },
          onState,
        });
        setTimeout(() => { maybeMirrorTip().catch(() => {}); }, 1500);
      }
    } catch (err) {
      console.error('[wb] terminal view failed', err);
      pane.append(h('div', { class: 'wbc-message' }, `This terminal could not be shown: ${errText(err)}`));
    }
    return v;
  }

  /** A shelf terminal (always-on): its last output from this computer's engine, opened read-only. */
  function ensureShelfView(t) {
    let v = views.get(t.tid);
    if (v && v.at === t.at) return v;
    if (v) closeView(t.tid, v);
    const pane = h('div', { class: 'wbc-term-pane', hidden: true });
    main.append(pane);
    v = { pane, api: null, kind: 'shelf', ptyId: null, state: null, at: t.at };
    views.set(t.tid, v);
    const msg = h('div', { class: 'wbc-message dim' }, 'Reading its last output…');
    pane.append(msg);
    const pc = shelfPc || { engineId: '', name: 'The PC' };
    const view = v;
    app.thisComputer.call('sync.shelf.get', { machineId: pc.engineId, id: t.id }, { timeout: CALL_TIMEOUT_MS }).then((snap) => {
      if (views.get(t.tid) !== view || disposed) return;
      const s = snap && typeof snap === 'object' ? snap : {};
      const at = Number(s.at) || t.at;
      msg.remove();
      try {
        view.api = openTermView(ctx, {
          id: t.tid, title: t.name,
          embed: { host: pane, onClosed: () => { if (views.get(t.tid) === view) { views.delete(t.tid); pane.remove(); } } },
          readOnly: { cols: Number(s.cols) || t.cols, rows: Number(s.rows) || t.rows, vt: typeof s.vt === 'string' ? s.vt : '', at, note: shelfBannerText(pc.name, at) },
        });
      } catch (err) {
        console.error('[wb] read-only terminal view failed', err);
        pane.append(h('div', { class: 'wbc-message' }, `This terminal could not be shown: ${errText(err)}`));
      }
    }, (err) => {
      if (views.get(t.tid) !== view) return;
      msg.textContent = `The last output of this terminal could not be read: ${errText(err)}`;
    });
    return v;
  }

  function closeView(tid, v = views.get(tid)) {
    if (!v) return;
    views.delete(tid);
    try { if (v.api) v.api.close(); } catch (err) { console.error(err); }
    v.pane.remove();
  }

  function closeAll() {
    for (const [tid, v] of [...views]) closeView(tid, v);
  }

  function select(tid, { focus = false } = {}) {
    if (!findTerm(tid)) return;
    activeTid = tid;
    render();
    if (focus) {
      const v = views.get(tid);
      requestAnimationFrame(() => { try { if (v && v.api) v.api.focus(); } catch { /* ignore */ } });
    }
  }

  /* ---------------------------------------------------------------- render */

  function render() {
    if (disposed) return;
    renderTabs();
    const t = findTerm(activeTid);
    const showEmpty = !t;
    empty.hidden = !showEmpty;
    if (showEmpty) renderEmpty();
    killBtn.disabled = !t || !!t.shelf;
    for (const [tid, v] of views) {
      const on = !!t && tid === t.tid && visible;
      if (v.pane.hidden === !on) continue;
      v.pane.hidden = !on;
      try {
        if (on && v.api && v.api.onActivate) v.api.onActivate();
        if (!on && v.api && v.api.onDeactivate) v.api.onDeactivate();
      } catch (err) { console.error(err); }
    }
    if (t && visible) {
      const v = ensureView(t);
      if (v.pane.hidden) {
        v.pane.hidden = false;
        try { if (v.api && v.api.onActivate) v.api.onActivate(); } catch (err) { console.error(err); }
      }
    }
    saveTermState();
  }

  function renderTabs() {
    tree.render();
    if (activeTid && terms.some((t) => t.tid === activeTid) && tree.selectedId !== activeTid) tree.setFocus(activeTid, { reveal: true });
    renderOthers();
    renderShelf();
  }

  function renderShelf() {
    const show = !!shelfPc && shelf.length > 0;
    shelfBox.hidden = !show;
    if (!show) return;
    shelfLabel.textContent = `Terminals on ${shelfPc.name || 'the PC'}`;
    shelfHead.title = `${shelfPc.name || 'The PC'} is offline: the last output of its terminals of this folder (read only)`;
    shelfCount.textContent = String(shelf.length);
    shelfTree.render();
    if (isShelf(activeTid) && shelfTree.selectedId !== activeTid) shelfTree.setFocus(activeTid, { reveal: true });
  }

  function renderOthers() {
    const show = othersOn() && others.length > 0;
    othersBox.hidden = !show;
    if (!show) {
      // No rows left behind once it goes, and no stale selection ("o:<tid>") when it comes back.
      if (othersTree.size) othersTree.render();
      if (othersTree.selectedId) othersTree.setFocus(null, { reveal: false });
      return;
    }
    othersHead.setAttribute('aria-expanded', String(!othersCollapsed));
    othersChevron.classList.toggle('open', !othersCollapsed);
    othersCount.textContent = String(others.length);
    othersTree.render();
    const oid = activeTid && others.some((t) => t.tid === activeTid) ? `o:${activeTid}` : null;
    if (oid && othersTree.selectedId !== oid) othersTree.setFocus(oid, { reveal: true });
  }

  function renderEmpty() {
    const kids = [];
    if (!vsc) {
      if (!conn.online) kids.push(h('div', 'Not connected to the PC.'));
      else if (listError && !terms.length) {
        kids.push(h('div', `Could not list the terminals of this PC: ${listError}`));
        kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => refresh() }, 'Retry'));
      } else if (!loaded || loading) kids.push(h('div', 'Loading terminals…'));
      else {
        kids.push(h('div', folderMode() ? 'No terminals in this folder yet.'
          : 'There are no terminals on this PC yet. They keep running when you close this window.'));
        kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => createTerminal() }, cicon('add', { size: 16 }), 'New Terminal'));
      }
      if (shelfPc && shelf.length) {
        kids.push(h('div', { class: 'wbc-term-shelf-note' }, `${shelfPc.name || 'The PC'} is offline. Its terminals of this folder are listed on the right: open one to read its last output.`));
      }
      empty.replaceChildren(...kids);
      return;
    }
    if (!wb.windowId) kids.push(h('div', 'No VS Code window is selected.'));
    else if (!conn.online) kids.push(h('div', 'Not connected to the PC.'));
    else if (listError && !terms.length) {
      kids.push(h('div', `Could not list the terminals of this VS Code window: ${listError}`));
      kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => refresh() }, 'Retry'));
    } else if (!loaded || loading) kids.push(h('div', 'Loading terminals…'));
    else {
      kids.push(h('div', 'There are no terminals in this VS Code window.'));
      kids.push(h('button', { type: 'button', class: 'wbc-button', onClick: () => createTerminal({ mirror: true }) }, cicon('add', { size: 16 }), 'New Terminal'));
    }
    empty.replaceChildren(...kids);
  }

  /* ---------------------------------------------------------------- actions */

  /**
   * The terminal grid that fits the panel at the desktop terminal font of this OS (Consolas 14 px,
   * Menlo 12 px on a Mac, line height 1; termview.js): sent with terminals.create so the shell starts
   * at its final size (and this device, its creator, keeps it). null while the panel has no size.
   */
  function paneSize() {
    const r = main.getBoundingClientRect();
    if (r.width < 120 || r.height < 60) return null;
    const def = termFontSize();
    const fs = clamp(Number(store.get(termFontKey(), def)) || def, 8, 28);
    const probe = h('span', {
      'aria-hidden': 'true',
      style: { position: 'absolute', left: '-9999px', top: '0', visibility: 'hidden', whiteSpace: 'pre', font: `${fs}px ${termFont()}`, lineHeight: 'normal' },
    }, 'W'.repeat(32));
    document.body.append(probe);
    const cell = probe.getBoundingClientRect();
    probe.remove();
    const cw = cell.width / 32;
    const ch = Math.floor(cell.height * (Number(VSCODE_TERM_LOOK.lineHeight) || 1));
    if (!(cw > 0) || !(ch > 0)) return null;
    // .wbc-term-pane .term-wrap has 20 px on the left; xterm keeps room for its scrollbar (~14 px).
    return { cols: clamp(Math.floor((r.width - 20 - 14) / cw), 20, 500), rows: clamp(Math.floor(r.height / ch), 4, 300) };
  }

  async function createTerminal({ mirror = true, cwd = null, profile = null, shell = null } = {}) {
    if (!vsc) { createPtyTerminal(cwd, profile, shell); return; }
    if (!wb.windowId) { notify('Choose a VS Code window first (title bar).', 'warning'); return; }
    const folders = windowFolders(wb);
    const p = { mirror };
    if (cwd) p.cwd = cwd;
    else if (folders[0]) p.cwd = folders[0];
    try {
      const r = await callT(wb, 'terminals.create', p, CREATE_TIMEOUT_MS);
      if (r && r.tid) {
        pendingSelect = r.tid;
        if (r.ptyId) fitOnOpen.add(r.tid);
        if (!visible) wb.panel.show('terminal');
        await refresh({ quiet: true });
        select(r.tid, { focus: true });
        // terminals.changed may have created the view before this answer arrived: fit it now.
        const v = views.get(r.tid);
        if (v && v.api && v.api.fit && fitOnOpen.delete(r.tid)) {
          setTimeout(() => { if (views.get(r.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 700);
        }
      }
    } catch (err) {
      reportError(err, 'Could not create a terminal');
    }
  }

  /**
   * A new durable terminal of the machine (workspace source): pty.create at the panel's size. Before
   * pty2 it is fitted to the panel afterwards; with pty2 the view owns the size from its attach.
   * profile 'claude' (pty2): the shell starts `claude` in it ("New Claude Terminal"). shell: a path from
   * pty.shells ("New Terminal: Git Bash"); none = the PC's default shell.
   */
  async function createPtyTerminal(cwd = null, profile = null, shell = null) {
    if (!conn.online) { notify('Not connected to the PC.', 'warning'); return; }
    const v2 = pty2();
    if (profile === 'claude' && !v2) { notify('Claude terminals need the TermPocket app on the PC (its terminal host).', 'warning'); return; }
    const p = {};
    const folders = windowFolders(wb);
    if (cwd) p.cwd = cwd;
    else if (folders[0]) p.cwd = folders[0];
    if (profile === 'claude') p.profile = 'claude';
    else if (typeof shell === 'string' && shell) p.shell = shell;
    if (!visible) wb.panel.show('terminal'); // shown first, so that the size below is the panel's
    const size = paneSize();
    if (size) { p.cols = size.cols; p.rows = size.rows; }
    try {
      const r = await callT(wb, 'terminals.create', p, CREATE_TIMEOUT_MS);
      if (r && r.session && typeof r.session === 'object') noteCreated(r.session.uid);
      if (r && r.tid) {
        pendingSelect = r.tid;
        if (!v2) fitOnOpen.add(r.tid);
        if (!visible) wb.panel.show('terminal');
        await refresh({ quiet: true });
        select(r.tid, { focus: true });
        const v = views.get(r.tid);
        if (v && v.api && v.api.fit && fitOnOpen.delete(r.tid)) {
          setTimeout(() => { if (views.get(r.tid) === v && !v.pane.hidden) v.api.fit({ quiet: true }); }, 300);
        }
      }
    } catch (err) {
      reportError(err, 'Could not create a terminal');
    }
  }

  /**
   * A live durable terminal may be running something long (Claude, a build) that the phone also
   * shows: ask first. With pty2 only when something runs in it (terminals.procs) or it is a Claude
   * terminal; before, always. A dormant or exited one is removed without asking.
   */
  async function confirmKill(t) {
    if (!t.pty || t.exited) return true;
    let programs = [];
    if (pty2()) {
      let busy = t.profile === 'claude';
      try {
        const r = await callT(wb, 'terminals.procs', { tid: t.tid }, 6000);
        busy = busy || !!(r && (r.busy || (r.claude && r.claude.running)));
        programs = r && Array.isArray(r.programs) ? r.programs.filter((x) => typeof x === 'string' && x).slice(0, 5) : [];
      } catch {
        busy = true; // cannot tell: ask
      }
      if (!busy) return true;
    }
    return confirm({
      message: `Kill the terminal “${labelOf(t)}”?`,
      detail: `The shell${programs.length ? ` and ${programs.join(', ')}` : ' and any program running in it'} end${t.inVscode ? ', also in VS Code' : ''} and on your phone.`,
      primary: 'Kill Terminal',
    });
  }

  async function killTerminal(tid) {
    const t = findTerm(tid);
    if (!t || t.shelf) return;
    if (!(await confirmKill(t))) return;
    try {
      await callT(wb, 'terminals.dispose', { tid });
      // terminals.changed follows; drop it locally right away so the panel reacts instantly.
      const idx = terms.findIndex((x) => x.tid === tid);
      terms = terms.filter((x) => x.tid !== tid);
      others = others.filter((x) => x.tid !== tid);
      closeView(tid);
      if (activeTid === tid) activeTid = (terms[Math.min(Math.max(idx, 0), terms.length - 1)] || {}).tid || null;
      render();
    } catch (err) {
      reportError(err, `Could not ${t.dormant ? 'remove' : 'kill'} ${labelOf(t)}`);
    }
  }

  /** Every dormant terminal Restart can bring back: this folder's, then the other ones (only while shown). */
  const restorableTerms = () => [...terms, ...others].filter((t) => t.pty && isRestorable(t));

  /** terminals.restore: a terminal ended by a reboot starts again (its shell, folder and Claude). */
  async function restartTerminal(tid, { quiet = false } = {}) {
    const t = findTerm(tid);
    if (!t || !t.dormant) return false;
    try {
      await callT(wb, 'terminals.restore', { tid }, CREATE_TIMEOUT_MS + 5000);
      if (!quiet) { setTimeout(() => refresh({ quiet: true }), 200); select(tid, { focus: true }); }
      return true;
    } catch (err) {
      if (!quiet) reportError(err, `Could not restart ${labelOf(t)}`);
      throw err;
    }
  }

  /** "Restart All Terminals": the dormant ones, one after the other. */
  async function restartAll() {
    if (restoringAll) return;
    const list = restorableTerms();
    if (!list.length) return;
    restoringAll = true;
    let ok = 0;
    let failed = null;
    try {
      for (const t of list) {
        if (!conn.online) break;
        try { if (await restartTerminal(t.tid, { quiet: true })) ok++; } catch (err) { failed = failed || err; }
      }
    } finally {
      restoringAll = false;
      refresh({ quiet: true });
    }
    if (failed) reportError(failed, ok ? `Restarted ${ok} of ${list.length} terminals` : 'Could not restart the terminals');
  }

  /** The "After a Restart" setting (pty2), or null when it cannot be read. */
  async function readPolicy() {
    if (!pty2()) return null;
    try {
      const r = await callT(wb, 'terminals.policy', {}, 2500);
      return r && r.restoreAfterRestart === 'ask' ? 'ask' : 'all';
    } catch (err) {
      console.warn('[wb] terminals.policy failed', err && err.message);
      return null;
    }
  }

  /** Menu items: what happens to the terminals after the PC restarts. */
  function policyItems(cur) {
    if (!cur) return [];
    const set = (v) => async () => {
      if (v === cur) return;
      try {
        await callT(wb, 'terminals.policy', { restoreAfterRestart: v });
        notify(v === 'all' ? 'After a restart, terminals start again by themselves.' : 'After a restart, terminals wait for you to restart them.', 'info');
      } catch (err) { reportError(err, 'Could not change the setting'); }
    };
    return ['sep',
      { label: 'After a Restart: Restart Terminals', checked: cur === 'all', onSelect: set('all') },
      { label: 'After a Restart: Ask First', checked: cur === 'ask', onSelect: set('ask') }];
  }

  /** Restart Terminal / Restart All Terminals for a terminal's menu. */
  function restartItems(t) {
    const items = [];
    if (t.pty && isRestorable(t)) items.push({ label: 'Restart Terminal', onSelect: () => { restartTerminal(t.tid).catch(() => {}); } });
    const n = restorableTerms().length;
    if (n > 1 || (n === 1 && !(t.pty && isRestorable(t)))) items.push({ label: `Restart All Terminals (${n})`, disabled: restoringAll, onSelect: () => restartAll() });
    return items.length ? ['sep', ...items] : [];
  }

  async function renameTerminal(t) {
    if (!t || t.shelf) return;
    const ms = mirrorSession(t);
    // Starts from the user's name, else from what the tab shows (the program's title, the shell).
    const prefill = t.pty ? (t.titleSet === true && t.userTitle ? t.userTitle : (t.name || '')) : (ms && (ms.titleSet === true || ms.programTitle) ? renamePrefill(ms) : (t.name || ''));
    // The tab shows the program's title: keeping that text still makes it the user's own name (pinned).
    const shownByProgram = ptyTitle() && !userNamed(t)
      && !!(t.pty ? t.programTitle : (ms && typeof ms.programTitle === 'string' && ms.programTitle.trim()));
    const name = await wb.quickInput({ input: true, value: prefill, prompt: 'Enter a new name for the terminal', placeholder: 'Terminal name', validate: (v) => (v.trim() ? null : 'A name is required') });
    if (typeof name !== 'string' || !name.trim() || (name.trim() === prefill && !shownByProgram)) return;
    try {
      if (t.pty) {
        await callT(wb, 'terminals.rename', { tid: t.tid, name: name.trim() });
        t.name = name.trim();
        t.userTitle = name.trim();
        t.titleSet = true;
        renderTabs();
        setTimeout(() => refresh({ quiet: true }), 200);
        return;
      }
      if (t.isMirror && t.ptyId) {
        await conn.request('pty.rename', { id: t.ptyId, title: name.trim() });
      }
      // VS Code renames its ACTIVE terminal: make this one active first.
      await callT(wb, 'terminals.show', { tid: t.tid });
      await callT(wb, 'commands.run', { command: 'workbench.action.terminal.renameWithArg', args: [{ name: name.trim() }] });
      t.name = name.trim();
      renderTabs();
      setTimeout(() => refresh({ quiet: true }), 400);
    } catch (err) {
      reportError(err, 'Could not rename the terminal');
    }
  }

  /** "Reset name" (feature ptyTitle): the host drops the user's name; pty.changed re-labels the tab. */
  async function resetName(t) {
    try {
      if (t.pty) await callT(wb, 'terminals.rename', { tid: t.tid, reset: true });
      else if (t.isMirror && t.ptyId) await conn.request('pty.rename', { id: t.ptyId, reset: true });
      setTimeout(() => refresh({ quiet: true }), 200);
    } catch (err) {
      reportError(err, 'Could not reset the name of the terminal');
    }
  }

  async function showOnPc(t) {
    try { await callT(wb, 'terminals.show', { tid: t.tid }); } catch (err) { reportError(err, 'Could not show it in VS Code'); }
  }

  function tabMenu(t, x, y, { keys = false, policy = null } = {}) {
    const v = views.get(t.tid);
    const items = [
      vsc ? { label: 'Show in VS Code', onSelect: () => showOnPc(t) } : null,
      ...restartItems(t),
      'sep',
      { label: 'Rename...', kbd: 'F2', onSelect: () => renameTerminal(t) },
      (t.pty || t.isMirror) && canResetName({ titleSet: userNamed(t) }, ptyTitle()) ? { label: 'Reset Name', onSelect: () => resetName(t) } : null,
    ];
    if (!t.isMirror && v && v.api && v.api.needsReload) {
      items.push({ label: 'Reload VS Code Window (update TermPocket)', onSelect: () => { select(t.tid); v.api.reloadWindow(); } });
    } else if (!t.isMirror && v && v.api && v.api.refresh) {
      items.push({ label: 'Reload Live View', onSelect: () => { select(t.tid); v.api.refresh(); } });
    }
    if (!t.isMirror && v && v.api && v.api.selectTab) {
      items.push({ label: v.api.tab === 'history' ? 'Show Live Output' : 'Show Command History', onSelect: () => { select(t.tid); v.api.selectTab(v.api.tab === 'history' ? 'live' : 'history'); } });
      if (v.api.zoom) {
        items.push('sep',
          { label: 'Zoom In', kbd: 'Ctrl+Wheel', onSelect: () => v.api.zoom(1) },
          { label: 'Zoom Out', onSelect: () => v.api.zoom(-1) },
          { label: 'Fit to Panel', onSelect: () => v.api.zoom(0) });
      }
    }
    if ((t.isMirror || t.pty) && v && v.api && v.api.fit) {
      items.push('sep', { label: 'Fit Terminal to This Window', onSelect: () => { select(t.tid); v.api.fit(); } });
      if (v.api.viewing) items.push({ label: 'Zoom to Fit', kbd: zoomFitKey(), onSelect: () => { select(t.tid); v.api.zoomToFit(); } });
      if (v.api.setFont) {
        items.push({ label: 'Increase Font Size', onSelect: () => v.api.setFont(v.api.fontSize + 1) },
          { label: 'Decrease Font Size', onSelect: () => v.api.setFont(v.api.fontSize - 1) });
      }
    }
    if (v && v.api) {
      // Shared with the phone and every other terminal view (rtlview.js).
      items.push('sep', { label: RTL_MENU_LABEL.replace('display', 'Display'), checked: getRtlSetting() !== 'off', onSelect: () => { toggleRtlSetting(); } });
    }
    if (keys && v && v.api && v.api.toggleKeys) {
      // Desktop: no extra-keys row by default (a physical keyboard is there); this brings it back.
      items.push('sep', { label: 'Show Extra Keys', checked: !!v.api.keysShown, onSelect: () => { v.api.toggleKeys(); } });
    }
    items.push(...policyItems(policy));
    items.push(...othersItems());
    items.push('sep', { label: t.pty && t.dormant ? 'Remove Terminal' : 'Kill Terminal', kbd: 'Delete', onSelect: () => killTerminal(t.tid) });
    contextMenu(x, y, items);
  }

  /** Move another folder's (or no folder's) terminal into this folder: terminals.assign. */
  async function moveHere(t) {
    try {
      await callT(wb, 'terminals.assign', { tid: t.tid });
      pendingSelect = t.tid;
      await refresh({ quiet: true });
      select(t.tid, { focus: true });
    } catch (err) {
      reportError(err, `Could not move ${labelOf(t)} to this folder`);
    }
  }

  function otherMenu(t, x, y, { policy = null } = {}) {
    const v = views.get(t.tid);
    const items = [
      { label: 'Open Here', onSelect: () => select(t.tid, { focus: true }) },
      { label: 'Move to this Folder', onSelect: () => moveHere(t) },
      ...restartItems(t),
    ];
    if (v && v.api && v.api.fit) items.push('sep', { label: 'Fit Terminal to This Window', onSelect: () => { select(t.tid); v.api.fit(); } });
    if (v && v.api && v.api.viewing) items.push({ label: 'Zoom to Fit', kbd: zoomFitKey(), onSelect: () => { select(t.tid); v.api.zoomToFit(); } });
    // ⋯ on another folder's open terminal: the same shared Arabic/RTL setting as tabMenu.
    if (v && v.api) items.push('sep', { label: RTL_MENU_LABEL.replace('display', 'Display'), checked: getRtlSetting() !== 'off', onSelect: () => { toggleRtlSetting(); } });
    items.push(...policyItems(policy));
    items.push(...othersItems());
    items.push('sep', { label: t.dormant ? 'Remove Terminal' : 'Kill Terminal', kbd: 'Delete', onSelect: () => killTerminal(t.tid) });
    contextMenu(x, y, items);
  }

  /** The PC's shells (pty.shells), asked at most every SHELLS_TTL_MS; null on an older PC or an error. */
  function loadShells({ force = false } = {}) {
    if (vsc || !conn.online) return Promise.resolve(shells);
    if (!force && shellsAt && Date.now() - shellsAt < SHELLS_TTL_MS) return Promise.resolve(shells);
    if (shellsLoading) return shellsLoading;
    // A failed call is asked again next time; an older PC (no pty.shells) answers E_NOMETHOD at once.
    shellsLoading = conn.request('pty.shells', {}, { timeout: SHELLS_TIMEOUT_MS })
      .then((r) => { shells = shellChoices(r); shellsAt = Date.now(); return shells; }, () => shells)
      .finally(() => { shellsLoading = null; });
    return shellsLoading;
  }

  /** "Set Default Shell…": the shell "+" and new terminals start, stored in the PC's config.json. */
  async function selectDefaultShell() {
    const choices = await loadShells({ force: true });
    if (disposed) return;
    if (!choices || !choices.shells.length) { notify('This PC cannot list its shells. Update TermPocket on the PC.', 'warning'); return; }
    const it = await wb.quickPick(defaultShellPicks(choices), { placeholder: 'Select the default shell for new terminals', title: 'Set Default Shell' });
    if (!it || disposed) return;
    try {
      await conn.request('pty.setDefaultShell', { shell: it.value });
      shellsAt = 0;
      loadShells();
      notify(`New terminals now start ${it.label}.`, 'info');
    } catch (err) {
      reportError(err, 'Could not set the default shell');
    }
  }

  async function profileMenu(anchor, { policy = null } = {}) {
    const r = anchor.getBoundingClientRect();
    if (!vsc) {
      const n = restorableTerms().length;
      const choices = await loadShells();
      if (disposed) return;
      const shellItems = newTerminalItems(choices).map((s) => ({ label: s.label, onSelect: () => createTerminal({ shell: s.path }) }));
      contextMenu(r.left, r.bottom + 2, [
        { label: 'New Terminal', kbd: 'Ctrl+Shift+`', onSelect: () => createTerminal() },
        ...shellItems,
        pty2() ? { label: 'New Claude Terminal', onSelect: () => createTerminal({ profile: 'claude' }) } : null,
        choices ? 'sep' : null,
        choices ? { label: 'Set Default Shell...', onSelect: () => selectDefaultShell() } : null,
        n ? 'sep' : null,
        n ? { label: `Restart All Terminals (${n})`, disabled: restoringAll, onSelect: () => restartAll() } : null,
        ...policyItems(policy),
        ...othersItems(),
        'sep',
        { label: 'Refresh', onSelect: () => refresh() },
      ]);
      return;
    }
    const mirrorDefault = await getMirrorDefault(conn, app.vs, wb.windowId);
    contextMenu(r.left, r.bottom + 2, [
      // Phone-visible (mirrored) = one shell shown in VS Code and here, exactly as it is, with its
      // whole history; an ordinary VS Code terminal is only readable through shell integration.
      { label: 'New Phone-Visible Terminal', kbd: 'Ctrl+Shift+`', onSelect: () => createTerminal({ mirror: true }) },
      { label: 'New VS Code Terminal', onSelect: () => createTerminal({ mirror: false }) },
      'sep',
      {
        label: 'Make New Terminals Phone-Visible',
        checked: mirrorDefault === true,
        disabled: mirrorDefault === null,
        onSelect: () => setMirrorDefault(conn, app.vs, !mirrorDefault, wb.windowId),
      },
      'sep',
      { label: 'Refresh', onSelect: () => refresh() },
    ]);
  }

  /**
   * "…" in the panel title: the active terminal's actions, plus the extra-keys row toggle, (pty2) the
   * "After a Restart" setting and (a folder is open) Show Other Terminals on This PC.
   */
  async function moreMenu(anchor) {
    const policy = await readPolicy();
    if (disposed) return;
    const t = findTerm(activeTid);
    const r = anchor.getBoundingClientRect();
    if (t && others.includes(t)) otherMenu(t, r.left, r.bottom + 2, { policy });
    else if (t && !t.shelf) tabMenu(t, r.left, r.bottom + 2, { keys: true, policy });
    else profileMenu(anchor, { policy });
  }

  /** Once ever: an ordinary terminal opened here while new terminals are not phone-visible → tip. */
  let tipChecked = false;
  async function maybeMirrorTip() {
    if (!vsc || tipChecked || store.get(MIRROR_TIP_KEY, false)) return;
    tipChecked = true;
    const on = await getMirrorDefault(conn, app.vs, wb.windowId);
    if (on !== false || disposed) return; // already on, or that window can't tell (older extension)
    store.set(MIRROR_TIP_KEY, true);
    notify('Tip: make new VS Code terminals phone-visible. They then show here exactly as in VS Code — '
      + 'full-screen programs such as Claude Code included — with their whole history.', 'info', {
      source: 'TermPocket',
      actions: [
        { label: 'Not Now' },
        { label: 'Make New Terminals Phone-Visible', run: () => setMirrorDefault(conn, app.vs, true, wb.windowId) },
      ],
    });
  }

  /* ---------------------------------------------------------------- events */

  // Subscribed before terminals.changed (the workspace source derives that one from pty.changed, and
  // listeners run in subscription order): a view created for a new terminal finds its session.
  offs.push(conn.on('pty.changed', (p) => {
    if (p && Array.isArray(p.sessions)) sessions = p.sessions;
    // VS Code mode: mirrored terminals take their session's name (no terminals.changed follows).
    if (vsc && !disposed && terms.some((t) => t.isMirror)) renderTabs();
  }));
  offs.push(onVsc(wb, 'terminals.changed', (p) => {
    if (!p || !Array.isArray(p.terminals)) { refresh({ quiet: true }); return; }
    setTerms(p.terminals);
    loaded = true;
    listError = null;
    // Other folders' terminals only while they are shown (p.others is ignored otherwise).
    if (othersOn()) { if (Array.isArray(p.others)) setOthers(p.others); else loadOthersSoon(); }
    render();
  }));
  offs.push(conn.on('ready', () => refresh({ quiet: true })));
  // Always-on: the window's PC (or the PC of this copy) went offline or came back.
  if (ao) {
    try { const off = ao.onChange(() => loadShelf()); if (typeof off === 'function') offs.push(off); } catch { /* ignore */ }
    offs.push(() => { if (shelfWatch) { try { shelfWatch.off(); } catch { /* ignore */ } shelfWatch = null; } });
  }
  // The PC (or its app) may have changed: its shells are asked again, ahead of the "+" dropdown.
  if (!vsc) offs.push(conn.on('ready', () => { shellsAt = 0; loadShells(); }));
  try {
    const off = wb.onWindowChange(() => {
      if (windowId && activeTid) lastActive.set(windowId, activeTid);
      closeAll();
      terms = [];
      others = [];
      othersSeq++; // a terminals.others of the previous window still on its way is dropped
      loadOthersSoon.cancel();
      activeTid = null;
      pendingSelect = null;
      restoreTid = (wb.windowId && lastActive.get(wb.windowId)) || null;
      loaded = false;
      listError = null;
      refresh();
    });
    if (typeof off === 'function') offs.push(off);
  } catch { /* shell without onWindowChange */ }
  const onResize = debounce(() => { if (visible) renderTabs(); }, 100);
  window.addEventListener('resize', onResize);

  refresh();
  if (!vsc) loadShells();
  loadShelf();
  initTermState().catch((err) => console.warn('[wb] terminals state', err && err.message));

  const api = {
    show(o) {
      visible = true;
      hooks.onShown(true);
      render();
      if (!loaded && !loading) refresh();
      if (shelfPc) loadShelfSoon();
      if (o && o.focus) requestAnimationFrame(() => requestAnimationFrame(() => api.focus()));
    },
    hide() {
      visible = false;
      hooks.onShown(false);
      render();
    },
    focus() {
      const v = activeTid && views.get(activeTid);
      if (v && v.api) v.api.focus();
      else tree.focus();
    },
    createTerminal,
    selectDefaultShell,
    killActive() { if (activeTid) killTerminal(activeTid); },
    /** Fit Terminal to This Window: resize the active terminal to this panel (pty.claimSize force). */
    fitActive() {
      const v = activeTid && views.get(activeTid);
      if (v && v.api && v.api.fit) v.api.fit();
      else notify('No terminal to fit.', 'info');
    },
    renameActive() { const t = findTerm(activeTid); if (t) renameTerminal(t); },
    showActiveOnPc() { const t = terms.find((x) => x.tid === activeTid); if (t && vsc) showOnPc(t); },
    next(delta = 1) {
      if (!terms.length) return;
      const i = terms.findIndex((t) => t.tid === activeTid);
      select(terms[(i + delta + terms.length) % terms.length].tid, { focus: true });
    },
    get visible() { return visible; },
    dispose() {
      disposed = true;
      for (const off of offs) { try { off(); } catch { /* ignore */ } }
      window.removeEventListener('resize', onResize);
      loadOthersSoon.cancel && loadOthersSoon.cancel();
      loadShelfSoon.cancel && loadShelfSoon.cancel();
      closeAll();
      tabsBar.remove();
      root.remove();
    },
  };
  return api;
}

/* ------------------------------------------------------------------ register */

export function register(wb) {
  return once(wb, 'terminal', () => registerImpl(wb));
}

function registerImpl(wb) {
  ensureCss();
  useShell(wb);
  let view = null;
  let shown = false;
  const hooks = { onShown: (on) => { shown = on; } };
  wb.panel.register({
    id: 'terminal',
    title: 'Terminal',
    order: 30,
    kb: 'ctrl+`',
    mount(container, ctx) {
      view = mountTerminal(wb, container, hooks, ctx);
      return view;
    },
  });

  const focusTerminal = () => requestAnimationFrame(() => requestAnimationFrame(() => { if (view) view.focus(); }));
  const show = () => { wb.panel.show('terminal', { focus: true }); };
  // The shell owns "Toggle Terminal" (Ctrl+`); this only fills the gap without it.
  registerCommand(wb, 'workbench.action.terminal.toggleTerminal', 'Toggle Terminal', () => {
    if (wb.panel.isVisible() && shown) { wb.panel.toggle(); return; }
    show();
    focusTerminal();
  }, { keybinding: 'ctrl+`', category: 'View', terminal: true });
  registerCommand(wb, 'workbench.action.terminal.new', 'Create New Terminal', () => {
    show();
    if (view) view.createTerminal({ mirror: true });
  }, { keybinding: 'ctrl+shift+`', category: 'Terminal', terminal: true });
  const vsc = vscodeMode(wb);
  if (vsc) {
    registerCommand(wb, 'workbench.action.terminal.newOrdinary', 'Create New Ordinary VS Code Terminal', () => {
      show();
      if (view) view.createTerminal({ mirror: false });
    }, { category: 'Terminal' });
  }
  if (!vsc) {
    // VS Code's "Terminal: Select Default Profile": the shell new terminals start (pty.setDefaultShell).
    registerCommand(wb, 'workbench.action.terminal.selectDefaultProfile', 'Select Default Profile', () => {
      show();
      if (view) view.selectDefaultShell();
    }, { category: 'Terminal' });
  }
  registerCommand(wb, 'workbench.action.terminal.focus', 'Focus Terminal', () => { show(); focusTerminal(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.kill', 'Kill the Active Terminal Instance', () => { if (view) view.killActive(); }, { category: 'Terminal' });
  // Size ranks (termview.js): the other devices then scale the terminal to their windows.
  registerCommand(wb, 'workbench.action.terminal.fitToWindow', 'Fit Terminal to This Window', () => { show(); if (view) view.fitActive(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.rename', 'Rename...', () => { if (view) view.renameActive(); }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.focusNext', 'Focus Next Terminal Group', () => { if (view) { show(); view.next(1); } }, { category: 'Terminal' });
  registerCommand(wb, 'workbench.action.terminal.focusPrevious', 'Focus Previous Terminal Group', () => { if (view) { show(); view.next(-1); } }, { category: 'Terminal' });
  if (!vsc) {
    // Terminals v2: a shell that starts Claude Code (and resumes its conversation after a restart).
    registerCommand(wb, 'workbench.action.terminal.newClaude', 'Create New Claude Terminal', () => {
      show();
      if (view) view.createTerminal({ profile: 'claude' });
    }, { category: 'Terminal' });
  }
  if (vsc) registerCommand(wb, 'workbench.action.terminal.showInVsCode', 'Show Active Terminal in VS Code on the PC', () => { if (view) view.showActiveOnPc(); }, { category: 'Terminal' });
  // Explorer "Open in Integrated Terminal": a terminal started in that folder (arg {path} or a path).
  if (typeof wb.can === 'function' && wb.can('pty')) {
    registerCommand(wb, 'workbench.action.terminal.newInFolder', 'Open in Integrated Terminal', (arg) => {
      const cwd = typeof arg === 'string' ? arg : arg && typeof arg.path === 'string' ? arg.path : null;
      show();
      if (view) view.createTerminal({ mirror: true, cwd: cwd || null });
    }, { category: 'Terminal' });
  }
  return { get view() { return view; } };
}
