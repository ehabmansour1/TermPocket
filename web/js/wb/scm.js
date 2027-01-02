// SOURCE CONTROL side-bar view (builder C), on the extension's git.* methods (VS Code's own Git
// extension API): commit message box + Commit button (Ctrl+Enter), "Merge Changes", "Staged Changes"
// and "Changes" groups with VS Code's status letters and colours, per-file hover actions (Open File,
// Discard Changes, Stage / Unstage), group actions (Stage All, Unstage All, Discard All), click →
// diff editor against HEAD (wb.editors.open(path, {diffWith:'HEAD'})). Refreshes on git.changed.
// On the PC's own file services (no VS Code window): "Initialize Repository" (git.init), a repo's
// `error` (e.g. dubious ownership) shown instead of its changes, and longer timeouts. A branch without
// an upstream gets "This branch is not on GitHub yet. Publish to GitHub…" (wb.app.publishRepo,
// newrepo.js) and the command termpocket.scm.publish.
// Upload / Get (M4 §12.2, desktop app on a PC with the `sync` feature): per-file Upload, Upload All
// (with commits), uploaded / skipped decorations, the uploads of the other PCs as "From LAPTOP-A …"
// streams with chips and Compare / Get / Get All / Dismiss / Undo Get, the conflict dialog, the
// branch banner, Get directly from an online PC, and the empty / error lines. sync.js is loaded
// through loadSyncLib(), so the PWA (which has no Upload/Get) never imports it. Its set-up hints
// live in the view's "..." menu (Turn On Upload/Get…, Upload/Get Status…), never above Changes. The
// desktop app also loads autosync.js (Continue on This Mac…, Stop Syncing with <PC> in that menu).
// Layout as VS Code's: two resizable sections, "Changes" (message box, the Commit split button —
// Commit, Commit (Amend), Commit & Push, Commit & Sync, Stage All & Commit — and the change groups)
// and "Graph" (VS Code's Source Control Graph: git.log drawn by gitgraph.js, a port of VS Code's
// scmHistory.ts, with its Incoming / Outgoing Changes rows and ref labels; the title has the History
// Item Reference Picker — Auto, All or chosen refs from git.refs, saved per repository — Go to
// Current History Item, Fetch, Pull, Push / Publish Branch, Refresh). Each row expands to the files
// it changed (git.commitChanges, loaded on the first expansion; Incoming / Outgoing Changes: between
// the merge base and the upstream / HEAD), and a file opens the diff "<file> (<hash>^ ↔ <hash>)"
// (diffWith rangeRef(), both sides read-only through git.show). The Graph, Amend and the
// network actions need the PC's file services with git.log: a VS Code window or an older PC
// ("unknown method") has no Graph section.
// A read-only Git (the server copy, source.js CAPS.GIT_READONLY): the changes are listed and open
// their diff, nothing more — no commit box, Stage, Discard, Publish, Initialize or Graph; the files
// this browser changed say "edited here", and a line says where to commit.

import { h, copyText, clamp } from '../ui.js';
import {
  ensureCss, useShell, cicon, fileIcon, countBadge, createTree, contextMenu, onVsc, registerCommand, actionBtn,
  activityIcon, relativeTo, splitDirBase, errText, local, notify, reportError, confirm, once, appOn, loadSyncLib,
} from './c-common.js';
import { repoSupported } from './newrepo.js';
import { quickPickMany } from './base.js';
import { gitReadOnly } from './source.js';
import { SRV_SCM_TEXT, SRV_EDITED_TEXT, WORKTREES_TITLE, otherWorktrees, worktreeRowText } from './alwayson.js';
import {
  toViewModels, graphShapes, placeholderShapes, historyItemOf, graphColorMap, badgesOf, commitTooltip, laneColor,
  filterLabel as filterText, normalizeFilter, shortRefName, SWIMLANE_HEIGHT, LABEL_FOREGROUND,
  DEFAULT_LABEL_FOREGROUND, DEFAULT_LABEL_BACKGROUND, changesQuery, changedFiles, rangeRef, CHANGE_TITLES,
} from './gitgraph.js';

const CALL_TIMEOUT_MS = 20000;
// The PC's file services stage in chunks and discard through the trash: they may take longer.
const SVC_OP_TIMEOUT_MS = 60000;
const COMMIT_TIMEOUT_MS = 40000;
// git.log answers within 30 s on the PC; fetch / pull / push / sync within 60 s (backend.js waits 75 s).
const GRAPH_TIMEOUT_MS = 45000;
const NET_TIMEOUT_MS = 80000;
const GRAPH_PAGE = 200;
const GRAPH_MIN_H = 66;
// The file lists of history items kept (a commit never changes; Incoming / Outgoing are keyed by both ends).
const CHANGES_KEEP = 100;
const SVG_NS = 'http://www.w3.org/2000/svg';
const NET = {
  fetch: { m: 'git.fetch', label: 'Fetch' },
  pull: { m: 'git.pull', label: 'Pull' },
  push: { m: 'git.push', label: 'Push' },
  sync: { m: 'git.sync', label: 'Sync' },
};

let scmCss = false;
/** scm.css (next to this module) once, after wbc.css. */
function ensureScmCss() {
  ensureCss();
  if (scmCss) return;
  scmCss = true;
  const href = new URL('./scm.css', import.meta.url).href;
  if ([...document.querySelectorAll('link[rel="stylesheet"]')].some((l) => l.href === href)) return;
  document.head.append(h('link', { rel: 'stylesheet', href }));
}

/** "unknown method" from an older PC or a VS Code window. */
const unknownMethod = (err) => !!err && (err.code === 'E_NOMETHOD' || /unknown method/i.test(errText(err)));
const REFRESH_DEBOUNCE_MS = 250;
const STATUS_TITLE = {
  M: 'Modified', A: 'Index Added', D: 'Deleted', R: 'Renamed', C: 'Copied', U: 'Untracked', '!': 'Conflict',
};

/** A VS Code window (source-vscode.js), not the PC's own file services (backend.js). */
const isVsc = (wb) => typeof wb.can !== 'function' || wb.can('vscode');

const PUBLISH_HIDDEN_KEY = 'scmPublishHidden'; // repo roots whose "not on GitHub yet" line was hidden
/** Publish to GitHub… is offered: the PC's own services with git, a host that publishes, a PC that knows how. */
function canPublish(wb) {
  try {
    return !isVsc(wb) && wb.can('git') && !gitReadOnly(wb) && !!wb.windowId && !!wb.app && typeof wb.app.publishRepo === 'function' && repoSupported(wb.app.conn);
  } catch { return false; }
}
/** Publish the repository at `root` of the open folder (newrepo.js through the host). */
function publishRepo(wb, root) {
  if (!canPublish(wb)) { notify('Publishing to GitHub needs a folder of the PC open here.', 'info'); return undefined; }
  return Promise.resolve()
    .then(() => wb.app.publishRepo({ ws: wb.windowId, root: root || null }))
    .catch((err) => reportError(err, 'Publish to GitHub'));
}

/** Timeout of a mutating git call: 60 s on the PC's file services, else the 20 s default. */
const opTimeout = (wb) => (isVsc(wb) ? CALL_TIMEOUT_MS : SVC_OP_TIMEOUT_MS);

function callT(wb, m, p, ms = CALL_TIMEOUT_MS) {
  return new Promise((resolve, reject) => {
    const who = isVsc(wb) ? 'VS Code' : 'The PC';
    const t = setTimeout(() => reject(new Error(`${who} did not answer ${m} within ${Math.round(ms / 1000)} s`)), ms);
    Promise.resolve().then(() => wb.call(m, p)).then((r) => { clearTimeout(t); resolve(r); }, (e) => { clearTimeout(t); reject(e); });
  });
}

/**
 * Shared git model of the workbench (the status bar's branch / sync items use it too).
 * → { status, repos, error, loading, refresh(), refreshSoon(), on(fn) → off, repoFor(path) }
 */
export function gitModel(wb) {
  if (wb.__wbcGit) return wb.__wbcGit;
  const subs = new Set();
  let status = null; // { available, reason?, repos }
  let error = null;
  let loading = false;
  let seq = 0;
  let timer = 0;
  const emit = () => { for (const fn of [...subs]) { try { fn(model); } catch (err) { console.error(err); } } };

  async function refresh() {
    const my = ++seq;
    if (!wb.windowId) { status = null; error = null; loading = false; emit(); return; }
    loading = true;
    emit();
    try {
      const r = await callT(wb, 'git.status', {});
      if (my !== seq) return;
      status = r && typeof r === 'object' ? r : { available: false, reason: 'unexpected answer', repos: [] };
      error = null;
    } catch (err) {
      if (my !== seq) return;
      error = /unknown method/i.test(errText(err)) && isVsc(wb)
        ? 'update the TermPocket extension in this VS Code window to use Source Control here.'
        : errText(err);
    }
    loading = false;
    emit();
  }
  const soon = () => { clearTimeout(timer); timer = setTimeout(refresh, REFRESH_DEBOUNCE_MS); };

  onVsc(wb, 'git.changed', () => soon());
  // git.init (here or in another window of the folder) changes the folder's info.
  onVsc(wb, 'workspace.changed', () => soon());
  try { wb.onWindowChange(() => { status = null; error = null; emit(); refresh(); }); } catch { /* ignore */ }
  try { if (wb.app && wb.app.conn) appOn(wb, wb.app.conn, 'ready', () => soon()); } catch { /* ignore */ }

  const model = {
    get status() { return status; },
    get repos() { return status && Array.isArray(status.repos) ? status.repos : []; },
    get error() { return error; },
    get loading() { return loading; },
    refresh,
    refreshSoon: soon,
    on(fn) { subs.add(fn); return () => subs.delete(fn); },
    /** git.init in the folder (PC file services) → refreshed status. */
    async init() {
      const r = await callT(wb, 'git.init', {}, SVC_OP_TIMEOUT_MS);
      await refresh();
      return r;
    },
    /** The repository that contains `path` (longest root wins), else the first one. */
    repoFor(path) {
      const p = String(path || '').toLowerCase().replace(/\//g, '\\');
      let best = null;
      for (const r of model.repos) {
        const root = String(r.root || '').toLowerCase().replace(/\//g, '\\').replace(/\\+$/, '');
        if ((p === root || p.startsWith(`${root}\\`)) && (!best || root.length > String(best.root).length)) best = r;
      }
      return best || model.repos[0] || null;
    },
  };
  wb.__wbcGit = model;
  refresh();
  return model;
}

/* ------------------------------------------------------------------ Upload / Get (M4 §12.2) */

const normPath = (p) => String(p || '').replace(/\//g, '\\').replace(/\\+$/, '').toLowerCase();
const isAbsPath = (p) => /^(?:[A-Za-z]:[\\/]|[\\/])/.test(String(p || ''));
const baseName = (p) => splitDirBase(p).base || String(p || '');
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
/** A stream file Get can write (have / expired / outside cannot). */
const fileActionable = (f) => !!f && !['have', 'expired', 'outside'].includes(f.state);
/** Commits Get Commits can take (fast-forward, or a new branch next to yours). */
const commitsActionable = (c) => !!(c && c.count && (c.state === 'ff' || c.state === 'branch'));
const UPLOAD_SKIP_SHORT = {
  secret: 'secret', large: 'over 8 MB', lfs: 'Git LFS', symlink: 'symbolic link', submodule: 'submodule',
  unmerged: 'unmerged', name: 'file name',
};
const BANNER_KEY = 'scmSyncBannerHidden';

/**
 * A SyncRepo map (uploaded / skipped) keyed by normalised absolute path. Built once per status
 * object (every change row looks itself up: rebuilding it per row would be rows × entries).
 */
const pathMaps = new WeakMap(); // the uploaded / skipped object → its Map
function pathMap(root, obj) {
  if (!obj || typeof obj !== 'object') return new Map();
  const cached = pathMaps.get(obj);
  if (cached) return cached;
  const out = new Map();
  for (const [k, v] of Object.entries(obj)) {
    const abs = isAbsPath(k) ? k : `${String(root || '').replace(/[\\/]+$/, '')}\\${k}`;
    out.set(normPath(abs), v);
  }
  pathMaps.set(obj, out);
  return out;
}

/**
 * The Upload / Get operations of a window, shared by the view, the Command Palette and the editor
 * banner. `sx` = {lib, model} once sync.js is loaded (desktop app only; both null before).
 * → {on(fn), ready(), keySet(), syncRepo(root), nameOf(stream), pending, upload(o), retract(paths),
 *    getFiles(stream, files, o), getAll(stream), getCommits(stream), dismiss(stream, paths?),
 *    undoGet(o), compare(stream, file, o), liveGet(root), switchInTerminal(branch, root),
 *    openWelcome(), pickStream(), onChanged(p), onModel()}
 */
function syncOps(wb, sx) {
  const pending = { upload: null, apply: null, undo: null }; // RV27: work that outlived its call
  const BUSY_OP = { upload: 'upload', apply: 'get', undo: 'undo' };
  const subs = new Set();
  const changed = () => { for (const fn of [...subs]) { try { fn(); } catch (err) { console.error(err); } } };
  const lib = () => sx.lib;
  const status = () => (sx.model ? sx.model.status : null);
  const syncOn = () => !!(sx.lib && sx.model && sx.lib.syncOn(wb));
  const keySet = () => { const s = status(); return !!(s && s.key && s.key.state === 'set'); };
  const nameOf = (s) => (s && s.machine && typeof s.machine.name === 'string' && s.machine.name.trim()) || 'the other PC';
  const isDirty = (p) => { try { return !!(wb.editors && typeof wb.editors.isDirty === 'function' && wb.editors.isDirty(p)); } catch { return false; } };
  const openWelcome = () => { try { wb.commands.run('workbench.action.openWelcome'); } catch (err) { console.warn('[wb] open Welcome', err); } };

  function fail(err, prefix) {
    if (err && err.code === 'E_SYNC_NOKEY') {
      notify(`${prefix}: ${errText(err)}`, 'error', { actions: [{ label: 'Open Welcome', run: openWelcome }] });
      return;
    }
    reportError(err, prefix);
  }

  /** Upload/Get usable now? Otherwise say why (once per click). */
  function ready() {
    if (!syncOn()) {
      notify('Upload and Get work in folder windows of the TermPocket app, on a PC whose TermPocket has them.', 'info');
      return false;
    }
    const s = status();
    if (!s) { notify('Upload/Get is still loading. Try again in a moment.', 'info'); return false; }
    const k = s.key && s.key.state;
    if (k === 'locked') { notify('The sync key is locked: allow TermPocket in the keychain.', 'warning', { actions: [{ label: 'Try Again', run: () => sx.model.refresh({ fetch: true }) }] }); return false; }
    if (k !== 'set') {
      notify('Upload and Get use your server and a sync key. Turn them on in Welcome › Upload/Get.', 'info', { actions: [{ label: 'Open Welcome', run: openWelcome }] });
      return false;
    }
    return true;
  }

  function syncRepo(root) {
    const k = normPath(root);
    return (sx.model ? sx.model.repos : []).find((r) => r && normPath(r.root) === k) || null;
  }

  /* ------------------------------------------------ long operations (RV27) */
  function startPending(op, text) {
    const prev = pending[op];
    if (prev && prev.toast && typeof prev.toast.close === 'function') prev.toast.close();
    const toast = notify(text, 'info', { timeout: 10 * 60 * 1000 });
    const p = { toast, at: Date.now(), sawBusy: false, timer: 0 };
    // A refresh a little later: busy shows the running work, or that it ended without an event.
    p.timer = setTimeout(() => { if (pending[op] === p && sx.model) sx.model.refresh(); }, 6000);
    pending[op] = p;
    changed();
    if (sx.model) sx.model.refresh();
  }
  function endPending(op, text, opts) {
    const p = pending[op];
    if (!p) return;
    pending[op] = null;
    clearTimeout(p.timer);
    try { if (p.toast && typeof p.toast.close === 'function') p.toast.close(); } catch { /* ignore */ }
    if (text) notify(text, 'info', opts);
    changed();
  }
  /** sync.changed of this folder: the final toast of work that timed out. */
  function onChanged(p) {
    const reason = p && p.reason;
    if (reason === 'upload') endPending('upload', 'Upload finished.');
    else if (reason === 'apply') endPending('apply', 'Get finished.', { actions: [{ label: 'Undo get', run: () => undoGet() }] });
    else if (reason === 'undo') endPending('undo', 'Undo get finished.');
  }
  /** Each model update: pending work whose busy state cleared without its event. */
  function onModel() {
    const s = status();
    const busy = s && s.busy && typeof s.busy === 'object' ? s.busy : null;
    for (const op of Object.keys(pending)) {
      const p = pending[op];
      if (!p || !s) continue;
      if (busy && busy.op === BUSY_OP[op]) { p.sawBusy = true; continue; }
      if (p.sawBusy || Date.now() - p.at > 5000) endPending(op, 'Done; refresh to see the result.');
    }
  }

  /* ------------------------------------------------ upload */
  function dirtyPaths() {
    const eds = wb.editors;
    if (!eds || typeof eds.dirtyUnder !== 'function') return [];
    const roots = (sx.model ? sx.model.repos : []).map((r) => r.root).filter(Boolean);
    const out = new Map();
    for (const root of roots) {
      try { for (const p of eds.dirtyUnder(root) || []) out.set(normPath(p), p); } catch { /* ignore */ }
    }
    return [...out.values()];
  }

  function uploadToast(r) {
    const up = Array.isArray(r && r.uploaded) ? r.uploaded : [];
    const sk = Array.isArray(r && r.skipped) ? r.skipped : [];
    const commits = r && r.commits && Number(r.commits.count) > 0 ? Number(r.commits.count) : 0;
    let head;
    if (up.length) head = `Uploaded ${plural(up.length, 'file')}${commits ? ` and ${plural(commits, 'commit')}` : ''} to your server.`;
    else if (commits) head = `Uploaded ${plural(commits, 'commit')} to your server.`;
    else head = sk.length ? 'Nothing was uploaded.' : 'Nothing to upload: everything is uploaded.';
    const lines = sk.slice(0, 3).map((s) => `· ${baseName(s.path)} not uploaded (${UPLOAD_SKIP_SHORT[s.reason] || s.reason || 'skipped'})`);
    if (sk.length > 3) lines.push(`and ${sk.length - 3} more`);
    notify([head, ...lines].join(' '), up.length || commits || !sk.length ? 'info' : 'warning');
  }

  /** Upload {paths} or {all:true} (+ commits, + force for confirmed secrets). */
  async function upload({ paths = null, all = false, commits = false, force = null } = {}) {
    if (!ready()) return;
    const list = Array.isArray(paths) ? paths.filter(Boolean) : [];
    if (!all && !list.length) return;
    if (all) {
      // RV30: Upload sends the files as they are on disk.
      const dirty = dirtyPaths();
      if (dirty.length) {
        const i = await wb.dialog({
          message: `${plural(dirty.length, 'file')} ${dirty.length === 1 ? 'has' : 'have'} unsaved changes. Upload sends files as they are on disk.`,
          detail: dirty.slice(0, 5).map(baseName).join('\n') + (dirty.length > 5 ? `\nand ${dirty.length - 5} more` : ''),
          buttons: ['Save All and Upload', 'Upload as Saved', 'Cancel'], type: 'warning', cancelId: 2,
        });
        if (i !== 0 && i !== 1) return;
        if (i === 0) {
          let ok = false;
          try { ok = (await wb.editors.saveAll()) !== false; } catch (err) { reportError(err, 'Save All failed'); return; }
          if (!ok) { notify('Some files could not be saved: nothing was uploaded.', 'warning'); return; }
        }
      }
    }
    const n = all ? lib().counts(status()).up : list.length;
    const p = all ? { all: true } : { paths: list };
    if (all && commits) p.commits = true;
    if (Array.isArray(force) && force.length) p.force = force;
    let r;
    try {
      r = await sx.model.run(n ? `Uploading ${n}…` : 'Uploading…', () => wb.call('sync.upload', p));
    } catch (err) {
      if (lib().stillWorking(err)) { startPending('upload', 'Still uploading… (a slow connection). The upload goes on on the PC.'); return; }
      fail(err, 'Upload failed');
      sx.model.refresh();
      return;
    }
    uploadToast(r);
    sx.model.refresh();
  }

  async function retract(paths) {
    if (!ready() || !paths.length) return;
    try {
      const r = await sx.model.run('Removing upload…', () => wb.call('sync.retract', { paths }));
      const n = Array.isArray(r && r.retracted) ? r.retracted.length : 0;
      notify(n ? `Removed the upload of ${n === 1 ? `'${baseName(r.retracted[0])}'` : plural(n, 'file')}.` : 'There was no upload to remove.', 'info');
    } catch (err) {
      fail(err, 'Remove Upload failed');
    }
    sx.model.refresh();
  }

  /* ------------------------------------------------ get */
  /** The conflict dialog (§12.3) → 'markers' | 'theirs' | 'mine' | 'compare' | null (Cancel). */
  async function conflictChoice(file, name) {
    const b = baseName(file.rel || file.path);
    const del = file.op === 'delete';
    const binary = !!file.binary;
    let message;
    if (del) message = `'${b}': you changed it, ${name} deleted it.`;
    else if (binary) message = `'${b}' is a binary file changed on both computers.`;
    else message = `'${b}' was changed here and on ${name} in the same lines.`;
    const detail = [
      'Keep mine leaves your file as it is.',
      del ? `Take theirs deletes it, as on ${name} (Undo get brings yours back).` : `Take theirs replaces it with ${name}'s version (Undo get brings yours back).`,
      del || binary ? '' : 'Write conflict markers puts both versions in the file for you to edit.',
    ].filter(Boolean).join('\n');
    const keys = del || binary ? ['theirs', 'mine', 'compare', null] : ['markers', 'theirs', 'mine', 'compare', null];
    const labels = { markers: 'Write conflict markers', theirs: 'Take theirs', mine: 'Keep mine', compare: 'Compare' };
    const buttons = keys.map((k) => (k ? labels[k] : 'Cancel'));
    const i = await wb.dialog({ message, detail, buttons, type: 'warning', cancelId: buttons.length - 1 });
    return Number.isInteger(i) && i >= 0 && i < keys.length ? keys[i] : null;
  }

  function applyFailed(err) {
    if (lib().stillWorking(err)) { startPending('apply', 'Still getting… (a slow connection). Get goes on on the PC.'); return; }
    if (err && err.code === 'E_CONFLICT') {
      notify(`${errText(err)}`.replace(/^./, (c) => c.toUpperCase()), 'warning');
      sx.model.refresh({ fetch: false });
      return;
    }
    fail(err, 'Get failed');
    sx.model.refresh();
  }

  function commitsText(c) {
    if (!c || c.how === 'have') return '';
    const br = c.branch ? String(c.branch) : 'the branch';
    if (c.how === 'ff') return `${br} was fast-forwarded.`;
    if (c.how === 'moved') return `${br} now points at the commits you got.`;
    if (c.how === 'created') return `The commits are on the new branch ${br}.`;
    return '';
  }

  function getToast(stream, r, r2, unresolved, revealFn) {
    const name = nameOf(stream);
    const applied = [...(r && Array.isArray(r.applied) ? r.applied : []), ...(r2 && Array.isArray(r2.applied) ? r2.applied : [])];
    const skipped = [...(r && Array.isArray(r.skipped) ? r.skipped : []), ...(r2 && Array.isArray(r2.skipped) ? r2.skipped : [])];
    const left = unresolved.length + (r2 && Array.isArray(r2.conflicts) ? r2.conflicts.length : 0);
    const batch = (r2 && r2.batch) || (r && r.batch);
    const parts = [];
    if (applied.length) parts.push(`Got ${plural(applied.length, 'file')} from ${name}.`);
    const ct = commitsText(r && r.commits);
    if (ct) parts.push(ct);
    if (left) parts.push(`${left} ${left === 1 ? 'has' : 'have'} a conflict: choose what to keep.`);
    const actions = [];
    if (left && revealFn) actions.push({ label: 'Show', run: revealFn });
    if (batch) actions.push({ label: 'Undo get', run: () => undoGet() });
    if (parts.length) notify(parts.join(' '), left ? 'warning' : 'info', actions.length ? { actions } : {});
    const failed = [];
    const other = [];
    let lookAgain = false;
    for (const s of skipped) {
      const b = baseName(s && s.path);
      const why = String((s && s.reason) || '');
      if (why === 'unsaved') notify(`'${b}' has unsaved changes in another window: save or revert it there.`, 'warning');
      else if (/changed since you looked/i.test(why)) { lookAgain = true; notify(`'${b}' was changed since you looked at it: look again.`, 'warning'); }
      else if (/^failed:/i.test(why)) failed.push(`'${b}': ${why.slice(7).trim()}`);
      else if (why !== 'mine') other.push(`'${b}' (${why || 'skipped'})`);
    }
    if (failed.length) notify(`Some files could not be written: ${failed.join('; ')}`, 'error');
    if (other.length) notify(`Not written: ${other.slice(0, 5).join(', ')}${other.length > 5 ? ` and ${other.length - 5} more` : ''}.`, 'info');
    if (!parts.length && !skipped.length) notify(`Nothing was written from ${name}.`, 'info');
    if (lookAgain) sx.model.refresh();
  }

  /**
   * Get (§12.2): unsaved check, choices for known conflicts first (RV15), one sync.apply with
   * `expect`, then the dialog for conflicts found while writing and a follow-up in the same group.
   */
  async function getFiles(stream, files, { all = false, commits = false, reveal = null } = {}) {
    if (!ready() || !stream) return;
    const name = nameOf(stream);
    const targets = (Array.isArray(files) ? files : []).filter(fileActionable);
    if (!targets.length && !commits) { notify('There is nothing to get here.', 'info'); return; }
    const dirty = targets.find((f) => isDirty(f.path));
    if (dirty) {
      await wb.dialog({ message: `'${baseName(dirty.path)}' has unsaved changes here. Save or revert it first.`, buttons: ['OK'], type: 'warning', cancelId: 0 });
      return;
    }
    const choices = {};
    const chosen = [];
    for (const f of targets) {
      if (f.state === 'conflict') {
        const c = await conflictChoice(f, name);
        if (c === null) return; // Cancel: nothing is written
        if (c === 'compare') { compare(stream, f, { pinned: true }); continue; }
        choices[f.path] = c;
      }
      chosen.push(f);
    }
    if (!chosen.length && !commits) return;
    const expect = {};
    for (const f of chosen) expect[f.path] = f.local ?? null;
    const p = { expect };
    if (!all || chosen.length !== targets.length) p.paths = chosen.map((f) => f.path);
    if (Object.keys(choices).length) p.choices = choices;
    if (commits) p.commits = true;
    const count = chosen.length;
    let r;
    try {
      r = await sx.model.run(count ? `Getting ${count}…` : 'Getting commits…', () => wb.call('sync.apply', { stream: stream.id, ...p }));
    } catch (err) {
      applyFailed(err);
      return;
    }
    const late = r && Array.isArray(r.conflicts) ? r.conflicts : [];
    const unresolved = [];
    let r2 = null;
    if (late.length) {
      const ch2 = {};
      const exp2 = {};
      let stop = false;
      for (const c of late) {
        if (stop) { unresolved.push(c); continue; }
        const known = (Array.isArray(stream.files) ? stream.files : []).find((x) => normPath(x.path) === normPath(c.path));
        const f = known ? { ...known, binary: !!(c.binary || known.binary) } : { path: c.path, rel: c.path, op: 'put', binary: !!c.binary, local: null };
        const ch = await conflictChoice(f, name);
        if (ch === null) { stop = true; unresolved.push(c); continue; }
        if (ch === 'compare') { compare(stream, f, { pinned: true }); unresolved.push(c); continue; }
        ch2[c.path] = ch;
        if (known) exp2[c.path] = known.local ?? null;
      }
      const paths2 = Object.keys(ch2);
      if (paths2.length) {
        const p2 = { stream: stream.id, paths: paths2, choices: ch2 };
        if (Object.keys(exp2).length) p2.expect = exp2;
        if (r.group) p2.group = r.group; // RV15: one Undo get undoes the whole Get
        try {
          r2 = await sx.model.run(`Getting ${paths2.length}…`, () => wb.call('sync.apply', p2));
        } catch (err) {
          applyFailed(err);
        }
      }
    }
    getToast(stream, r, r2, unresolved, reveal);
    sx.model.refresh();
  }

  async function getAll(stream, opts = {}) {
    if (!ready() || !stream) return;
    if (stream.otherRemote) {
      const name = nameOf(stream);
      const i = await wb.dialog({
        message: `${name}'s upload comes from a repository with the same history but another remote (a fork or a copy). Get anyway?`,
        buttons: ['Get', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (i !== 0) return;
    }
    await getFiles(stream, stream.files, { all: true, commits: commitsActionable(stream.commits), reveal: opts.reveal || null });
  }

  async function getCommits(stream) {
    if (!ready() || !stream || !commitsActionable(stream.commits)) return;
    let r;
    try {
      r = await sx.model.run('Getting commits…', () => wb.call('sync.apply', { stream: stream.id, paths: [], commits: true }));
    } catch (err) {
      applyFailed(err);
      return;
    }
    getToast(stream, r, null, [], null);
    sx.model.refresh();
  }

  async function dismiss(stream, paths = null) {
    if (!syncOn() || !stream) return;
    const p = { stream: stream.id };
    if (Array.isArray(paths) && paths.length) p.paths = paths;
    try { await wb.call('sync.dismiss', p); } catch (err) { fail(err, 'Dismiss failed'); }
    sx.model.refresh();
  }

  async function undoGet({ force = false } = {}) {
    if (!ready()) return;
    let r;
    try {
      r = await sx.model.run('Undoing Get…', () => wb.call('sync.undo', force ? { force: true } : {}));
    } catch (err) {
      if (lib().stillWorking(err)) { startPending('undo', 'Still undoing Get… (a slow connection).'); return; }
      if (err && err.code === 'E_CONFLICT' && !force) {
        const paths = err.data && Array.isArray(err.data.paths) ? err.data.paths : [];
        const message = paths.length > 1
          ? `${paths.length} files were edited after Get. Undo get replaces those edits too.`
          : `'${paths.length ? baseName(paths[0]) : 'A file'}' was edited after Get. Undo get replaces those edits too.`;
        const i = await wb.dialog({
          message, detail: paths.length > 1 ? paths.slice(0, 8).map(baseName).join('\n') : '',
          buttons: ['Undo get', 'Cancel'], type: 'warning', cancelId: 1,
        });
        if (i === 0) await undoGet({ force: true });
        return;
      }
      fail(err, 'Undo get failed');
      sx.model.refresh();
      return;
    }
    const n = Array.isArray(r && r.restored) ? r.restored.length : 0;
    const refs = Array.isArray(r && r.refs) ? r.refs.length : 0;
    notify(`Undo get: restored ${plural(n, 'file')}${refs ? ` and ${plural(refs, 'branch', 'branches')}` : ''}.`, 'info');
    sx.model.refresh();
  }

  /** Diff editor: theirs (or the merge preview) ↔ the working tree. */
  function compare(stream, file, { pinned = false, merged = false } = {}) {
    if (!stream || !file) return;
    const ref = merged ? `sync:${stream.id}:merged` : `sync:${stream.id}`;
    try {
      const r = wb.editors.open(file.path, { diffWith: ref, preview: !pinned });
      if (r && typeof r.catch === 'function') r.catch((err) => reportError(err, `Could not compare ${baseName(file.path)}`));
    } catch (err) { reportError(err, `Could not compare ${baseName(file.path)}`); }
  }

  /** The newest stream with something to get (quick pick when there are several). */
  async function pickStream() {
    const list = [];
    for (const r of sx.model ? sx.model.repos : []) for (const s of Array.isArray(r.streams) ? r.streams : []) if (s && Number(s.down) > 0) list.push(s);
    if (!list.length) { notify('There is nothing to get from your other PCs.', 'info'); return null; }
    list.sort((a, b) => (Number(b.at) || 0) - (Number(a.at) || 0));
    if (list.length === 1) return list[0];
    const it = await wb.quickPick(list.map((s) => ({
      label: `From ${nameOf(s)} · ${s.branch || 'no branch'}`,
      description: `${plural(Number(s.down) || 0, 'file')} · ${lib().agoText(s.at)}`,
      value: s,
    })), { placeholder: 'Get from which upload?' });
    return it ? it.value || null : null;
  }

  /* ------------------------------------------------ live Get (§12.6) */
  function liveError(err, name) {
    const code = err && err.code;
    if (code === 'E_NOREPO') notify(`${name} has no changes for this repository.`, 'info');
    else if (code === 'E_SYNC_KEY') notify(`${name} uses a different sync key: enter its sync code here (Welcome › Upload/Get).`, 'warning', { actions: [{ label: 'Open Welcome', run: openWelcome }] });
    else if (code === 'E_SYNC_NOKEY') notify(`${name} has no sync key.`, 'warning');
    else if (code === 'E_NOMETHOD' || code === 'E_SYNC_OLD') notify(`${name} runs an older TermPocket without Upload/Get: update it.`, 'warning');
    else if (code === 'E_NOROUTE') notify(`${name} cannot be reached directly (it is not on your relay or Tailscale). On ${name} press Upload All instead.`, 'warning');
    else reportError(err, `Get from ${name} failed`);
  }

  async function liveGet(root) {
    const peers = wb.app && wb.app.syncPeers;
    if (!peers) { notify('Get directly from an online PC works in a window of this computer.', 'info'); return; }
    if (!ready()) return;
    const s = status();
    const repo = root ? syncRepo(root) : (sx.model.repos[0] || null);
    if (!repo || !Array.isArray(repo.tags) || !repo.tags.length) {
      notify(repo && repo.reason ? `Get directly: ${repo.reason}.` : 'Get directly needs a Git repository with a first commit or a remote.', 'info');
      return;
    }
    let list;
    try {
      list = await sx.model.run('Checking your PCs…', () => peers.list());
    } catch (err) { reportError(err, 'Your PCs could not be listed'); return; }
    const items = lib().peerItems(list);
    if (!items.length) { notify('There are no other PCs on this computer: add one in Welcome › PCs.', 'info'); return; }
    const it = await wb.quickPick(items, { placeholder: 'Get directly from which PC?' });
    const peer = it && it.value;
    if (!peer) return;
    const name = peer.name || 'The PC';
    if (peer.state === 'rejected') { notify(`${name} refused this computer's pairing: pair again in Welcome › PCs.`, 'warning'); return; }
    if (!peer.online) { notify(`${name} is offline. Get still works for what it uploaded.`, 'info'); return; }
    const nonce = lib().newNonce(); // fresh per Get (RV2)
    let last = null;
    try {
      await sx.model.run(`Getting from ${name}…`, () => peers.export(peer.id, { tags: repo.tags.slice(0, 2), kid: s.key.kid, nonce, branch: repo.branch || undefined }, async (page) => {
        if (!page || page.nonce !== nonce) {
          const e = new Error(`${name} sent an answer that does not belong to this Get`);
          e.code = 'E_SYNC_DAMAGED';
          throw e;
        }
        last = await wb.call('sync.import', { page, nonce });
      }));
    } catch (err) {
      liveError(err, name);
      return;
    }
    await sx.model.refresh();
    if (last && Number(last.files) > 0) notify(`${name}: ${plural(Number(last.files), 'file')} to look at (just now, live).`, 'info');
    else notify(`${name} has no changes for this repository.`, 'info');
  }

  /* ------------------------------------------------ branch banner */
  async function switchInTerminal(branch, root) {
    if (!lib() || !lib().switchCommandOk(branch)) return;
    try {
      const first = wb.workspace && Array.isArray(wb.workspace.folders) && wb.workspace.folders[0] ? wb.workspace.folders[0].path : '';
      const p = root && normPath(root) !== normPath(first) ? { cwd: root, name: 'git switch' } : { name: 'git switch' };
      const t = await wb.call('terminals.create', p);
      const id = t && (t.ptyId || t.tid);
      if (!id) throw new Error('the terminal could not be started');
      // Typed, not run (RV31): the name passed switchCommandOk, so no shell reads anything special in it.
      await wb.app.conn.request('pty.input', { id, d: `git switch ${branch}` }, { timeout: 10000 });
      try { if (wb.panel && typeof wb.panel.show === 'function') wb.panel.show('terminal', { focus: true }); } catch { /* ignore */ }
    } catch (err) {
      reportError(err, 'Could not open a terminal');
    }
  }

  return {
    on(fn) { subs.add(fn); return () => subs.delete(fn); },
    get pending() { return pending; },
    syncOn, keySet, ready, syncRepo, nameOf, openWelcome,
    upload, retract, getFiles, getAll, getCommits, dismiss, undoGet, compare, liveGet, pickStream, switchInTerminal,
    onChanged, onModel,
  };
}

/* ------------------------------------------------------------------ view */

/** The OS's trash for a path on the PC: Recycle Bin for a Windows path, else Trash. */
const trashName = (p) => (/^[A-Za-z]:|^\\\\/.test(String(p || '')) ? 'Recycle Bin' : 'Trash');

/** The <reason> of an E_TRASH message "<path> cannot be moved to the trash here (<reason>); …". */
function trashReason(message) {
  const s = String(message || '');
  const at = s.indexOf('trash here (');
  if (at < 0) return '';
  const rest = s.slice(at + 'trash here ('.length);
  const end = rest.lastIndexOf(');') >= 0 ? rest.lastIndexOf(');') : rest.lastIndexOf(')');
  return (end >= 0 ? rest.slice(0, end) : rest).trim();
}

function mountScm(wb, container, model, ctx, sx) {
  ensureScmCss();
  // Read-only Git (the server copy): changes and their diffs only.
  const RO = gitReadOnly(wb);
  let visible = false;
  let busy = 0;
  const drafts = new Map(); // repo root → message typed here (survives refreshes)
  const collapsedGroups = new Set(local.get('scmCollapsed', []) || []);
  // Streams from other PCs on another branch / remote start collapsed: the ones opened are kept here.
  const openStreams = new Set(local.get('scmStreamsOpen', []) || []);
  // The other worktrees start collapsed (the folder's own changes are what counts), unless opened here before.
  let worktreesOpen = local.get('scmWorktreesOpen', false) === true;
  const ops = sx.ops;
  const offs = [];

  const input = h('textarea', {
    class: 'wbc-scm-input', rows: 1, spellcheck: false, 'aria-label': 'Source Control Input',
    placeholder: 'Message (Ctrl+Enter to commit)',
  });
  // The Commit split button (VS Code's): main = Commit, ▾ = Commit (Amend) · Commit & Push · Commit & Sync · Stage All & Commit.
  const commitBtn = h('button', { type: 'button', class: 'wbc-button wbc-scm-commit-main', title: 'Commit Changes' }, cicon('check', { size: 16 }), h('span', 'Commit'));
  const commitDrop = h('button', { type: 'button', class: 'wbc-button wbc-scm-commit-drop', title: 'More Actions...', 'aria-label': 'More Commit Actions' }, cicon('chevron-down', { size: 16 }));
  const commitSplit = h('div', { class: 'wbc-scm-commit-split' }, commitBtn, commitDrop);
  // Upload split button (M4): main = Upload All, ▾ = Upload All · Upload with N Commits.
  const upMain = h('button', { type: 'button', class: 'wbc-button wbc-scm-up', title: 'Upload All' }, cicon('cloud-upload', { size: 16 }), h('span', 'Upload'));
  const upDrop = h('button', { type: 'button', class: 'wbc-button wbc-scm-up-drop', title: 'More Upload Actions…', 'aria-label': 'More Upload Actions' }, cicon('chevron-down', { size: 16 }));
  const upSplit = h('div', { class: 'wbc-scm-split', hidden: true }, upMain, upDrop);
  const top = h('div', { class: 'wbc-side-top scm' }, input, h('div', { class: 'wbc-scm-commit' }, commitSplit, upSplit));
  const msg = h('div', { class: 'wbc-message', hidden: true });
  // "Server copy: read-only. Commit and push on a computer." (read-only Git only).
  const roMsg = h('div', { class: 'wbc-scm-sync-msg wbc-scm-readonly', hidden: !RO }, h('div', { class: 'wbc-scm-sync-line dim' }, SRV_SCM_TEXT));
  const syncMsg = h('div', { class: 'wbc-scm-sync-msg', hidden: true });
  const banner = h('div', { class: 'wbc-scm-banner', hidden: true, role: 'status' });
  const pubMsg = h('div', { class: 'wbc-scm-sync-msg wbc-scm-publish', hidden: true });
  const scroller = h('div', { class: 'wbc-scroll' });
  const titleUpload = actionBtn('cloud-upload', 'Upload All', () => ops.upload({ all: true }));
  titleUpload.hidden = true;
  const refreshAll = () => { model.refresh(); if (sx.model) sx.model.refresh({ fetch: true }); loadGraph({ force: true }); };
  // The side bar's title keeps "..." (and Upload All); Commit and Refresh sit on the Changes header.
  const titleActions = h('div', { class: 'wbc-title-actions' },
    titleUpload,
    actionBtn('ellipsis', 'More Actions...', (e) => moreMenu(e.currentTarget)));
  const inTitle = !!(ctx && ctx.actions instanceof Element);
  if (inTitle) ctx.actions.append(titleActions);

  /* ------------------------------------------------ the two sections and the sash between them */
  const panes = local.get('scmPanes', {}) || {};
  let changesOpen = panes.changes !== false;
  let graphOpen = panes.graph !== false;
  let graphH = Number(panes.graphH) > 0 ? Number(panes.graphH) : 0; // 0: the default (40 %)
  const savePanes = () => local.set('scmPanes', { changes: changesOpen, graph: graphOpen, graphH: graphH || null });

  function paneHeader(title, actions, onToggle) {
    const tw = h('span', { class: 'wbc-scm-pane-twistie', 'aria-hidden': 'true' }, cicon('chevron-down'));
    const el = h('div', { class: 'wbc-scm-pane-header', role: 'button', tabindex: '0', 'aria-expanded': 'true' },
      tw, h('h3', { class: 'wbc-scm-pane-title' }, title), h('div', { class: 'wbc-scm-pane-actions' }, ...actions));
    el.addEventListener('click', (e) => { if (!e.target.closest('.wbc-scm-pane-actions')) onToggle(); });
    el.addEventListener('keydown', (e) => {
      if (e.target === el && (e.key === 'Enter' || e.key === ' ')) { e.preventDefault(); onToggle(); }
    });
    return {
      el,
      setOpen(open) { tw.replaceChildren(cicon(open ? 'chevron-down' : 'chevron-right')); el.setAttribute('aria-expanded', String(open)); },
    };
  }

  const changesHead = paneHeader('Changes', [
    RO ? null : actionBtn('check', 'Commit (Ctrl+Enter)', () => commit()),
    actionBtn('refresh', 'Refresh', refreshAll),
  ].filter(Boolean), () => { changesOpen = !changesOpen; savePanes(); applyLayout(); });
  const changesPane = h('section', { class: 'wbc-scm-pane changes', 'aria-label': 'Changes' }, changesHead.el,
    h('div', { class: 'wbc-scm-pane-body' }, top, roMsg, msg, syncMsg, pubMsg, banner, scroller));

  // The history item reference filter of each repository (VS Code's scm.graphView.referencesFilter):
  // 'auto' (the current branch, its upstream and its base) | 'all' | [full ref names]. An older
  // build's "Show All Branches" becomes 'all'.
  const graphFilters = local.get('scmGraphFilters', null) || (local.get('scmGraphAll', false) ? { '*': 'all' } : {});
  const filterLabelEl = h('span', { class: 'wbc-scm-filter-name' });
  const filterBtn = h('button', { type: 'button', class: 'wbc-scm-filter', 'aria-label': 'History Item Reference Picker' },
    cicon('git-branch', { size: 16 }), filterLabelEl);
  filterBtn.addEventListener('mousedown', (e) => e.preventDefault());
  filterBtn.addEventListener('click', (e) => { e.stopPropagation(); pickHistoryItemRefs(); });
  const revealBtn = actionBtn('target', 'Go to Current History Item', () => revealHead());
  // VS Code's Git extension: Fetch, Pull, and Push (Publish Branch while the branch has no upstream).
  const netBtns = {
    fetch: actionBtn('repo-fetch', 'Fetch', () => net('fetch')),
    pull: actionBtn('repo-pull', 'Pull', () => net('pull')),
    push: actionBtn('repo-push', 'Push', () => net('push')),
    publish: actionBtn('cloud-upload', 'Publish Branch', () => net('push')),
  };
  netBtns.publish.hidden = true;
  const graphHead = paneHeader('Graph', [
    filterBtn,
    revealBtn,
    netBtns.fetch, netBtns.pull, netBtns.push, netBtns.publish,
    actionBtn('refresh', 'Refresh', () => loadGraph({ force: true })),
    actionBtn('ellipsis', 'More Actions...', (e) => graphMenu(e.currentTarget)),
  ], () => { graphOpen = !graphOpen; savePanes(); applyLayout(); if (graphOpen) loadGraph(); });
  const graphMsg = h('div', { class: 'wbc-scm-graph-msg', hidden: true });
  const graphScroller = h('div', { class: 'wbc-scroll' });
  const graphPane = h('section', { class: 'wbc-scm-pane graph', 'aria-label': 'Graph', hidden: true }, graphHead.el,
    h('div', { class: 'wbc-scm-pane-body' }, graphMsg, graphScroller));
  const sash = h('div', { class: 'wbc-scm-sash', 'aria-hidden': 'true', hidden: true });

  const root = h('div', { class: 'wbc-view wbc-side wbc-scm', 'aria-label': 'Source Control' },
    inTitle ? null : h('div', { class: 'wbc-side-toolbar' }, titleActions), changesPane, sash, graphPane);
  container.append(root);

  function applyLayout() {
    const both = changesOpen && graphOpen && !graphPane.hidden;
    changesPane.classList.toggle('collapsed', !changesOpen);
    graphPane.classList.toggle('collapsed', !graphOpen);
    root.classList.toggle('changes-collapsed', !changesOpen);
    sash.hidden = !both;
    graphPane.style.flexBasis = both && graphH ? `${graphH}px` : '';
    changesHead.setOpen(changesOpen);
    graphHead.setOpen(graphOpen);
  }

  sash.addEventListener('pointerdown', (e) => {
    if (e.button !== 0) return;
    e.preventDefault();
    const startY = e.clientY;
    const startH = graphPane.getBoundingClientRect().height;
    const total = root.getBoundingClientRect().height;
    const max = Math.max(GRAPH_MIN_H, total - 22 - GRAPH_MIN_H);
    try { sash.setPointerCapture(e.pointerId); } catch { /* ignore */ }
    sash.classList.add('dragging');
    const move = (ev) => {
      graphH = Math.round(clamp(startH - (ev.clientY - startY), GRAPH_MIN_H, max));
      applyLayout();
    };
    const end = () => {
      sash.removeEventListener('pointermove', move);
      sash.removeEventListener('pointerup', end);
      sash.removeEventListener('pointercancel', end);
      sash.classList.remove('dragging');
      savePanes();
    };
    sash.addEventListener('pointermove', move);
    sash.addEventListener('pointerup', end);
    sash.addEventListener('pointercancel', end);
  });
  // Double-click: back to the default size.
  sash.addEventListener('dblclick', () => { graphH = 0; savePanes(); applyLayout(); });
  applyLayout();

  // The Graph: supported null (not asked yet) | true | false ("unknown method": the section stays hidden).
  const graph = {
    supported: null, commits: [], more: false, loading: false, error: '', key: '', seq: 0,
    head: null, upstream: null, branch: null,
    // git.log's refs: current (headRef), upstream, base, the merge base of HEAD and its upstream,
    // the filter it used ('auto' | 'all' | [ids]) and the refs of that filter.
    headRef: null, upstreamRef: null, baseRef: null, mergeBase: null, filter: 'auto', filterRefs: [],
    viewModels: [], refsSupported: null,
  };
  let netBusy = '';
  let graphNodes = [];

  let nodes = [];
  const tree = createTree({
    label: 'Source Control',
    roots: () => nodes,
    rowClass: (n) => (n.kind === 'group' || n.kind === 'wt-group' ? 'scm-group' : n.kind === 'repo' ? 'scm-repo' : n.kind === 'repo-error' ? 'scm-repo-error'
      : n.kind === 'stream' ? 'scm-stream' : n.kind === 'stream-file' ? 'scm-file scm-stream-file' : n.kind === 'stream-commits' ? 'scm-stream-commits'
        : n.kind === 'worktree' ? 'scm-file scm-worktree' : 'scm-file'),
    renderRow: (n, row) => {
      if (n.kind === 'stream' || n.kind === 'stream-file' || n.kind === 'stream-commits') { renderStreamRow(n, row); return; }
      if (n.kind === 'wt-group' || n.kind === 'worktree') { renderWorktreeRow(n, row); return; }
      if (n.kind === 'repo') {
        const err = repoError(n.repo);
        if (err) row.title = `${n.repo.name}: ${err}`;
        row.append(
          h('span', { class: 'wbc-label wbc-strong' }, n.repo.name),
          err ? h('span', { class: 'wbc-desc wbc-scm-repo-error' }, err) : h('span', { class: 'wbc-desc' }, branchText(n.repo)));
        return;
      }
      if (n.kind === 'repo-error') {
        row.title = n.text;
        row.append(cicon('warning'), h('span', { class: 'wbc-label wbc-scm-repo-error' }, n.text));
        return;
      }
      if (n.kind === 'group') {
        row.title = n.title;
        row.append(
          h('span', { class: 'wbc-label' }, n.title),
          h('span', { class: 'wbc-row-end' },
            h('span', { class: 'wbc-hover-actions wbc-actions' }, ...groupActions(n)),
            countBadge(n.children.length)));
        return;
      }
      const c = n.c;
      const st = c.conflict ? '!' : c.status;
      const cls = c.conflict ? 'git-conflict' : `git-${st}`;
      row.title = `${n.rel} • ${STATUS_TITLE[st] || st}${c.staged ? ' (staged)' : ''}`;
      row.append(
        fileIcon(wb, n.base),
        h('span', { class: ['wbc-label', cls] }, n.base),
        n.dir ? h('span', { class: 'wbc-desc' }, n.dir) : null,
        RO && c.edited ? h('span', { class: 'wbc-desc wbc-scm-edited', title: 'Changed in this browser, in the server copy' }, SRV_EDITED_TEXT) : null,
        h('span', { class: 'wbc-row-end' },
          h('span', { class: 'wbc-hover-actions wbc-actions' }, ...fileActions(n)),
          syncDeco(n),
          h('span', { class: ['wbc-deco', cls], title: STATUS_TITLE[st] || st }, st)));
    },
    onOpen: (n, { pinned }) => {
      if (n.kind === 'worktree') { openWorktree(n.w); return; }
      if (n.kind === 'file') openChange(n, pinned);
      else if (n.kind === 'stream-file' && n.file.state !== 'expired' && n.file.state !== 'outside') ops.compare(n.stream, n.file, { pinned });
    },
    onToggle: (n, open) => {
      if (n.kind === 'stream') {
        if (n.defaultOpen) { if (open) collapsedGroups.delete(n.key); else collapsedGroups.add(n.key); }
        else if (open) openStreams.add(n.key); else openStreams.delete(n.key);
        local.set('scmCollapsed', [...collapsedGroups].slice(-40));
        local.set('scmStreamsOpen', [...openStreams].slice(-20));
        return;
      }
      if (n.kind === 'wt-group') { worktreesOpen = open; local.set('scmWorktreesOpen', open); return; }
      if (n.kind !== 'group') return;
      if (open) collapsedGroups.delete(n.key); else collapsedGroups.add(n.key);
      local.set('scmCollapsed', [...collapsedGroups].slice(-40));
    },
    onContext: (n, e) => {
      if (n.kind === 'file') fileMenu(n, e.clientX, e.clientY);
      else if (n.kind === 'group') groupMenu(n, e.clientX, e.clientY);
      else if (n.kind === 'stream') streamMenu(n, e.clientX, e.clientY);
      else if (n.kind === 'stream-file') streamFileMenu(n, e.clientX, e.clientY);
      else if (n.kind === 'stream-commits') streamCommitsMenu(n, e.clientX, e.clientY);
    },
    onKey: (n, e) => {
      if (n.kind !== 'file' || RO) return false;
      if (e.key === 'Delete') { discard([n]); return true; }
      return false;
    },
  });
  scroller.append(tree.el);

  /* --------------------------------------------------------- building */

  function branchText(r) {
    if (!r) return '';
    let s = r.branch || (r.detached ? (r.commit || '').slice(0, 8) : '');
    if (r.ahead || r.behind) s += ` ${r.behind || 0}↓ ${r.ahead || 0}↑`;
    return s;
  }

  function rebuild() {
    const repos = model.repos;
    const multi = repos.length > 1;
    nodes = [];
    for (const r of repos) {
      const name = splitDirBase(r.root).base || r.root;
      const err = repoError(r);
      if (err) {
        // Git refuses to read this repository (dubious ownership, broken .git): its text, no changes.
        if (multi) nodes.push({ id: `r:${r.root}`, kind: 'repo', repo: { ...r, name }, children: [], expanded: true });
        else nodes.push({ id: `e:${r.root}`, kind: 'repo-error', repo: r, text: err });
        continue;
      }
      const groups = [];
      const changes = Array.isArray(r.changes) ? r.changes : [];
      const conflicts = changes.filter((c) => c.conflict);
      const staged = changes.filter((c) => c.staged && !c.conflict);
      const work = changes.filter((c) => !c.staged && !c.conflict);
      const mk = (key, title, list, kind) => {
        const gk = `${r.root}\n${key}`;
        return {
          id: `g:${gk}`, key: gk, kind: 'group', group: kind, title, repo: r, expanded: !collapsedGroups.has(gk),
          children: list.map((c) => fileNode(r, c, kind)),
        };
      };
      if (conflicts.length) groups.push(mk('merge', 'Merge Changes', conflicts, 'merge'));
      if (staged.length) groups.push(mk('index', 'Staged Changes', staged, 'index'));
      groups.push(mk('work', 'Changes', work, 'work'));
      // Uploads of the other PCs sit above Merge Changes, newest first.
      const streams = streamNodes(r);
      if (multi) nodes.push({ id: `r:${r.root}`, kind: 'repo', repo: { ...r, name }, children: [...streams, ...groups], expanded: true });
      else nodes.push(...streams, ...groups);
    }
    if (repos.length) nodes.push(...worktreeNodes());
    tree.render();
    renderTop();
    renderMessage();
    renderSync();
    loadGraph();
  }

  /* --------------------------------------------------------- other worktrees (2.4, D7) */
  // The desktop app lists the repository's other worktrees (git.worktrees {ws}; not this folder, nor a
  // bare or prunable one) as "Other worktrees of this repository": "app-fix · fix-login · 3 changes",
  // each with [Open] (its folder in a window of its own). Not in VS Code windows, the server copy or the website;
  // a PC without git.worktrees shows nothing.
  let wtList = [];
  let wtSeq = 0;
  let wtTimer = 0;
  const wtOn = () => !isVsc(wb) && !RO && !!wb.windowId && !!wb.app && wb.app.desktop === true && typeof wb.app.switchTo === 'function';
  async function loadWorktreeList() {
    if (!wtOn()) { if (wtList.length) { wtList = []; if (visible) rebuild(); } return; }
    const my = ++wtSeq;
    let list = [];
    try {
      list = otherWorktrees(await callT(wb, 'git.worktrees', {}));
    } catch (err) {
      if (!unknownMethod(err)) console.warn('[wb] git.worktrees failed', errText(err));
      list = [];
    }
    if (my !== wtSeq) return;
    const key = (l) => JSON.stringify(l.map((w) => [w.path, w.name, w.branch, w.detached, w.changes, w.ahead, w.ws]));
    if (key(list) === key(wtList)) return;
    wtList = list;
    if (visible) rebuild();
  }
  let wtAt = 0;
  /** Asked when the view is shown, and after the model's changes at most every 30 s (each worktree's status). */
  const loadWorktreesSoon = ({ force = false } = {}) => {
    if (!force && Date.now() - wtAt < 30000) return;
    clearTimeout(wtTimer);
    wtTimer = setTimeout(() => { wtAt = Date.now(); loadWorktreeList(); }, 600);
  };
  function worktreeNodes() {
    if (!wtOn() || !wtList.length) return [];
    return [{
      id: 'wt:group', kind: 'wt-group', title: WORKTREES_TITLE, expanded: worktreesOpen,
      children: wtList.map((w) => ({ id: `wt:${w.path}`, kind: 'worktree', w })),
    }];
  }
  function renderWorktreeRow(n, row) {
    if (n.kind === 'wt-group') {
      row.title = n.title;
      row.append(h('span', { class: 'wbc-label' }, n.title), h('span', { class: 'wbc-row-end' }, countBadge(n.children.length)));
      return;
    }
    const w = n.w;
    row.title = w.path;
    row.append(
      cicon('git-branch'),
      h('span', { class: 'wbc-label', dir: 'auto' }, worktreeRowText(w)),
      h('span', { class: 'wbc-row-end' },
        h('span', { class: 'wbc-actions' }, actionBtn('folder-opened', 'Open', () => openWorktree(w)))));
  }
  /** [Open]: the worktree's folder in a window of its own (workspace.open on its PC when it has no folder id yet). */
  async function openWorktree(w) {
    const app = wb.app;
    const name = (typeof w.name === 'string' && w.name) || splitDirBase(w.path).base || 'worktree';
    try {
      let ws = typeof w.ws === 'string' && /^[0-9a-f]{16}$/.test(w.ws) ? w.ws : null;
      if (!ws) {
        const opened = await app.conn.request('workspace.open', { path: String(w.path) }, { timeout: 30000 });
        ws = opened && typeof opened.ws === 'string' ? opened.ws : null;
      }
      if (!ws) throw new Error('The PC did not open that folder.');
      await (typeof app.openPlace === 'function' ? app.openPlace : app.switchTo)(app.machineId, ws, { name });
    } catch (err) {
      reportError(err, `Could not open ${name}`);
    }
  }

  /* --------------------------------------------------------- Upload / Get */

  /** The SyncRepo of a git repository while Upload/Get is on and the key is set, else null. */
  function syncRepoOf(r) {
    if (!r || !ops.syncOn() || !ops.keySet()) return null;
    return ops.syncRepo(r.root);
  }
  /** Can files of this repository be uploaded (a first commit or a remote)? */
  const uploadable = (sr) => !!(sr && sr.ok !== false);

  function streamNodes(r) {
    const sr = syncRepoOf(r);
    if (!sr || !Array.isArray(sr.streams)) return [];
    return [...sr.streams].filter(Boolean).sort((a, b) => (Number(b.at) || 0) - (Number(a.at) || 0)).map((s) => {
      const key = `stream:${s.id}`;
      const defaultOpen = !s.otherBranch && !s.otherRemote;
      const kids = (Array.isArray(s.files) ? s.files : []).map((f) => {
        const rel = typeof f.rel === 'string' && f.rel ? f.rel : relativeTo(f.path, [r.root]);
        const { dir, base } = splitDirBase(rel);
        return { id: `sf:${s.id}:${f.path}`, kind: 'stream-file', stream: s, file: f, repo: r, srepo: sr, rel, dir, base };
      });
      if (s.commits && Number(s.commits.count) > 0) kids.push({ id: `sc:${s.id}`, kind: 'stream-commits', stream: s, repo: r, srepo: sr });
      return {
        id: `s:${s.id}`, key, kind: 'stream', stream: s, repo: r, srepo: sr, defaultOpen,
        expanded: defaultOpen ? !collapsedGroups.has(key) : openStreams.has(key), children: kids,
      };
    });
  }

  function streamLabel(s) {
    const lib = sx.lib;
    const n = Array.isArray(s.files) ? s.files.length : 0;
    const when = `${lib.agoText(s.at)}${s.source === 'live' ? ' (live)' : ''}`;
    return `From ${ops.nameOf(s)} · ${s.branch || 'no branch'} · ${n === 1 ? '1 file' : `${n} files`}${when ? ` · ${when}` : ''}${s.otherRemote ? ' · another remote' : ''}`;
  }

  function commitsTip(c, name) {
    const br = c.branch ? String(c.branch) : 'your branch';
    switch (c.state) {
      case 'ff': return `Fast-forwards ${br}`;
      case 'branch': return `Your branch has other commits: Get Commits keeps them as branch ${br}`;
      case 'needs-base': return 'Fetch the branch first (git fetch)';
      case 'have': return 'You already have these commits';
      case 'expired': return `Ask ${name} to upload them again`;
      default: return '';
    }
  }

  function renderStreamRow(n, row) {
    const lib = sx.lib;
    const s = n.stream;
    const name = ops.nameOf(s);
    if (n.kind === 'stream') {
      const label = streamLabel(s);
      row.title = [label, s.otherRemote ? 'Same history, different remote (a fork or a copy of this repository)' : '', s.warning || ''].filter(Boolean).join('\n');
      row.append(
        h('span', { class: ['wbc-sync-ico', s.warning ? 'warn' : ''] }, cicon(s.warning ? 'warning' : 'cloud-download', { size: 14 })),
        h('span', { class: 'wbc-label wbc-sync-stream-label' }, label),
        h('span', { class: 'wbc-row-end' },
          h('span', { class: 'wbc-hover-actions wbc-actions' }, ...streamActions(n)),
          Number(s.down) > 0 ? countBadge(Number(s.down)) : null));
      return;
    }
    if (n.kind === 'stream-commits') {
      const c = s.commits;
      const subjects = Array.isArray(c.subjects) ? c.subjects.map(String) : [];
      const count = Number(c.count) || 0;
      const label = `${count === 1 ? '1 commit' : `${count} commits`}${subjects.length ? `: ${subjects.slice(0, 3).join(', ')}${subjects.length > 3 ? ', …' : ''}` : ''}`;
      row.title = [label, commitsTip(c, name)].filter(Boolean).join('\n');
      row.append(
        h('span', { class: 'wbc-sync-ico' }, cicon('git-commit', { size: 14 })),
        h('span', { class: 'wbc-label' }, label),
        h('span', { class: 'wbc-row-end' },
          h('span', { class: 'wbc-hover-actions wbc-actions' },
            commitsActionable(c) ? actionBtn('cloud-download', 'Get Commits', () => ops.getCommits(s)) : null),
          commitsActionable(c) ? null : h('span', { class: ['wbc-sync-chip', c.state === 'expired' ? 'expired' : 'have'], title: commitsTip(c, name) },
            c.state === 'needs-base' ? 'fetch first' : c.state === 'expired' ? 'expired' : 'have')));
      return;
    }
    const f = n.file;
    const letter = f.op === 'delete' ? 'D' : f.op === 'rename' ? 'R' : f.local == null ? 'A' : 'M';
    const tip = lib.chipTip(f, name);
    row.title = `${n.rel}${f.orig ? ` ← ${f.orig}` : ''} • ${tip}`;
    row.append(
      fileIcon(wb, n.base),
      h('span', { class: ['wbc-label', f.op === 'delete' ? 'git-D' : ''] }, n.base),
      n.dir ? h('span', { class: 'wbc-desc' }, n.dir) : null,
      h('span', { class: 'wbc-row-end' },
        h('span', { class: 'wbc-hover-actions wbc-actions' }, ...streamFileActions(n)),
        h('span', { class: ['wbc-sync-chip', String(f.state || '')], title: tip }, lib.chipText(f.state)),
        h('span', { class: ['wbc-deco', `git-${letter}`], title: f.op === 'delete' ? 'Deleted there' : f.op === 'rename' ? 'Renamed there' : letter === 'A' ? 'New there' : 'Changed there' }, letter)));
  }

  const undoable = (n) => !!(n.srepo && n.srepo.lastGet && n.srepo.lastGet.undoable);

  function streamActions(n) {
    const s = n.stream;
    const acts = [];
    if (Number(s.down) > 0 || commitsActionable(s.commits)) acts.push(actionBtn('cloud-download', 'Get All', () => ops.getAll(s, { reveal: () => revealStream(s.id) })));
    acts.push(actionBtn('close', 'Dismiss', () => ops.dismiss(s)));
    if (undoable(n)) acts.push(actionBtn('discard', 'Undo Get', () => ops.undoGet()));
    return acts;
  }

  function streamFileActions(n) {
    const f = n.file;
    const acts = [];
    if (f.state !== 'expired' && f.state !== 'outside' && f.op !== 'delete') acts.push(actionBtn('git-compare', 'Compare with Mine', () => ops.compare(n.stream, f, { pinned: true })));
    if (fileActionable(f)) acts.push(actionBtn('cloud-download', 'Get', () => ops.getFiles(n.stream, [f], { reveal: () => revealStream(n.stream.id) })));
    return acts;
  }

  function streamMenu(n, x, y) {
    const s = n.stream;
    contextMenu(x, y, [
      { label: 'Get All', disabled: !(Number(s.down) > 0 || commitsActionable(s.commits)), onSelect: () => ops.getAll(s, { reveal: () => revealStream(s.id) }) },
      { label: 'Dismiss', onSelect: () => ops.dismiss(s) },
      undoable(n) ? { label: 'Undo Get', onSelect: () => ops.undoGet() } : null,
    ].filter(Boolean));
  }

  function streamFileMenu(n, x, y) {
    const f = n.file;
    const s = n.stream;
    const canCompare = f.state !== 'expired' && f.state !== 'outside';
    contextMenu(x, y, [
      { label: 'Compare with Mine', disabled: !canCompare, onSelect: () => ops.compare(s, f, { pinned: true }) },
      !f.binary && (f.state === 'merge' || f.state === 'conflict')
        ? { label: 'Compare Merge Preview', onSelect: () => ops.compare(s, f, { pinned: true, merged: true }) } : null,
      { label: 'Get', disabled: !fileActionable(f), onSelect: () => ops.getFiles(s, [f], { reveal: () => revealStream(s.id) }) },
      { label: 'Dismiss This File', onSelect: () => ops.dismiss(s, [f.path]) },
      undoable(n) ? { label: 'Undo Get', onSelect: () => ops.undoGet() } : null,
      'sep',
      { label: 'Copy Path', onSelect: () => copy(f.path) },
    ].filter(Boolean));
  }

  function streamCommitsMenu(n, x, y) {
    contextMenu(x, y, [
      { label: 'Get Commits', disabled: !commitsActionable(n.stream.commits), onSelect: () => ops.getCommits(n.stream) },
    ]);
  }

  /** Uploaded (cloud) / not uploaded (lock) decoration of a change row. */
  function syncDeco(n) {
    const sr = syncRepoOf(n.repo);
    if (!sr) return null;
    const key = normPath(n.c.path);
    const skipped = pathMap(sr.root, sr.skipped).get(key);
    if (skipped) {
      return h('span', { class: 'wbc-deco wbc-sync-deco lock', title: `not uploaded: ${sx.lib.skipText(skipped)}` }, cicon('lock', { size: 14 }));
    }
    const up = pathMap(sr.root, sr.uploaded).get(key);
    if (up && up.current) {
      const seen = Array.isArray(up.seenBy) ? up.seenBy.filter((x) => typeof x === 'string' && x) : [];
      const when = sx.lib.agoText(up.at);
      return h('span', {
        class: 'wbc-deco wbc-sync-deco cloud',
        title: `Uploaded${when ? ` ${when}` : ''}${seen.length ? ` · ${seen.join(', ')} ${seen.length === 1 ? 'has' : 'have'} it` : ''}`,
      }, cicon('cloud', { size: 14 }));
    }
    return null;
  }

  /** Upload state of a change row: {sr, uploaded, skipped} or null while Upload/Get is off. */
  function uploadInfo(n) {
    const sr = syncRepoOf(n.repo);
    if (!uploadable(sr)) return null;
    const key = normPath(n.c.path);
    return { sr, uploaded: pathMap(sr.root, sr.uploaded).get(key) || null, skipped: pathMap(sr.root, sr.skipped).get(key) || null };
  }

  function uploadFile(n) {
    if (wb.editors && typeof wb.editors.isDirty === 'function' && wb.editors.isDirty(n.c.path)) {
      notify('Save first: Upload sends the file as it is on disk.', 'info');
      return;
    }
    ops.upload({ paths: [n.c.path] });
  }

  async function uploadAnyway(n) {
    const ok = await confirm({
      message: `'${n.base}' looks like a secret (passwords, keys). It is encrypted on this computer before upload.`,
      primary: 'Upload anyway', type: 'warning',
    });
    if (ok) ops.upload({ paths: [n.c.path], force: [n.c.path] });
  }

  function upMenu(anchor) {
    const r = anchor.getBoundingClientRect();
    const repo = currentRepo();
    const sr = syncRepoOf(repo);
    const c = sr && sr.commits ? sr.commits : null;
    const count = c && Number(c.count) > 0 ? Number(c.count) : 0;
    const withCommits = count ? `Upload with ${count === 1 ? '1 Commit' : `${count} Commits`}` : 'Upload with Commits';
    contextMenu(r.left, r.bottom + 2, [
      { label: 'Upload All', onSelect: () => ops.upload({ all: true }) },
      c && c.ok
        ? { label: withCommits, onSelect: () => ops.upload({ all: true, commits: true }) }
        : { label: `${withCommits}${c && c.reason ? ` — ${c.reason}` : ''}`, disabled: true },
    ]);
  }
  upMain.addEventListener('click', () => ops.upload({ all: true }));
  upDrop.addEventListener('click', (e) => { e.stopPropagation(); upMenu(upSplit); });

  /** The id of the first stream row (the status bar item and "Show" reveal it). */
  function revealStream(id, { open = false } = {}) {
    const chain = []; // the stream row and the rows above it (a repository row when there are several)
    const first = (function find(list) {
      for (const n of list) {
        if (n.kind === 'stream' && (!id || n.stream.id === id)) { chain.push(n); return n; }
        if (n.children) { const f = find(n.children); if (f) { chain.push(n); return f; } }
      }
      return null;
    })(nodes);
    if (!first) return false;
    // Parents must be open for the row to exist; the stream itself too when asked (Get anyway).
    for (const n of chain.slice(open ? 0 : 1).reverse()) { try { tree.toggle(n, true); } catch { /* ignore */ } }
    try { tree.setFocus(first.id); } catch { /* the tree may not offer it */ }
    const row = tree.row(first.id);
    if (row && row.scrollIntoView) row.scrollIntoView({ block: 'nearest' });
    return true;
  }

  function bannerHidden() { return new Set(local.get(BANNER_KEY, []) || []); }

  /** Lines under the commit box, the branch banner and the Upload buttons. */
  function renderSync() {
    const r = currentRepo();
    const on = ops.syncOn() && !!(model.status && model.status.available) && !!r && !repoError(r);
    const s = sx.model ? sx.model.status : null;
    const set = on && ops.keySet();
    const sr = set ? ops.syncRepo(r.root) : null;
    const canUpload = !!(set && uploadable(sr));
    titleUpload.hidden = !canUpload;
    upSplit.hidden = !canUpload;
    upMain.disabled = !!(sx.model && sx.model.busy);
    // Only what needs action now (warnings) or is running: how to turn Upload/Get on, the server's
    // state and "no uploads" are in the "..." menu (syncMenuItems), never a standing hint above Changes.
    const lines = [];
    const line = (text, { tone = 'warn', action = null } = {}) => lines.push(h('div', { class: ['wbc-scm-sync-line', tone] }, text, action ? ' ' : null, action));
    const link = (label, fn) => h('button', { type: 'button', class: 'wbc-link', onClick: () => fn() }, label);
    if (on && sx.model) {
      if (sx.model.error && !s) line(`Upload/Get is not available: ${sx.model.error}`, { action: link('Retry', () => sx.model.refresh({ fetch: true })) });
      else if (s && s.key) {
        const k = s.key.state;
        if (k === 'locked') line('The sync key is locked: allow TermPocket in the keychain.', { action: link('Try again', () => sx.model.refresh({ fetch: true })) });
        else if (k === 'error') line('The sync key on this computer cannot be read: enter the sync code again in Welcome › Upload/Get.', { action: link('Open Welcome', ops.openWelcome) });
        else if (k === 'set') {
          const server = s.server || {};
          const st = sx.lib.serverText(server);
          if (st && (server.state === 'full' || server.state === 'revoked')) line(st);
          if (typeof server.warning === 'string' && server.warning) line(server.warning);
          for (const o of Array.isArray(server.otherKey) ? server.otherKey : []) {
            if (o && o.name) line(`Uploads from ${o.name} use a different sync key. Enter ${o.name}'s sync code here.`, { action: link('Open Welcome', ops.openWelcome) });
          }
          const b = s.busy && typeof s.busy === 'object' ? s.busy : null;
          const p = ops.pending;
          if (b && b.op === 'upload') line(p.upload ? 'Still uploading… (a slow connection)' : 'Uploading…', { tone: 'busy' });
          else if (b && b.op === 'get') line(p.apply ? 'Still getting…' : 'Getting…', { tone: 'busy' });
          else if (b && b.op === 'undo') line(p.undo ? 'Still undoing Get…' : 'Undoing Get…', { tone: 'busy' });
        }
      }
    }
    syncMsg.replaceChildren(...lines);
    syncMsg.hidden = !lines.length;
    renderBanner(set ? r : null, sr);
  }

  function renderBanner(r, sr) {
    const hidden = bannerHidden();
    const s = sr && Array.isArray(sr.streams)
      ? [...sr.streams].filter((x) => x && x.otherBranch && (Number(x.down) > 0 || commitsActionable(x.commits)) && !hidden.has(x.id)).sort((a, b) => (Number(b.at) || 0) - (Number(a.at) || 0))[0]
      : null;
    if (!s || !r) { banner.hidden = true; banner.replaceChildren(); return; }
    const name = ops.nameOf(s);
    const branch = String(s.branch || '');
    const btn = (label, fn, title) => h('button', { type: 'button', class: 'wbc-scm-banner-btn', title: title || null, onClick: () => fn() }, label);
    const close = actionBtn('close', 'Hide', () => {
      const ids = [...bannerHidden(), s.id].slice(-50);
      local.set(BANNER_KEY, ids);
      renderBanner(r, sr);
    });
    const safe = sx.lib.switchCommandOk(branch);
    banner.replaceChildren(
      h('span', { class: 'wbc-scm-banner-ico' }, cicon('warning', { size: 14 })),
      h('span', { class: 'wbc-scm-banner-text' }, `${name} uploaded on ${branch || 'another branch'}. You are on ${r.branch || 'a detached HEAD'}.`),
      h('span', { class: 'wbc-scm-banner-actions' },
        btn('Get anyway', () => {
          openStreams.add(`stream:${s.id}`);
          collapsedGroups.delete(`stream:${s.id}`);
          local.set('scmStreamsOpen', [...openStreams].slice(-20));
          rebuild();
          revealStream(s.id, { open: true });
        }),
        safe
          ? btn('Switch in Terminal', () => ops.switchInTerminal(branch, r.root), `Types git switch ${branch} in a new terminal (you press Enter)`)
          : btn('Copy Branch Name', () => copy(branch), branch),
        close));
    banner.hidden = false;
  }

  /** The text of a repository git refuses to read (Repo.error), else ''. */
  function repoError(r) {
    return r && typeof r.error === 'string' && r.error ? r.error : '';
  }

  function fileNode(r, c, kind) {
    const rel = relativeTo(c.path, [r.root]);
    const { dir, base } = splitDirBase(rel);
    return { id: `f:${kind}:${c.path}`, kind: 'file', group: kind, c, repo: r, rel, dir, base };
  }

  /** The repository commits go to: the one of the active editor, else the first. */
  function currentRepo() {
    let a = null;
    try { a = wb.editors && wb.editors.active ? wb.editors.active() : null; } catch { a = null; }
    return a && a.path ? model.repoFor(a.path) : model.repos[0] || null;
  }

  function renderTop() {
    const r = currentRepo();
    const show = !!(model.status && model.status.available && r && !repoError(r));
    // Read-only Git: no commit box; "..." keeps Refresh and Collapse All.
    top.hidden = !show || RO;
    titleActions.hidden = !show;
    renderPublish(show && !RO ? r : null);
    if (!show || RO) return;
    const branch = r.branch || (r.commit ? r.commit.slice(0, 8) : '');
    input.placeholder = `Message (Ctrl+Enter to commit on "${branch || 'HEAD'}")`;
    if (!drafts.has(r.root) && r.message && !input.value) { input.value = r.message; autoGrow(); }
    const changes = Array.isArray(r.changes) ? r.changes : [];
    commitBtn.title = changes.some((c) => c.staged) ? 'Commit Changes' : 'Commit Changes (stages all tracked changes first)';
    commitBtn.disabled = busy > 0 || !changes.length;
    commitDrop.disabled = busy > 0 || !(changes.length || canAmend(r));
  }

  /** Commit (Amend) is offered: the PC's services know it (they have git.log) and there is a commit. */
  const canAmend = (r) => !isVsc(wb) && !RO && graph.supported === true && !!(r && r.commit);
  /** Fetch / Pull / Push / Sync are offered (the same services). */
  const canNet = () => !isVsc(wb) && !RO && graph.supported === true;

  /** "This branch is not on GitHub yet." under the commit box: a branch with commits and no upstream. */
  function renderPublish(r) {
    const hidden = new Set(local.get(PUBLISH_HIDDEN_KEY, []) || []);
    const on = !!r && canPublish(wb) && !r.detached && !!r.branch && !!r.commit
      && r.ahead == null && r.behind == null && !r.upstream && !hidden.has(r.root);
    if (!on) { pubMsg.hidden = true; pubMsg.replaceChildren(); return; }
    const link = (label, fn, title) => h('button', { type: 'button', class: 'wbc-link', title: title || null, onClick: () => fn() }, label);
    pubMsg.replaceChildren(h('div', { class: 'wbc-scm-sync-line dim' },
      'This branch is not on GitHub yet. ',
      link('Publish to GitHub…', () => publishRepo(wb, r.root), 'Create the repository on GitHub and push this branch'),
      ' · ',
      link('Hide', () => {
        local.set(PUBLISH_HIDDEN_KEY, [...hidden, r.root].slice(-50));
        renderPublish(r);
      }, 'Do not show this line for this repository')));
    pubMsg.hidden = false;
  }

  function renderMessage() {
    const vsc = isVsc(wb);
    let text = '';
    let retry = false;
    let init = false;
    if (!wb.windowId) text = vsc ? 'No VS Code window is selected.' : 'Open a folder to use Source Control.';
    else if (model.error) { text = `Source Control is not available: ${model.error} `; retry = true; }
    else if (!model.status) { text = model.loading ? '' : 'Source Control has not loaded yet. '; retry = !model.loading; }
    else if (!model.status.available) {
      text = vsc ? `Git is not available in this VS Code window${model.status.reason ? `: ${model.status.reason}` : '.'}`
        : String(model.status.reason || 'Git is not available.'); // the services' reason, verbatim
    } else if (!model.repos.length) {
      text = 'The folder currently open doesn\'t have a Git repository.';
      init = !vsc && !RO && wb.can('git');
    }
    msg.hidden = !text;
    // Every state ends in data, a message, or an error with Retry (never an endless blank / spinner).
    msg.replaceChildren(text,
      retry ? h('button', { type: 'button', class: 'wbc-link', onClick: () => model.refresh() }, 'Retry') : '',
      init ? h('div', { class: 'wbc-scm-init' }, initBtn) : '');
    initBtn.disabled = initializing;
  }

  let initializing = false;
  const initBtn = h('button', { type: 'button', class: 'wbc-button', title: 'Initialize Repository' }, cicon('add', { size: 16 }), h('span', 'Initialize Repository'));
  initBtn.addEventListener('click', async () => {
    if (initializing) return;
    initializing = true;
    initBtn.disabled = true;
    try {
      await model.init();
    } catch (err) {
      reportError(err, 'Git: could not initialize the repository');
      model.refreshSoon();
    } finally {
      initializing = false;
      initBtn.disabled = false;
      if (visible) rebuild();
    }
  });

  /* --------------------------------------------------------- actions */

  function fileActions(n) {
    const acts = [actionBtn('goToFile', 'Open File', () => openFile(n))];
    if (RO) return acts;
    if (n.group === 'index') acts.push(actionBtn('remove', 'Unstage Changes', () => unstage([n])));
    else {
      acts.push(actionBtn('discard', 'Discard Changes', () => discard([n])));
      acts.push(actionBtn('add', 'Stage Changes', () => stage([n])));
    }
    // Upload (M4): work / index rows, not merge rows, not files Upload skips.
    const up = n.group === 'merge' ? null : uploadInfo(n);
    if (up && !up.skipped) {
      const dirty = !!(wb.editors && typeof wb.editors.isDirty === 'function' && wb.editors.isDirty(n.c.path));
      const label = n.c.status === 'D' ? 'Upload (delete)' : 'Upload';
      acts.push(actionBtn('cloud-upload', dirty ? 'Save first: Upload sends the file as it is on disk' : label, () => uploadFile(n)));
    }
    return acts;
  }

  function groupActions(g) {
    if (RO) return [];
    if (g.group === 'index') return [actionBtn('remove', 'Unstage All Changes', () => unstage(g.children))];
    if (g.group === 'merge') return [actionBtn('add', 'Stage All Merge Changes', () => stage(g.children))];
    const acts = [
      actionBtn('discard', 'Discard All Changes', () => discard(g.children)),
      actionBtn('add', 'Stage All Changes', () => stage(g.children)),
    ];
    if (uploadable(syncRepoOf(g.repo))) acts.push(actionBtn('cloud-upload', 'Upload All', () => ops.upload({ all: true })));
    return acts;
  }

  function openChange(n, pinned) {
    const c = n.c;
    try {
      // A side that does not exist (deleted file, untracked file not in the index) shows empty:
      // git.show answers exists:false and the shell's diff editor renders it as an empty model.
      // Like VS Code: working-tree changes diff against the index ('~'), staged ones against HEAD.
      const o = { preview: !pinned, diffWith: c.staged ? 'HEAD' : '~' };
      const r = wb.editors.open(c.path, o);
      if (r && typeof r.catch === 'function') r.catch((err) => reportError(err, `Could not open ${n.base}`));
    } catch (err) { reportError(err, `Could not open ${n.base}`); }
  }

  function openFile(n) {
    if (n.c.status === 'D' && !n.c.staged) { notify(`${n.base} was deleted.`, 'warning'); return; }
    try {
      const r = wb.editors.open(n.c.path, { preview: false });
      if (r && typeof r.catch === 'function') r.catch((err) => reportError(err, `Could not open ${n.base}`));
    } catch (err) { reportError(err, `Could not open ${n.base}`); }
  }

  async function runOp(label, fn) {
    busy++;
    renderTop();
    try {
      return await fn();
    } catch (err) {
      reportError(err, label);
      return undefined;
    } finally {
      busy--;
      renderTop();
      model.refreshSoon();
    }
  }

  async function stage(list) {
    if (RO) return undefined;
    const paths = list.map((n) => n.c.path);
    if (!paths.length) return undefined;
    // Staging a conflicted file marks the conflict resolved (VS Code asks first as well).
    const conflicted = list.filter((n) => n.c.conflict);
    if (conflicted.length && !(await confirm({
      message: conflicted.length === 1
        ? `Are you sure you want to stage ${conflicted[0].base} with merge conflicts?`
        : `Are you sure you want to stage ${conflicted.length} files with merge conflicts?`,
      detail: 'Staging marks the conflicts as resolved. Check that no conflict markers are left in the file.',
      primary: 'Stage', type: 'warning',
    }))) return undefined;
    return runOp('Git: could not stage', () => callT(wb, 'git.stage', { paths }, opTimeout(wb)));
  }

  function unstage(list) {
    if (RO) return undefined;
    const paths = list.map((n) => n.c.path);
    if (!paths.length) return undefined;
    return runOp('Git: could not unstage', () => callT(wb, 'git.unstage', { paths }, opTimeout(wb)));
  }

  async function discard(list) {
    if (RO) return;
    const files = list.filter((n) => n.kind === 'file' && n.group !== 'index');
    if (!files.length) return;
    const untracked = files.filter((n) => n.c.status === 'U');
    const tracked = files.filter((n) => n.c.status !== 'U');
    let message;
    let detail = 'This is IRREVERSIBLE!';
    let primary;
    if (files.length === 1) {
      const n = files[0];
      if (n.c.status === 'U') {
        message = `Are you sure you want to DELETE the following untracked file: '${n.base}'?`;
        detail = `This is IRREVERSIBLE!\nThis file will be moved to the ${trashName(n.c.path)} when possible.`;
        primary = 'Delete File';
      } else {
        message = `Are you sure you want to discard changes in '${n.base}'?`;
        detail = 'This is IRREVERSIBLE!\nYour current working set will be FOREVER LOST if you proceed.';
        primary = 'Discard File';
      }
    } else {
      const parts = [];
      if (tracked.length) parts.push(`discard changes in ${tracked.length} file${tracked.length === 1 ? '' : 's'}`);
      if (untracked.length) parts.push(`DELETE ${untracked.length} untracked file${untracked.length === 1 ? '' : 's'}`);
      message = `Are you sure you want to ${parts.join(' and ')}?`;
      primary = untracked.length ? 'Discard All' : `Discard ${files.length} Files`;
    }
    if (!(await confirm({ message, detail, primary, type: 'warning' }))) return;
    const r = await runOp('Git: could not discard changes', async () => {
      try {
        return await callT(wb, 'git.discard', { paths: files.map((n) => n.c.path) }, opTimeout(wb));
      } catch (err) {
        // Untracked files go to the trash only: never offer a permanent delete here, just say why.
        if (err && err.code === 'E_TRASH') {
          const reason = trashReason(err.message);
          const bin = trashName(files[0].c.path);
          throw new Error(`untracked files could not be moved to the ${bin}${reason ? `: ${reason}` : ''}; they were not deleted.`);
        }
        throw err;
      }
    });
    if (r && Array.isArray(r.skipped) && r.skipped.length) {
      notify(`${r.skipped.length} file${r.skipped.length === 1 ? ' has' : 's have'} only staged changes and ${r.skipped.length === 1 ? 'was' : 'were'} not discarded: unstage first.`, 'warning');
    }
  }

  /**
   * Commit the message: staged changes (else, after asking, all tracked ones). `all` commits the
   * tracked changes, `amend` rewrites the last commit, `stageAll` stages every change (new files too)
   * first, `then` ('push' | 'sync') runs after a commit that worked.
   */
  async function commit({ all: forceAll = false, amend = false, stageAll = false, then = null } = {}) {
    const r = currentRepo();
    if (!r || busy) return;
    if (RO) { notify(SRV_SCM_TEXT, 'info'); return; }
    const message = input.value.trim();
    if (!message) {
      notify('Please provide a commit message.', 'warning');
      input.focus();
      return;
    }
    const changes = Array.isArray(r.changes) ? r.changes : [];
    let all = forceAll;
    if (stageAll) {
      const work = nodesOf('work');
      if (!work.length && !changes.some((c) => c.staged)) { notify('There are no changes to commit.', 'info'); return; }
      if (work.length && (await stage(work)) === undefined) return;
    } else if (!all && !amend && !changes.some((c) => c.staged)) {
      if (!changes.some((c) => c.status !== 'U')) {
        notify('There are no changes to commit: stage the new (untracked) files first.', 'warning');
        return;
      }
      const ok = await confirm({
        message: 'There are no staged changes to commit.',
        detail: 'Would you like to stage all your changes and commit them directly?',
        primary: 'Yes',
        type: 'info',
      });
      if (!ok) return;
      all = true;
    }
    const p = { message, all };
    if (amend) p.amend = true;
    if (model.repos.length > 1) p.root = r.root;
    const res = await runOp(amend ? 'Git: amend failed' : 'Git: commit failed', () => callT(wb, 'git.commit', p, COMMIT_TIMEOUT_MS));
    // The answer can come after git.changed already refreshed the view (VS Code runs its post-commit
    // work first): clear only the message that was committed, never one typed since.
    if (res && input.value.trim() === message) {
      input.value = '';
      drafts.delete(r.root);
      autoGrow();
    }
    if (res) loadGraph({ force: true });
    if (res && then && NET[then]) await net(then);
  }

  /** The Commit button's ▾ menu. */
  function commitMenu(anchor) {
    const rect = anchor.getBoundingClientRect();
    const r = currentRepo();
    const changes = r && Array.isArray(r.changes) ? r.changes : [];
    const any = changes.length > 0;
    const items = [
      { label: 'Commit', disabled: !any, onSelect: () => commit() },
      canAmend(r) ? { label: 'Commit (Amend)', onSelect: () => commit({ amend: true }) } : null,
    ];
    if (canNet()) {
      items.push('sep',
        { label: 'Commit & Push', disabled: !any, onSelect: () => commit({ then: 'push' }) },
        { label: 'Commit & Sync', disabled: !any, onSelect: () => commit({ then: 'sync' }) });
    }
    items.push('sep',
      { label: 'Stage All & Commit', disabled: !any, onSelect: () => commit({ stageAll: true }) },
      { label: 'Commit All Tracked', disabled: !changes.some((c) => c.status !== 'U'), onSelect: () => commit({ all: true }) });
    contextMenu(rect.left, rect.bottom + 2, items.filter(Boolean));
  }

  /* --------------------------------------------------------- Graph */

  /** The reference filter of a repository: 'auto' | 'all' | [full ref names]. */
  function filterFor(root) {
    const v = root && Object.hasOwn(graphFilters, root) ? graphFilters[root] : graphFilters['*'];
    return normalizeFilter(v);
  }
  function setFilter(root, filter) {
    if (!root) return;
    const v = normalizeFilter(filter);
    delete graphFilters[root];
    if (v !== 'auto' || graphFilters['*']) graphFilters[root] = v;
    // Keep the 40 repositories changed last.
    const keys = Object.keys(graphFilters).filter((k) => k !== '*');
    for (const k of keys.slice(0, Math.max(0, keys.length - 40))) delete graphFilters[k];
    local.set('scmGraphFilters', graphFilters);
  }

  /** What the Graph shows for a repository: reloaded when it changes (a commit, a fetch, a switch). */
  const graphKey = (r) => (r ? [r.root, r.commit, r.branch, r.upstream, r.ahead, r.behind, JSON.stringify(filterFor(r.root))].join('\n') : '');

  /** git.log of the current repository → graph.*; `more`: the next page. */
  async function loadGraph({ force = false, more = false } = {}) {
    const r = currentRepo();
    const usable = !isVsc(wb) && !RO && graph.supported !== false && !!(model.status && model.status.available && r && !repoError(r));
    if (!usable) {
      graph.seq++;
      graph.commits = [];
      graph.key = '';
      graph.loading = false;
      renderGraph();
      return;
    }
    const key = graphKey(r);
    if (!force && !more && key === graph.key) return;
    if (more && (!graph.more || graph.loading)) return;
    // Collapsed: loaded when the section opens (but asked once, to know whether the PC has git.log).
    if (!graphOpen && !more && graph.supported !== null) { graph.key = ''; renderGraph(); return; }
    const my = ++graph.seq;
    graph.loading = true;
    graph.key = key;
    renderGraphMsg();
    const filter = filterFor(r.root);
    const p = { limit: GRAPH_PAGE };
    if (filter === 'all') p.all = true;
    else if (Array.isArray(filter)) p.refs = filter;
    if (model.repos.length > 1) p.root = r.root;
    if (more) p.skip = graph.commits.filter((c) => c && c.hash).length;
    try {
      const res = await callT(wb, 'git.log', p, GRAPH_TIMEOUT_MS);
      if (my !== graph.seq) return;
      graph.supported = true;
      const list = res && Array.isArray(res.commits) ? res.commits.filter((c) => c && typeof c.hash === 'string' && c.hash) : [];
      if (more) {
        const seen = new Set(graph.commits.map((c) => c.hash));
        graph.commits = [...graph.commits, ...list.filter((c) => !seen.has(c.hash))];
      } else graph.commits = list;
      graph.more = !!(res && res.more);
      readRefs(res, filter);
      // Chosen refs that are gone: git.log fell back to Auto, and so does the stored filter.
      if (Array.isArray(filter) && graph.filter === 'auto') {
        setFilter(r.root, 'auto');
        graph.key = graphKey(r);
      }
      graph.error = '';
    } catch (err) {
      if (my !== graph.seq) return;
      if (unknownMethod(err)) graph.supported = false;
      else { graph.error = errText(err); graph.key = ''; }
    }
    graph.loading = false;
    renderGraph();
    renderTop();
  }

  const isRef = (x) => !!(x && typeof x === 'object' && typeof x.id === 'string' && x.id && typeof x.revision === 'string');
  /** The refs of a git.log answer (an older PC answers only head / branch / upstream). */
  function readRefs(res, asked) {
    const str = (v) => (typeof v === 'string' && v ? v : null);
    graph.head = str(res && res.head);
    graph.branch = str(res && res.branch);
    graph.upstream = str(res && res.upstream);
    graph.mergeBase = str(res && res.mergeBase);
    graph.filter = normalizeFilter(res && res.filter);
    if (res && isRef(res.headRef)) {
      graph.headRef = res.headRef;
      graph.upstreamRef = isRef(res.upstreamRef) ? res.upstreamRef : null;
      graph.baseRef = isRef(res.baseRef) ? res.baseRef : null;
      graph.filterRefs = Array.isArray(res.refs) ? res.refs.filter(isRef) : [];
      return;
    }
    // Older PC: HEAD's branch, its upstream at the commit that carries it, no base / merge base.
    graph.headRef = graph.head ? { id: graph.branch ? `refs/heads/${graph.branch}` : graph.head, name: graph.branch || graph.head, revision: graph.head } : null;
    const upCommit = graph.upstream
      ? graph.commits.find((c) => Array.isArray(c.refs) && c.refs.some((x) => x && x.kind === 'remote' && x.name === graph.upstream))
      : null;
    graph.upstreamRef = upCommit ? { id: `refs/remotes/${graph.upstream}`, name: graph.upstream, revision: upCommit.hash } : null;
    graph.baseRef = null;
    graph.filterRefs = [graph.headRef, graph.upstreamRef].filter(Boolean);
    graph.filter = asked === 'all' ? 'all' : 'auto';
  }

  const graphTree = createTree({
    label: 'Graph',
    roots: () => graphNodes,
    rowClass: (n) => (n.kind === 'more' ? 'scm-commit-more'
      : n.kind === 'commit-file' ? 'scm-commit-change scm-commit-file'
        : n.kind === 'changes-msg' ? 'scm-commit-change scm-commit-msg'
          : ['scm-commit', n.vm.kind === 'HEAD' && 'is-head', n.kind === 'changes' && 'scm-commit-virtual']),
    renderRow: (n, row) => {
      if (n.kind === 'commit-file') {
        // VS Code's history item change: the lanes go on beside it, then the file as in Changes.
        const f = n.f;
        const cls = `git-${f.status}`;
        const title = CHANGE_TITLES[f.status] || f.status;
        row.title = `${f.oldRel ? `${f.oldRel} → ` : ''}${f.rel} • ${title}`;
        row.append(
          graphSvg(placeholderShapes(n.columns), ['lanes']),
          fileIcon(wb, f.base),
          h('span', { class: ['wbc-label', cls] }, f.base),
          f.dir ? h('span', { class: 'wbc-desc' }, f.dir) : null,
          h('span', { class: 'wbc-row-end' }, h('span', { class: ['wbc-deco', cls], title }, f.status)));
        return;
      }
      if (n.kind === 'changes-msg') {
        row.title = n.error ? `${n.text} (click to try again)` : n.text;
        row.append(
          graphSvg(placeholderShapes(n.columns), ['lanes']),
          n.error ? cicon('warning') : null,
          h('span', { class: ['wbc-label', 'wbc-scm-change-msg', n.error && 'error'] }, n.text));
        return;
      }
      if (n.kind === 'more') {
        row.title = 'Load More Commits';
        row.append(graphSvg(placeholderShapes(n.columns), ['placeholder']),
          h('span', { class: 'wbc-label wbc-scm-more' }, graph.loading ? 'Loading…' : 'Load More…'));
        return;
      }
      const vm = n.vm;
      const item = vm.historyItem;
      const current = vm.kind === 'HEAD';
      if (n.kind === 'changes') {
        const ref = vm.kind === 'incoming-changes' ? graph.upstreamRef : graph.headRef;
        row.title = `${item.subject}${ref ? ` (${ref.name})` : ''}`;
      } else row.title = commitTooltip(item.commit);
      const kindClass = current ? 'current' : vm.kind === 'incoming-changes' ? 'incoming-changes' : vm.kind === 'outgoing-changes' ? 'outgoing-changes' : '';
      row.append(
        graphSvg(graphShapes(vm), ['graph', kindClass]),
        h('span', { class: ['wbc-scm-item-label', current && 'history-item-current'] },
          h('span', { class: 'wbc-label wbc-scm-subject' }, item.subject),
          item.author ? h('span', { class: 'wbc-scm-author' }, item.author) : null),
        refBadges(item.references));
    },
    onOpen: (n, { pinned }) => {
      if (n.kind === 'more') loadGraph({ more: true });
      else if (n.kind === 'commit-file') openCommitChange(n, pinned);
      else if (n.kind === 'changes-msg' && n.error && n.owner) loadChanges(n.owner);
    },
    // Expanded: its files, asked once (an error is asked again on the next expansion).
    onToggle: (n, open) => { if (open && n.query) loadChanges(n, { render: false }); },
    onContext: (n, e) => { if (n.kind === 'commit') commitRowMenu(n.vm.historyItem.commit, e.clientX, e.clientY); },
  });
  graphScroller.append(graphTree.el);

  /* The files of a history item (git.commitChanges): `${root}\n${query.key}` → {state: 'loading' |
     'ready' | 'error', files, truncated, error}, the last CHANGES_KEEP. */
  const changesCache = new Map();
  const changesKeyOf = (n) => `${n.root}\n${n.query.key}`;

  /** The child rows of an expandable Graph row: "Loading…", its error, "No changes" or its files. */
  function changesChildren(n) {
    const e = changesCache.get(changesKeyOf(n));
    const columns = n.vm.outputSwimlanes;
    const msg = (key, text, error = false) => ({ id: `${n.id}\n:${key}`, kind: 'changes-msg', text, error, columns, owner: n });
    // "Loading…", the error and "No changes" share one id: the keyboard focus stays on it (a retry).
    if (!e || e.state === 'loading') return [msg('msg', 'Loading…')];
    if (e.state === 'error') return [msg('msg', e.error, true)];
    if (!e.files.length) return [msg('msg', 'No changes')];
    const kids = e.files.map((f) => ({ id: `${n.id}\n${f.path}`, kind: 'commit-file', f, q: n.query, columns }));
    if (e.truncated) kids.push(msg('more', `Only the first ${e.files.length} files are shown.`));
    return kids;
  }

  /** New child rows for the Graph rows of `key` → whether one is shown. */
  function updateChanges(key) {
    let hit = false;
    for (const g of graphNodes) {
      if (g.query && changesKeyOf(g) === key) { g.children = changesChildren(g); hit = true; }
    }
    return hit;
  }

  /** git.commitChanges for a Graph row, unless it is known or on its way; `render:false` inside a toggle. */
  async function loadChanges(n, { render = true } = {}) {
    const key = changesKeyOf(n);
    const cur = changesCache.get(key);
    if (cur && cur.state !== 'error') {
      // Used again: the last to go when the cache is full.
      changesCache.delete(key);
      changesCache.set(key, cur);
      return;
    }
    const e = { state: 'loading', files: [], truncated: false, error: '' };
    changesCache.delete(key);
    changesCache.set(key, e);
    while (changesCache.size > CHANGES_KEEP) changesCache.delete(changesCache.keys().next().value);
    if (updateChanges(key) && render) graphTree.render();
    const p = { hash: n.query.hash };
    if (n.query.base) p.base = n.query.base;
    if (n.multi) p.root = n.root;
    try {
      const res = await callT(wb, 'git.commitChanges', p, GRAPH_TIMEOUT_MS);
      e.files = changedFiles(res);
      e.truncated = !!(res && res.truncated);
      e.state = 'ready';
    } catch (err) {
      e.state = 'error';
      e.error = unknownMethod(err)
        ? 'The files of a commit need a newer TermPocket on this PC.'
        : `The changes could not be read: ${errText(err)}`;
    }
    if (changesCache.get(key) !== e || !updateChanges(key)) return;
    // The keyboard focus on "Loading…" moves to the first file (else it is lost and ↓ goes to the top).
    const msgId = `${n.id}\n:msg`;
    const onMsg = graphTree.focusedId === msgId;
    graphTree.render();
    if (onMsg && !graphTree.row(msgId)) {
      const g = graphNodes.find((x) => x.id === n.id);
      const first = g && Array.isArray(g.children) ? g.children[0] : null;
      if (first && graphTree.row(first.id)) graphTree.setFocus(first.id, { reveal: false });
    }
  }

  /** A history item's file: its diff "<file> (<hash>^ ↔ <hash>)", both sides read-only. */
  function openCommitChange(n, pinned) {
    const { f, q } = n;
    try {
      const r = wb.editors.open(f.path, { diffWith: rangeRef(q.left, q.right, f.oldPath), preview: !pinned });
      if (r && typeof r.catch === 'function') r.catch((err) => reportError(err, `Could not open ${f.base}`));
    } catch (err) { reportError(err, `Could not open ${f.base}`); }
  }
  graphScroller.addEventListener('scroll', () => {
    // Near the end: the next page (VS Code's scm.graph.pageOnScroll).
    if (graph.more && !graph.loading && graphScroller.scrollTop + graphScroller.clientHeight > graphScroller.scrollHeight - 3 * SWIMLANE_HEIGHT) {
      loadGraph({ more: true });
    }
  }, { passive: true });

  /** The labels of a row (VS Code: the first coloured ref with its name, the others as icons). */
  function refBadges(references) {
    const badges = badgesOf(references);
    if (!badges.length) return null;
    return h('span', { class: 'wbc-scm-refs' }, ...badges.map((b) => {
      const bg = b.color ? laneColor(b.color) : DEFAULT_LABEL_BACKGROUND;
      const fg = b.color ? LABEL_FOREGROUND : DEFAULT_LABEL_FOREGROUND;
      return h('span', { class: 'wbc-scm-ref', title: b.names.join(', '), style: { color: fg, backgroundColor: bg } },
        b.count > 1 ? h('span', { class: 'wbc-scm-ref-count' }, String(b.count)) : null,
        cicon(b.icon, { size: b.icon === 'git-branch' ? 12 : 16, cls: `wbc-scm-ref-icon ${b.icon}` }),
        b.description ? h('span', { class: 'wbc-scm-ref-name' }, b.name) : null);
    }));
  }

  /** A row's graph (graphShapes / placeholderShapes) as SVG: 1 px lines, VS Code's circles. */
  function graphSvg(shape, classes) {
    const svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('class', ['wbc-scm-graph-svg', ...classes].filter(Boolean).join(' '));
    svg.setAttribute('width', String(shape.width));
    svg.setAttribute('height', String(shape.height));
    svg.setAttribute('aria-hidden', 'true');
    const el = (tag, attrs, style) => {
      const node = document.createElementNS(SVG_NS, tag);
      for (const [k, v] of Object.entries(attrs)) node.setAttribute(k, String(v));
      if (style) Object.assign(node.style, style);
      svg.append(node);
      return node;
    };
    for (const p of shape.paths) {
      el('path', { d: p.d, fill: 'none', 'stroke-width': '1px', 'stroke-linecap': 'round' }, { stroke: laneColor(p.color) });
    }
    for (const c of shape.circles || []) {
      const style = { strokeWidth: `${c.strokeWidth}px` };
      if (c.fill) style.fill = laneColor(c.fill);
      if (c.stroke) style.stroke = laneColor(c.stroke);
      if (c.dash) style.strokeDasharray = c.dash;
      el('circle', { cx: c.cx, cy: c.cy, r: c.r }, style);
    }
    return svg;
  }

  function renderGraphMsg() {
    let text = '';
    let retry = false;
    if (graph.error) { text = `The history could not be read: ${graph.error} `; retry = true; } else if (!graph.loading && !graph.commits.length) text = 'No commits yet.';
    graphMsg.hidden = !text;
    graphMsg.replaceChildren(text, retry ? h('button', { type: 'button', class: 'wbc-link', onClick: () => loadGraph({ force: true }) }, 'Retry') : '');
    graphPane.classList.toggle('loading', graph.loading || !!netBusy);
  }

  /** The current ref is one of the filter's refs ("Go to Current History Item" is enabled). */
  const headInFilter = () => !!graph.headRef && (graph.filter === 'all' || graph.filterRefs.some((x) => x.id === graph.headRef.id));

  function renderGraph() {
    const r = currentRepo();
    const show = !isVsc(wb) && !RO && graph.supported !== false && !!(model.status && model.status.available && r && !repoError(r));
    if (graphPane.hidden === show) { graphPane.hidden = !show; applyLayout(); }
    const filter = r ? filterFor(r.root) : 'auto';
    const names = Array.isArray(filter)
      ? filter.map((id) => (graph.filterRefs.find((x) => x.id === id) || {}).name || shortRefName(id))
      : [graph.headRef, graph.upstreamRef, graph.baseRef].filter(Boolean).map((x) => x.name);
    const ft = filterText(filter, names);
    filterLabelEl.textContent = ft.label;
    filterBtn.title = ft.title;
    revealBtn.disabled = !headInFilter();
    const publish = canNet() && !!graph.branch && !graph.upstream;
    netBtns.push.hidden = publish;
    netBtns.publish.hidden = !publish;
    for (const [op, b] of Object.entries(netBtns)) {
      b.disabled = !!netBusy || graph.supported !== true;
      const busyOp = op === 'publish' ? 'push' : op;
      b.classList.toggle('busy', netBusy === busyOp || (netBusy === 'sync' && (busyOp === 'pull' || busyOp === 'push')));
    }
    // The colour map: current / upstream / base, then the filter's other refs ("All": every ref).
    const refs = graph.filter === 'all'
      ? graph.commits.flatMap((c) => historyItemOf(c).references)
      : graph.filterRefs;
    const colorMap = graphColorMap({ currentRef: graph.headRef, remoteRef: graph.upstreamRef, baseRef: graph.baseRef, refs });
    const inFilter = (ref) => !!ref && (graph.filter === 'all' || graph.filterRefs.some((x) => x.id === ref.id));
    graph.viewModels = toViewModels(graph.commits.map(historyItemOf), {
      colorMap,
      currentRef: graph.headRef,
      remoteRef: graph.upstreamRef,
      baseRef: graph.baseRef,
      addIncoming: inFilter(graph.upstreamRef),
      addOutgoing: inFilter(graph.headRef),
      mergeBase: graph.mergeBase,
    });
    // Each commit (and Incoming / Outgoing Changes) is collapsible: its files are its children.
    const ends = { mergeBase: graph.mergeBase, upstream: graph.upstreamRef && graph.upstreamRef.revision, head: graph.head };
    graphNodes = graph.viewModels.map((vm) => {
      const virtual = vm.kind === 'incoming-changes' || vm.kind === 'outgoing-changes';
      const n = { id: virtual ? vm.historyItem.id : `c:${vm.historyItem.id}`, kind: virtual ? 'changes' : 'commit', vm, expanded: false };
      const query = r ? changesQuery(vm, ends) : null;
      if (query) {
        Object.assign(n, { query, root: r.root, multi: model.repos.length > 1 });
        n.children = changesChildren(n);
      }
      return n;
    });
    if (graph.more) {
      const last = graph.viewModels[graph.viewModels.length - 1];
      graphNodes.push({ id: 'more', kind: 'more', columns: last ? last.outputSwimlanes : [] });
    }
    // Rows still expanded after a reload (or Incoming / Outgoing Changes with new ends): their files.
    for (const n of graphNodes) {
      if (n.query && graphTree.isExpanded(n) && !changesCache.has(changesKeyOf(n))) loadChanges(n, { render: false });
    }
    graphTree.render();
    renderGraphMsg();
  }

  /** Go to Current History Item: HEAD's row. */
  function revealHead() {
    if (!graph.head || !headInFilter()) return;
    const id = `c:${graph.head}`;
    if (!graphTree.row(id)) { notify('The current commit is not in the loaded history.', 'info'); return; }
    graphTree.setFocus(id);
    graphTree.focus();
  }

  /**
   * History Item Reference Picker (VS Code's HistoryItemRefPicker): All, Auto, then the branches,
   * remote branches and tags (git.refs) to pick one or more of. Saved per repository.
   */
  async function pickHistoryItemRefs() {
    const r = currentRepo();
    if (!r || isVsc(wb)) return;
    const filter = filterFor(r.root);
    const allItem = { id: 'all', label: 'All', description: 'All history item references' };
    const autoItem = { id: 'auto', label: 'Auto', description: 'Current history item reference(s)' };
    let refs = [];
    if (graph.refsSupported !== false) {
      try {
        const p = model.repos.length > 1 ? { root: r.root } : {};
        const res = await callT(wb, 'git.refs', p, GRAPH_TIMEOUT_MS);
        graph.refsSupported = true;
        refs = res && Array.isArray(res.refs) ? res.refs.filter((x) => x && typeof x.id === 'string' && x.id) : [];
      } catch (err) {
        if (unknownMethod(err)) graph.refsSupported = false;
        else { reportError(err, 'Git: the references could not be read'); return; }
      }
    }
    const CATEGORY = { branch: 'branches', remote: 'remote branches', tag: 'tags' };
    const ICON = { branch: 'git-branch', remote: 'cloud', tag: 'tag' };
    const refItems = refs.map((x) => ({
      id: x.id, label: String(x.name || shortRefName(x.id)), icon: cicon(ICON[x.kind] || 'git-branch'), ref: x, category: CATEGORY[x.kind] || 'branches',
    }));
    const chosen = Array.isArray(filter) ? new Set(filter) : new Set();
    allItem.picked = filter === 'all';
    autoItem.picked = filter === 'auto';
    const picked = refItems.filter((it) => chosen.has(it.id));
    for (const it of picked) it.picked = true;
    const rest = refItems.filter((it) => !chosen.has(it.id));
    // The chosen refs come right after All and Auto, then the others by category.
    const items = [allItem, autoItem];
    if (picked.length) items.push({ type: 'separator', label: '' }, ...picked);
    let cat = null;
    for (const it of rest) {
      if (it.category !== cat) { cat = it.category; items.push({ type: 'separator', label: cat }); }
      items.push(it);
    }
    const result = await quickPickMany(items, {
      placeholder: 'Select one/more history item references to view, type to filter',
      // All / Auto exclude the rest; picking a ref drops them.
      onSelectionChange: (added, selected) => {
        if (added.length && (added[0] === allItem || added[0] === autoItem)) return [added[0]];
        return selected.filter((it) => it !== allItem && it !== autoItem);
      },
    });
    if (!result || !result.length) return;
    let next;
    if (result.length === 1 && result[0] === allItem) next = 'all';
    else if (result.length === 1 && result[0] === autoItem) next = 'auto';
    else next = result.filter((it) => it.ref).map((it) => it.id);
    setFilter(r.root, next);
    loadGraph({ force: true });
  }

  function netItems() {
    if (!canNet()) return [];
    const off = !!netBusy;
    return [
      { label: 'Pull', disabled: off, onSelect: () => net('pull') },
      { label: 'Push', disabled: off, onSelect: () => net('push') },
      { label: 'Sync', disabled: off, onSelect: () => net('sync') },
      { label: 'Fetch', disabled: off, onSelect: () => net('fetch') },
    ];
  }

  function graphMenu(anchor) {
    const rect = anchor.getBoundingClientRect();
    contextMenu(rect.left, rect.bottom + 2, [
      { label: 'History Item Reference Picker…', onSelect: () => pickHistoryItemRefs() },
      'sep',
      ...netItems(),
      'sep',
      { label: 'Refresh', onSelect: () => loadGraph({ force: true }) },
    ]);
  }

  function commitRowMenu(c, x, y) {
    contextMenu(x, y, [
      { label: 'Copy Commit ID', onSelect: () => copy(c.hash) },
      { label: 'Copy Commit Message', onSelect: () => copy(String(c.subject || '')) },
    ]);
  }

  /** Fetch / Pull / Push / Sync of the current repository (one at a time). */
  async function net(op) {
    const spec = NET[op];
    const r = currentRepo();
    if (!spec || !r || netBusy || !canNet()) return undefined;
    const p = {};
    if (model.repos.length > 1) p.root = r.root;
    netBusy = op;
    renderGraph();
    try {
      return await callT(wb, spec.m, p, NET_TIMEOUT_MS);
    } catch (err) {
      netFailed(op, err, r);
      return undefined;
    } finally {
      netBusy = '';
      renderGraph();
      model.refreshSoon();
      loadGraph({ force: true });
    }
  }

  function netFailed(op, err, r) {
    const code = err && err.code;
    const text = errText(err).replace(/^./, (ch) => ch.toUpperCase());
    if (code === 'E_NOUPSTREAM') {
      notify(`${text}.`.replace(/\.\.$/, '.'), 'info', { actions: [{ label: 'Push', run: () => net('push') }] });
    } else if (code === 'E_NOREMOTE') {
      const actions = canPublish(wb) ? [{ label: 'Publish to GitHub…', run: () => publishRepo(wb, r.root) }] : [];
      notify(`${text}.`.replace(/\.\.$/, '.'), 'info', { actions });
    } else if (code === 'E_REJECTED') {
      notify(`${text}.`.replace(/\.\.$/, '.'), 'warning', { actions: [{ label: 'Sync', run: () => net('sync') }] });
    } else if (code === 'E_DIVERGED' || code === 'E_DIRTY') {
      notify(`${text}.`.replace(/\.\.$/, '.'), 'warning');
    } else {
      reportError(err, `Git: ${NET[op].label} failed`);
    }
  }

  async function copy(text) { if (!(await copyText(text))) notify('Copy failed', 'error'); }

  function fileMenu(n, x, y) {
    const items = [
      { label: 'Open Changes', onSelect: () => openChange(n, true) },
      { label: 'Open File', onSelect: () => openFile(n) },
      'sep',
    ];
    if (RO) {
      contextMenu(x, y, [...items,
        { label: 'Copy Path', kbd: 'Shift+Alt+C', onSelect: () => copy(n.c.path) },
        { label: 'Copy Relative Path', onSelect: () => copy(n.rel) }]);
      return;
    }
    if (n.group === 'index') items.push({ label: 'Unstage Changes', onSelect: () => unstage([n]) });
    else {
      items.push({ label: 'Stage Changes', onSelect: () => stage([n]) });
      items.push({ label: 'Discard Changes', kbd: 'Delete', onSelect: () => discard([n]) });
    }
    const up = n.group === 'merge' ? null : uploadInfo(n);
    if (up) {
      items.push('sep');
      if (!up.skipped) items.push({ label: n.c.status === 'D' ? 'Upload (delete)' : 'Upload', onSelect: () => uploadFile(n) });
      if (up.uploaded) items.push({ label: 'Remove Upload', onSelect: () => ops.retract([n.c.path]) });
      if (up.skipped === 'secret') items.push({ label: 'Upload anyway…', onSelect: () => uploadAnyway(n) });
    }
    items.push('sep',
      { label: 'Copy Path', kbd: 'Shift+Alt+C', onSelect: () => copy(n.c.path) },
      { label: 'Copy Relative Path', onSelect: () => copy(n.rel) });
    contextMenu(x, y, items);
  }

  function groupMenu(g, x, y) {
    if (RO) return;
    const items = g.group === 'index'
      ? [{ label: 'Unstage All Changes', onSelect: () => unstage(g.children) }]
      : [{ label: 'Stage All Changes', onSelect: () => stage(g.children) }, { label: 'Discard All Changes', onSelect: () => discard(g.children) }];
    contextMenu(x, y, items);
  }

  function nodesOf(group) {
    const out = [];
    const walk = (list) => { for (const n of list) { if (n.kind === 'file' && n.group === group) out.push(n); if (n.children) walk(n.children); } };
    walk(nodes);
    return out;
  }

  function moreMenu(anchor) {
    const r = anchor.getBoundingClientRect();
    const repo = currentRepo();
    const changes = repo && Array.isArray(repo.changes) ? repo.changes : [];
    if (RO) {
      contextMenu(r.left, r.bottom + 2, [
        { label: SRV_SCM_TEXT, disabled: true, onSelect: () => {} },
        'sep',
        { label: 'Refresh', onSelect: refreshAll },
        { label: 'Collapse All', onSelect: () => tree.expandAll(false) },
      ]);
      return;
    }
    const items = [
      { label: 'Commit Staged', disabled: !changes.some((c) => c.staged), onSelect: () => commit() },
      { label: 'Commit All', disabled: !changes.length, onSelect: () => commit({ all: true }) },
      'sep',
      { label: 'Stage All Changes', disabled: !nodesOf('work').length, onSelect: () => stage(nodesOf('work')) },
      { label: 'Unstage All Changes', disabled: !nodesOf('index').length, onSelect: () => unstage(nodesOf('index')) },
    ];
    // Upload / Get (M4)
    const sr = syncRepoOf(repo);
    if (sr) {
      const c = sr.commits || null;
      const count = c && Number(c.count) > 0 ? Number(c.count) : 0;
      const withCommits = count ? `Upload with ${count === 1 ? '1 Commit' : `${count} Commits`}` : 'Upload with Commits';
      const hasGet = (Array.isArray(sr.streams) ? sr.streams : []).some((s) => s && (Number(s.down) > 0 || commitsActionable(s.commits)));
      items.push('sep',
        { label: 'Upload All', disabled: !uploadable(sr), onSelect: () => ops.upload({ all: true }) },
        c && c.ok && uploadable(sr)
          ? { label: withCommits, onSelect: () => ops.upload({ all: true, commits: true }) }
          : { label: `${withCommits}${c && c.reason ? ` — ${c.reason}` : ''}`, disabled: true },
        { label: 'Get All', disabled: !hasGet, onSelect: () => getAllPicked() },
        wb.app && wb.app.syncPeers ? { label: 'Get Directly from an Online PC…', onSelect: () => ops.liveGet(repo.root) } : null,
        { label: 'Undo Get', disabled: !(sr.lastGet && sr.lastGet.undoable), onSelect: () => ops.undoGet() });
    }
    items.push(...syncMenuItems(repo, sr));
    // Continue on This Mac… / Stop Syncing with <peer> (autosync.js, desktop app only).
    const auto = sx.auto && typeof sx.auto.menuItems === 'function' ? sx.auto.menuItems() : [];
    if (auto.length) items.push('sep', ...auto);
    const remote = netItems();
    if (remote.length) items.push('sep', ...remote);
    items.push('sep',
      { label: 'Refresh', onSelect: refreshAll },
      { label: 'Collapse All', onSelect: () => tree.expandAll(false) });
    contextMenu(r.left, r.bottom + 2, items.filter(Boolean));
  }

  /**
   * Upload/Get items that used to be standing hints above Changes: turning it on, the server's state,
   * Get directly when nothing was uploaded. Nothing while Upload/Get is not in this window.
   */
  function syncMenuItems(repo, sr) {
    if (!ops.syncOn() || !repo || repoError(repo) || !sx.model) return [];
    const s = sx.model.status;
    const k = s && s.key ? s.key.state : '';
    if (k === 'none' || k === 'error') {
      return ['sep', { label: 'Turn On Upload/Get…', onSelect: ops.openWelcome }];
    }
    if (k !== 'set') return [];
    const items = [];
    const live = !!(wb.app && wb.app.syncPeers);
    if (live && !sr) items.push({ label: 'Get Directly from an Online PC…', onSelect: () => ops.liveGet(repo.root) });
    const server = (s && s.server) || {};
    const st = sx.lib.serverText(server);
    const why = sr && sr.ok === false && sr.reason ? `${sr.reason}.`.replace(/\.\.$/, '.') : '';
    const none = sr && Array.isArray(sr.streams) && !sr.streams.length ? 'No uploads from your other PCs.' : '';
    const text = [st, why, none].filter(Boolean).join(' ');
    if (text) {
      items.push({
        label: 'Upload/Get Status…',
        onSelect: () => notify(text, 'info', { actions: [{ label: 'Open Welcome', run: ops.openWelcome }] }),
      });
    }
    return items.length ? ['sep', ...items] : [];
  }

  async function getAllPicked() {
    const s = await ops.pickStream();
    if (s) await ops.getAll(s, { reveal: () => revealStream(s.id) });
  }

  function autoGrow() {
    input.style.height = 'auto';
    const want = input.scrollHeight + 2;
    input.style.height = `${Math.min(134, Math.max(26, want))}px`;
    // No scroll bar in a one-line box (VS Code's input has none until it is full).
    input.style.overflowY = want > 134 ? 'auto' : 'hidden';
  }

  input.addEventListener('input', () => {
    const r = currentRepo();
    if (r) drafts.set(r.root, input.value);
    autoGrow();
  });
  input.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) { e.preventDefault(); e.stopPropagation(); commit(); }
  });
  commitBtn.addEventListener('click', () => commit());
  commitDrop.addEventListener('click', (e) => { e.stopPropagation(); commitMenu(commitSplit); });

  const off = model.on(() => { if (visible) rebuild(); if (visible && !model.loading) loadWorktreesSoon(); });
  // Upload/Get: rebuild on the sync model's changes and on pending long operations (desktop app only).
  let disposed = false;
  sx.ready.then(() => {
    if (disposed || !sx.model) return;
    offs.push(sx.model.on(() => { if (visible) rebuild(); }));
    offs.push(ops.on(() => { if (visible) renderSync(); }));
    if (visible) rebuild();
  });

  return {
    show(o) {
      visible = true;
      rebuild();
      if (!model.loading) model.refreshSoon();
      loadWorktreesSoon({ force: true });
      if (o && o.focus) requestAnimationFrame(() => { if (!top.hidden) input.focus(); else tree.focus(); });
    },
    hide() { visible = false; },
    focus() { if (!top.hidden) input.focus(); else tree.focus(); },
    /** Focus the first "From …" stream (or the one with `id`) → whether there is one. */
    revealStream(id) { if (visible) rebuild(); return revealStream(id); },
    dispose() {
      disposed = true;
      off();
      clearTimeout(wtTimer);
      wtSeq++;
      for (const o of offs.splice(0)) { try { o(); } catch { /* ignore */ } }
      titleActions.remove();
      root.remove();
    },
  };
}

/* ------------------------------------------------------------------ register */

export function register(wb) {
  return once(wb, 'scm', () => registerImpl(wb));
}

function registerImpl(wb) {
  ensureScmCss();
  useShell(wb);
  const model = gitModel(wb);
  let view = null;
  // Upload / Get (desktop app only): sync.js and its model, loaded on demand.
  // sx.ready resolves (to sx, or null in the PWA) once sync.js is set up; views may mount before that.
  let readyDone = null;
  const sx = { lib: null, model: null, ops: null, auto: null, ready: new Promise((resolve) => { readyDone = resolve; }) };
  sx.ops = syncOps(wb, sx);
  const badge = () => {
    let n = model.repos.reduce((s, r) => s + (Array.isArray(r.changes) ? r.changes.length : 0), 0);
    if (sx.lib && sx.model && sx.lib.syncOn(wb)) n += sx.lib.counts(sx.model.status).down; // + files to Get
    return n ? String(n) : '';
  };
  const reg = wb.activity.register({
    id: 'scm',
    title: 'Source Control',
    icon: activityIcon('source-control'),
    order: 30,
    kb: 'ctrl+shift+g',
    mount(container, ctx) {
      view = mountScm(wb, container, model, ctx, sx);
      return view;
    },
  });
  const setBadge = () => {
    try {
      if (reg && typeof reg.setBadge === 'function') reg.setBadge(badge());
      else if (wb.activity.setBadge) wb.activity.setBadge('scm', badge());
    } catch { /* optional */ }
  };
  model.on(setBadge);
  setBadge();
  // The shell registers "Show Source Control" (Ctrl+Shift+G); this fills the gap without it.
  registerCommand(wb, 'workbench.view.scm', 'Show Source Control', () => {
    wb.activity.show('scm', { focus: true });
  }, { keybinding: 'ctrl+shift+g', category: 'View', terminal: true });
  registerCommand(wb, 'termpocket.scm.refreshView', 'Refresh Source Control View', () => model.refresh(), { category: 'Source Control' });
  if (!isVsc(wb) && wb.can('git') && !gitReadOnly(wb)) {
    // Hidden: the hosts' "Git: Publish to GitHub..." runs it (it knows the active repository).
    registerCommand(wb, 'termpocket.scm.publish', 'Publish to GitHub…', () => {
      let a = null;
      try { a = wb.editors && wb.editors.active ? wb.editors.active() : null; } catch { a = null; }
      const r = (a && a.path ? model.repoFor(a.path) : null) || model.repos[0] || null;
      return publishRepo(wb, r ? r.root : null);
    }, { category: 'Git', hidden: true });
  }

  // Continue on This Mac and auto-sync (desktop app only; a failure leaves Source Control as it is).
  if (wb.app && wb.app.syncKey && !isVsc(wb)) {
    import('./autosync.js')
      .then((m) => { sx.auto = m.register(wb); })
      .catch((err) => console.warn('[wb] auto-sync', err));
  }

  loadSyncLib(wb).then((lib) => {
    if (!lib) return null;
    sx.lib = lib;
    sx.model = lib.syncModel(wb);
    sx.model.on(() => { setBadge(); sx.ops.onModel(); });
    sx.model.onChanged((p) => sx.ops.onChanged(p));
    appOn(wb, wb.app.conn, 'features.changed', setBadge);
    const ops = sx.ops;
    const showScm = () => { try { wb.activity.show('scm', { focus: true }); } catch { /* ignore */ } };
    const reveal = (id) => { showScm(); requestAnimationFrame(() => { if (view && typeof view.revealStream === 'function') view.revealStream(id); }); };
    const repoRoot = () => {
      let a = null;
      try { a = wb.editors && wb.editors.active ? wb.editors.active() : null; } catch { a = null; }
      const r = a && a.path ? model.repoFor(a.path) : model.repos[0];
      return r ? r.root : null;
    };
    const cat = { category: 'Source Control' };
    registerCommand(wb, 'termpocket.scm.uploadAll', 'Upload All', () => ops.upload({ all: true }), cat);
    registerCommand(wb, 'termpocket.scm.uploadWithCommits', 'Upload with Commits', () => ops.upload({ all: true, commits: true }), cat);
    registerCommand(wb, 'termpocket.scm.getAll', 'Get All', async () => {
      const s = await ops.pickStream();
      if (s) await ops.getAll(s, { reveal: () => reveal(s.id) });
    }, cat);
    registerCommand(wb, 'termpocket.scm.getDirectly', 'Get Directly from an Online PC…', () => ops.liveGet(repoRoot()), cat);
    registerCommand(wb, 'termpocket.scm.undoGet', 'Undo Get', () => ops.undoGet(), cat);
    registerCommand(wb, 'termpocket.scm.revealStream', 'Show Uploads from Other PCs', (id) => reveal(typeof id === 'string' ? id : undefined), cat);
    // The editor banner (editor-monaco.js): Get one file from the newest upload that has it.
    registerCommand(wb, 'termpocket.scm.getFile', 'Get File from Upload', (path) => {
      const hit = sx.model.streamFile(path);
      if (!hit) { notify('There is no upload of this file any more: refresh Source Control.', 'info'); return undefined; }
      return ops.getFiles(hit.stream, [hit.file], { reveal: () => reveal(hit.stream.id) });
    }, { ...cat, hidden: true });
    setBadge();
    return sx;
  }).catch((err) => { console.warn('[wb] Upload/Get', err); return null; }).then((v) => readyDone(v));
  return { model };
}
