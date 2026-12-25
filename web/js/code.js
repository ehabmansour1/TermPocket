// Code tab: VS Code window picker, file browser (+breadcrumbs, search), open tabs,
// problems, command runner and Save all — all relayed through vsc.call (§4.2, §5.2).
//
// Folders without VS Code (PROTOCOL §10.7, when the PC advertises the `fs` and `workspace`
// features):
//   * desktop layout: the workbench runs on the workspace source (backend.js) for the folder kept in
//     localStorage['termpocket.code.ws.<machineId>'], with Open Folder (remote picker) and Recent;
//     localStorage['termpocket.code.mode.<machineId>'] = 'vscode' keeps the VS Code window source
//     instead ('mirror', the default: the folders). The title bar's switcher lists the PC's folders
//     (each with an X: remove it and end its terminals, folders.js endFolder), Open Folder… and the
//     VS Code windows;
//   * phone layout (this classic view): the window picker also lists the PC's folders; a folder is
//     the pseudo window 'ws:<ws>', which conn.vsc routes to the native fs.* methods (conn.js). Files,
//     search and its open editors (Tabs, from the folder's shared state) are shown for it, and files
//     open in the phone editor (safe save, baseHash).
//
// Mirror (the PC advertises `wsFocus`, PROTOCOL §10.7): the PC keeps one focus, "the folder everyone
// works in". In mirror mode both views show it (workspace.focused on every connect, features.changed
// and show; the workspace.focus event, debounced), and a folder the user chooses here is published
// with workspace.focus {ws, origin} so the PC app and the Mac app follow. Events this client caused
// (by.origin = originId(), or a rev not newer than the last one applied or produced) are ignored. A
// follow waits while the workbench is in use (input in the last 3 s, a dialog or quick pick open),
// backs up unsaved editors first (hot exit) and asks [Switch] [Stay] only when that fails; a hidden
// Code tab switches when it is shown again; the phone never switches under an open editor.
//
// Always-on, the website (only with app.machines, the saved computers of app.js): while connected,
// each computer's open folder and its sync.links are kept (app.codeFolder(id) gives that folder's
// path); when the page's computer is offline the Code tab offers the copy of that folder on another
// saved computer that is online, or opens it by itself after 30 s, and on boot after such a switch it
// opens the folder there ("always-on" section near the end).
//
// The server copy (always-on step 3, only when app.js offers app.srvCopy and this browser is set
// up): when every saved computer is offline, "[Open the server copy]" builds the workbench on the
// copy of the projects kept encrypted on the server (wb/source-server.js, wbKind 'server', session
// key termpocket.srv). Never automatic, except that a reload of a tab that was on it reopens it while
// the computers are still off. A computer that is on again is offered, never followed by itself.

import {
  h, btn, iconBtn, toast, toastError, actionSheet, sheet, promptDialog, confirmDialog, setChildren,
  segmented, emptyState, spinner, pill, store, debounce, fmtBytes, relTime, basename, dirname,
  splitPath, joinPath, relPath, copyText, resizer, clamp,
} from './ui.js';
import { icon } from './icons.js';
import { openEditor, anyEditorDirty } from './editor.js';
import { isWsWindow, originId, STATUS } from './conn.js';
import { deviceName } from './device.js';
import { createWorkspaceSource } from './wb/backend.js';
import {
  pickRemoteFolder, openWorkspace, loadRecent, noFolderViews, cloneRepository, folderName, endFolder,
} from './wb/folders.js';
import {
  newRepository, publishRepository, addGitHubToken, removeGitHubToken, desktopRepoUi, remoteParentPicker,
  startTerminal, isGitHubUrl, repoSupported,
} from './wb/newrepo.js';
import { openTermView } from './termview.js';
import { createDeck } from './deck.js';
import { isDesktop, onLayoutChange } from './layout.js';
import {
  BOOT_NOTE_MS, TYPING_GUARD_MS, webFolderKey, webLinksKey, WEB_MOVE_KEY, SWITCH_KEY, WEB_FROM_KEY, WEB_OPEN_KEY,
  WEB_MOVED_KEY, slimLinks, findCopy, readSwitch, bootTargets, offlineAction, backOffer, backText, offerText,
  onCopyText, backOnText, notFoundText, openOnText, ASK_FIRST_TEXT, moveOnText, updatedAgo,
  mapPath, SRV_KEY, SRV_OFFER_KEY, SRV_FLAG_KEY, SRV_OPEN_TEXT, SRV_PICK_TEXT, SRV_EMPTY_TEXT, SRV_PHONE_TEXT,
  srvOfferText, srvSetupNote, srvPickDetail, srvBackText, srvLeftText,
} from './wb/alwayson.js';

const PANEL_VIEWS = ['tabs', 'problems', 'commands'];
// Older builds: 'vscode' → the VS Code window source. Still written for them; read only while this
// PC has no mode of its own (MODE_PREF), i.e. by a PC without `wsFocus` before any choice here.
const SOURCE_PREF = 'termpocket.code.source';
const WS_PREF = 'termpocket.code.ws.';        // + machineId → the folder the workbench shows (the last mirrored one)
const MODE_PREF = 'termpocket.code.mode.';    // + machineId → 'mirror' (default) | 'vscode'
const WS_RE = /^[0-9a-f]{16}$/;
const FOLLOW_DEBOUNCE_MS = 1000; // workspace.focus events: the newest of a burst wins
const FOLLOW_IDLE_MS = 3000;     // a follow waits until the workbench had no input for this long
const FEATURES_GRACE_MS = 2500;  // after a connect, the PC's file services announce themselves this soon
const FEATURES_WAIT_MS = 8000;   // … and the first connect is waited for at most this long
const FOLDER_SUBS = ['files', 'tabs']; // a folder on the phone: Files and its open editors
const PICK_FOLDERS_MAX = 30;     // folder rows in the workbench's switcher

/** Raw localStorage (these keys are plain strings, shared with other builds of the app). */
function lsGet(key) { try { return localStorage.getItem(key); } catch { return null; } }
function lsSet(key, value) {
  try { if (value == null || value === '') localStorage.removeItem(key); else localStorage.setItem(key, String(value)); } catch { /* storage unavailable */ }
}
const withTimeout = (promise, ms) => Promise.race([promise, new Promise((_, reject) => { setTimeout(() => reject(new Error('timed out')), ms); })]);

const QUICK_COMMANDS = [
  { id: 'workbench.action.files.saveAll', label: 'Save all' },
  { id: 'editor.action.formatDocument', label: 'Format document' },
  { id: 'workbench.action.terminal.new', label: 'New terminal (in VS Code)' },
  { id: 'workbench.action.closeActiveEditor', label: 'Close active editor' },
  { id: 'workbench.action.reopenClosedEditor', label: 'Reopen closed editor' },
  { id: 'workbench.view.scm', label: 'Show Source Control' },
  { id: 'workbench.action.reloadWindow', label: 'Reload window', confirm: true },
];

export function createCodeTab(panel, app) {
  const { conn, vs } = app;
  // For the workbench (wb.app): this device's name, the PC's name, Open Folder and Clone.
  app.deviceName = deviceName();
  app.machineName = () => (conn.info && conn.info.hostname) || 'the PC';
  app.openFolder = () => openFolderWb().catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
  app.clone = () => cloneWb().catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
  app.newRepo = () => newRepoWb().catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
  app.publishRepo = (p) => publishRepoWb(p).catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
  /** Always-on: the open folder of computer `id` as last seen here (its path), or null — the offline bar's [Use <Mac>]. */
  app.codeFolder = (id) => aoFolderPath(id);
  /** Always-on: back up the workbench before app.js switches the page to another computer (Menu › Computers, [Use <Mac>]). */
  app.beforeSwitch = () => aoSettle();
  /** The PC can open folders without VS Code (its file services are connected). */
  const hasFolders = () => {
    const f = (conn.info && Array.isArray(conn.info.features)) ? conn.info.features : [];
    return f.includes('fs') && f.includes('workspace');
  };
  /** … and has Git through them (New Repository, Publish to GitHub). */
  const hasGit = () => hasFolders() && conn.info.features.includes('git');
  const machineId = () => (conn.info && typeof conn.info.machineId === 'string' && conn.info.machineId) || '';
  const wsPrefKey = () => `${WS_PREF}${machineId()}`;
  /** … and keeps the machine's focus (the mirror, PROTOCOL §10.7). */
  const hasFocus = () => hasFolders() && conn.has('wsFocus');
  /**
   * This device's choice for the PC: 'mirror' (the folders, the default) or 'vscode' (a VS Code
   * window); null before the first auth (the machine is not known yet). A PC without a choice made
   * here keeps the one of older builds (SOURCE_PREF) until the migration (migrateMode) sets one.
   */
  function codeMode() {
    const id = machineId();
    if (!id) return null;
    const m = lsGet(`${MODE_PREF}${id}`);
    if (m === 'mirror' || m === 'vscode') return m;
    return lsGet(SOURCE_PREF) === 'vscode' ? 'vscode' : 'mirror';
  }
  function setMode(m) {
    const id = machineId();
    if (id) lsSet(`${MODE_PREF}${id}`, m === 'vscode' ? 'vscode' : 'mirror');
  }
  /** The Code tab shows the PC's focus (and publishes this device's folder choices). */
  const mirrorOn = () => hasFocus() && codeMode() === 'mirror';
  const validWs = (ws) => (typeof ws === 'string' && WS_RE.test(ws) ? ws : null);
  let readyAt = conn.online ? Date.now() : 0; // the last connect (features of the file services follow it)
  // The mirror (the PC's focus): the newest rev applied or produced here, its folder and device.
  let focusRev = 0;
  let focusWs = null;
  let focusBy = '';
  let focusLoad = null;      // workspace.focused in flight
  let focusFetched = false;  // … answered once
  let focusEvent = null;     // the newest workspace.focus event of a burst (debounced)
  let focusEventTimer = 0;
  // A follow waiting for its view: {ws} (null ws: {removed} was removed), or undefined.
  let wbFollow;
  let wbFollowTimer = 0;
  let followAsk = null;       // the follow being asked about (backup, then [Switch] [Stay]): {w, target, close}
  let classicFollow;
  let classicFollowTimer = 0;
  let migrationNote = false;  // the one-time notice of migrateMode, not shown yet
  let phoneEditor = null;     // the phone editor opened last (a follow waits until it is closed)
  let recentFolders = null; // workspace.recent, for the classic view's picker
  let windowId = null;
  let sub = store.get('codeSub', 'files');
  // Desktop: Files is always the left pane; the bottom panel shows one of Tabs / Problems / Cmds.
  let panelSub = PANEL_VIEWS.includes(store.get('codePanel', 'problems')) ? store.get('codePanel', 'problems') : 'problems';
  let visible = false;
  let wsInfo = null;

  // Files
  let cwd = null;
  let listing = null;
  let filesState = 'idle'; // idle | loading | error
  let filesErr = '';
  let filesSeq = 0; // newest fs.list request; older answers are dropped (never leave 'loading' behind)
  let searchQ = '';
  let searchResults = null;
  let searchState = 'idle';
  let searchSeq = 0;

  // Tabs / active editor
  let tabs = null;
  let tabsErr = '';
  let active = null;

  // Problems
  let problems = null;
  let problemsErr = '';
  let problemsFilter = 'all';
  const diagCounts = new Map(); // windowId → {errors, warnings}

  // Commands
  let cmdFilter = '';
  let cmdList = null;
  let cmdState = 'idle';
  let cmdErr = '';
  let cmdSeq = 0;

  /* ---------------------------------------------------------------- DOM */

  const winBtn = h('button', { type: 'button', class: 'window-pick', onClick: () => chooseWindow() });
  const saveAllBtn = btn('Save all', { iconName: 'saveAll', small: true, variant: 'ghost', onClick: () => saveAll() });
  const seg = segmented([
    { value: 'files', label: 'Files', icon: 'folder' },
    { value: 'tabs', label: 'Tabs', icon: 'layers' },
    { value: 'problems', label: 'Problems', icon: 'alert', badge: true },
    { value: 'commands', label: 'Cmds', icon: 'command' },
  ], sub, (v) => { sub = v; store.set('codeSub', v); renderContent(); loadSub(); }, { cls: 'code-seg' });
  const content = h('div', { class: 'code-content' });
  const top = h('div', { class: 'code-top' }, winBtn, saveAllBtn);

  // Desktop split (§8.3): explorer on the left, editor tabs on the right, Tabs / Problems /
  // Commands in a resizable panel under the editors. On phones only the left part is shown.
  const panelSeg = segmented([
    { value: 'tabs', label: 'Open editors', icon: 'layers' },
    { value: 'problems', label: 'Problems', icon: 'alert', badge: true },
    { value: 'commands', label: 'Commands', icon: 'command' },
  ], panelSub, (v) => { panelSub = v; store.set('codePanel', v); if (panelCollapsed) setPanelCollapsed(false); renderView(v); loadSub(); }, { cls: 'seg-sm code-panel-seg' });
  const panelContent = h('div', { class: 'code-content code-panel-content' });
  let panelCollapsed = store.get('codePanelCollapsed', false) === true;
  const collapseBtn = iconBtn('chevronDown', 'Hide panel', () => setPanelCollapsed(!panelCollapsed), { cls: 'sm panel-collapse' });
  const codePanel = h('section', { class: 'code-panel', 'aria-label': 'Panel' },
    h('div', { class: 'code-panel-bar' }, panelSeg.el, h('div', { class: 'code-panel-actions' },
      iconBtn('refresh', 'Refresh panel', () => loadSub(true), { cls: 'sm' }), collapseBtn)),
    panelContent);
  const deckHost = h('div', { class: 'code-deck-host' });
  const vHandle = h('div', { class: 'split-handle-y', role: 'separator', 'aria-orientation': 'horizontal', 'aria-label': 'Resize panel' });
  const side = h('div', { class: 'split-side code-side' },
    h('div', { class: 'panel-head compact' },
      h('div', { class: 'panel-heading' }, h('h1', { class: 'panel-title' }, 'Code'))),
    top, seg.el, content);
  const handle = h('div', { class: 'split-handle', role: 'separator', 'aria-orientation': 'vertical', 'aria-label': 'Resize explorer' });
  const main = h('div', { class: 'split-main code-main' }, deckHost, vHandle, codePanel);
  panel.classList.add('split-panel', 'code-split');
  panel.append(side, handle, main);

  // Desktop: a VS Code workbench (js/wb/shell.js + Monaco) replaces this split view. It is loaded on
  // first use; without a vendored Monaco (web/vendor/monaco) the classic desktop view stays.
  const wbHost = h('div', { class: 'wb-host' });
  panel.append(wbHost);
  let wb = null;
  let wbLoading = null;
  let wbUnavailable = false;
  const wbActive = () => isDesktop() && !wbUnavailable;
  const applyWbMode = () => panel.classList.toggle('wb-mode', wbActive());
  applyWbMode();

  async function monacoInstalled() {
    try {
      const r = await fetch('vendor/monaco/vs/loader.js', { method: 'HEAD', cache: 'no-cache' });
      return r.status !== 404; // only "not there" disables it (a proxy may refuse HEAD)
    } catch {
      return true; // offline: try anyway (the service worker may have it cached)
    }
  }

  let wbKind = null; // the source the workbench was built with: 'workspace' | 'vscode' | 'server'
  let wbWs = null;   // its folder (workspace source), or null
  // The server copy (step 3): {group, tag} while the Code tab is on it (sessionStorage termpocket.srv).
  let srv = srvRead();
  let srvFromBoot = !!srv; // came with the tab (a reload): reopened only while the computers are off
  let wbPrefMoved = false; // the stored folder changed while the workbench was being built
  const wantWorkspaceSource = () => hasFolders() && codeMode() !== 'vscode';

  // Input in the workbench (capture phase: keys typed into a terminal count too): a follow waits.
  let wbInputAt = 0;
  for (const type of ['keydown', 'pointerdown', 'wheel']) {
    wbHost.addEventListener(type, () => { wbInputAt = Date.now(); }, { capture: true, passive: true });
  }
  /** The user is working in the workbench: typed or clicked lately, or a dialog / quick pick is open. */
  const wbBusy = () => Date.now() - wbInputAt < FOLLOW_IDLE_MS || !!wbHost.querySelector('.wb-dialog, .wb-qi');

  /**
   * Resolves once the PC's features are known: it can open folders, or the file services did not
   * announce themselves within FEATURES_GRACE_MS of the connect (a PC without them), or there was
   * no connection for FEATURES_WAIT_MS. Then the VS Code source is never built for a moment first.
   */
  function featuresKnown() {
    const started = Date.now();
    const known = () => hasFolders()
      || (!!conn.info && readyAt > 0 && Date.now() - readyAt >= FEATURES_GRACE_MS)
      || Date.now() - started >= FEATURES_WAIT_MS;
    if (known()) return Promise.resolve();
    return new Promise((resolve) => {
      let off = () => {};
      const timer = setInterval(() => { if (known()) finish(); }, 200);
      function finish() { clearInterval(timer); off(); resolve(); }
      off = conn.on('features.changed', () => { if (known()) finish(); });
    });
  }

  /** A VS Code window's key, as the VS Code source keeps it (store 'wb.windowKey', source-vscode.js). */
  const vscodeWindowKey = (w) => String((w && ((w.folders && w.folders[0]) || w.name || w.windowId)) || '').toLowerCase();

  /**
   * The workbench's source: the workspace source (with the stored folder, or without one) when the
   * PC can open folders and the user did not choose VS Code; else the VS Code window source. Both
   * get the switcher of the title bar (chooseWbPlace): folders, Open Folder… and VS Code windows.
   */
  async function wbSource(vscodeMod) {
    if (!wantWorkspaceSource()) {
      const source = (host) => {
        const s = vscodeMod.createVscodeSource(host);
        // A PC without folders keeps the source's own switcher: the window changes in place (no
        // rebuild, and no 'vscode' choice written for the other PCs of this device).
        const own = s.switchWindow;
        s.switchWindow = () => Promise.resolve()
          .then(() => (hasFolders() || typeof own !== 'function' ? chooseWbPlace() : own()))
          .catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
        return s;
      };
      return { kind: 'vscode', ws: null, opts: { source } };
    }
    const key = wsPrefKey();
    let ws = lsGet(key);
    if (ws && !WS_RE.test(ws)) { lsSet(key, null); ws = null; } // not a folder id
    let info = null;
    if (ws) {
      try {
        info = await conn.request('workspace.info', { ws }, { timeout: 30000 });
        if (!info || typeof info !== 'object' || (info.ws || info.id) !== ws) info = null;
      } catch (err) {
        // Forgotten on the PC (or refused): drop the choice, else every reconnect would rebuild.
        if (err && (err.code === 'E_NOWS' || err.code === 'E_BADPARAM')) {
          lsSet(key, null);
          if (focusWs === ws) focusWs = null;
        }
        console.warn('[termpocket] workspace.info failed', err && err.message);
        info = null;
      }
    }
    if (info) aoRemember(info);
    const factory = createWorkspaceSource({
      name: () => (conn.info && conn.info.hostname) || 'PC',
      info,
      device: app.deviceName,
      onOpenFolder: () => app.openFolder(),
      switcher: { pick: () => chooseWbPlace() },
      views: info ? [] : noFolderViews({
        openFolder: () => app.openFolder(),
        recent: () => loadRecent(conn),
        openRecent: (id) => chooseWbFolder(id),
        clone: () => app.clone(),
        newRepo: () => app.newRepo(),
        useVscode: () => useVscodeSource(),
      }),
    });
    return { kind: 'workspace', ws: info ? String(info.ws || info.id) : null, opts: { source: factory } };
  }

  /** Commands of the PWA's workbench for folders (File menu, palette). */
  function registerFolderCommands(w) {
    if (!hasFolders()) return;
    const reg = (id, title, fn, o) => { try { w.commands.register(id, title, fn, o); } catch (err) { console.warn('[termpocket] command', id, err); } };
    if (wbKind === 'workspace') {
      reg('workbench.action.files.openFolder', 'Open Folder...', () => app.openFolder(), { category: 'File' });
      reg('termpocket.cloneRepository', 'Clone Repository...', () => app.clone(), { category: 'Git' });
      if (hasGit()) {
        const repoUi = () => desktopRepoUi(w);
        const report = (err) => wbNotify(err && err.message ? err.message : String(err), 'error');
        reg('termpocket.newRepository', 'New Repository...', () => app.newRepo(), { category: 'Git' });
        if (wbWs) {
          // Source Control's own command knows the active repository; without it, the folder's.
          reg('termpocket.publishToGitHub', 'Publish to GitHub...', () => (w.commands.get('termpocket.scm.publish')
            ? w.commands.run('termpocket.scm.publish')
            : app.publishRepo({ ws: wbWs })), { category: 'Git' });
        }
        reg('termpocket.github.addToken', 'Add GitHub Token...', () => addGitHubToken({ conn, ui: repoUi() }).catch(report), { category: 'Git' });
        reg('termpocket.github.removeToken', 'Remove GitHub Token', () => removeGitHubToken({ conn, ui: repoUi() }).catch(report), { category: 'Git' });
      }
      reg('termpocket.openThroughVscode', 'Open through a VS Code Window...', () => useVscodeSource(), { category: 'File' });
      if (wbWs) reg('workbench.action.closeFolder', 'Close Folder', () => switchWbFolder(null), { category: 'File' });
    } else {
      reg('termpocket.useWorkspaceSource', 'Back to This PC (Folders and Terminals)', () => backToMirror(), { category: 'File' });
    }
  }

  function wbNotify(message, severity = 'info') {
    if (wb) wb.notify(message, { severity });
    else if (severity === 'error') toastError(new Error(message));
    else toast(message);
  }

  /** Back up the workbench's unsaved editors and state (best effort, bounded) before it goes away. */
  async function settleWb(w) {
    const jobs = [];
    try { if (w.state && typeof w.state.flush === 'function') jobs.push(Promise.resolve(w.state.flush()).catch(() => {})); } catch { /* ignore */ }
    try {
      if (w.can('buffers') && w.editors && typeof w.editors.backupAll === 'function') jobs.push(Promise.resolve(w.editors.backupAll({ timeoutMs: 2000 })).catch(() => false));
    } catch { /* ignore */ }
    await Promise.race([Promise.all(jobs), new Promise((resolve) => { setTimeout(resolve, 2500); })]);
  }

  /**
   * Before the user switches the workbench to another folder or source: unsaved editors that cannot
   * be backed up on the PC (the VS Code source) are only dropped after a confirmation.
   */
  async function mayLeaveWb() {
    const w = wb;
    if (!w || !w.editors || typeof w.editors.dirtyCount !== 'function') return true;
    let dirty = 0;
    try { dirty = w.editors.dirtyCount(); } catch { dirty = 0; }
    if (!dirty || w.can('buffers')) return true; // none, or backed up (hot exit) before the switch
    return confirmDialog({
      title: 'Discard unsaved changes?',
      message: `${dirty} file${dirty === 1 ? ' has' : 's have'} unsaved changes that will be lost.`,
      confirmText: 'Discard', danger: true, iconName: 'alert',
    });
  }

  /** Throw the workbench away and build it again (another folder or source). */
  async function rebuildWb() {
    const old = wb;
    wb = null;
    wbLoading = null;
    wbKind = null;
    wbWs = null;
    if (old) {
      await settleWb(old);
      try { old.dispose(); } catch (err) { console.warn('[termpocket] workbench dispose failed', err); }
    }
    if (visible && wbActive()) showWb();
  }

  /**
   * Stop folder `ws`'s events for this device (the room membership of this socket), unless the
   * other view of the Code tab still shows it.
   */
  function leaveRoom(ws) {
    if (!ws || !conn.online) return;
    if (wb && wbKind === 'workspace' && wbWs === ws) return;
    if (windowId === `ws:${ws}`) return;
    conn.request('workspace.close', { ws }).catch(() => {});
  }

  /**
   * Show folder `ws` (null: no folder) in the workbench, on this device only (Close Folder, a folder
   * that was removed). → false when the user kept unsaved changes instead.
   */
  async function switchWbFolder(ws) {
    if (!(await mayLeaveWb())) return false;
    const prev = wbKind === 'workspace' ? wbWs : null;
    lsSet(wsPrefKey(), ws || null);
    wbFollow = undefined;
    await rebuildWb();
    if (prev && prev !== ws) leaveRoom(prev);
    return true;
  }

  /**
   * A folder the user chose in the workbench (the switcher, Open Folder, Recent, New Repository):
   * shown here (the mirror again, after a VS Code window) and published as the PC's focus, so the
   * PC app and the Mac app follow. → false when the user kept unsaved changes instead.
   */
  async function chooseWbFolder(ws) {
    const id = validWs(ws);
    if (!id) return false;
    const same = !!wb && wbKind === 'workspace' && wbWs === id;
    if (!same && !(await mayLeaveWb())) return false;
    setMode('mirror');
    lsSet(SOURCE_PREF, null);
    publishFocus(id);
    classicFollow = { ws: id }; // the classic view (phone layout) of this device shows it too
    runClassicFollow();
    if (same) return true;
    const prev = wbKind === 'workspace' ? wbWs : null;
    lsSet(wsPrefKey(), id);
    wbFollow = undefined;
    await rebuildWb();
    if (prev && prev !== id) leaveRoom(prev);
    return true;
  }

  /**
   * This device chose VS Code: mode vscode (the mirror stays off here until a folder is chosen), the
   * workbench is rebuilt on the VS Code source and the classic view leaves its folder.
   */
  async function switchToVscode() {
    const prev = wbKind === 'workspace' ? wbWs : null;
    if (hasFolders()) setMode('vscode');
    lsSet(SOURCE_PREF, 'vscode');
    wbFollow = undefined;
    classicFollow = undefined;
    await rebuildWb();
    if (isWsWindow(windowId)) autoPickWindow(vs.windows);
    if (prev) leaveRoom(prev);
  }

  /** The VS Code window source (Open through a VS Code Window…, "Keep VS Code windows"). */
  async function useVscodeSource() {
    if (!(await mayLeaveWb())) return;
    await switchToVscode();
  }

  /** A VS Code window chosen in the switcher. */
  async function chooseWbWindow(id) {
    const win = vs.get(id);
    if (!win) return;
    if (wb && wbKind === 'vscode' && wb.windowId === id) return;
    if (!(await mayLeaveWb())) return;
    store.set('wb.windowKey', vscodeWindowKey(win)); // the VS Code source opens on it
    await switchToVscode();
  }

  /** Back to This PC: the mirror again, on the PC's focus when there is one. */
  async function backToMirror() {
    if (!(await mayLeaveWb())) return;
    setMode('mirror');
    lsSet(SOURCE_PREF, null);
    if (hasFocus()) {
      await withTimeout(refreshFocus(), 5000).catch(() => null);
      if (focusWs) {
        lsSet(wsPrefKey(), focusWs);
        classicFollow = { ws: focusWs }; // the classic view (phone layout) of this device too
        runClassicFollow();
      }
    }
    wbFollow = undefined;
    await rebuildWb();
  }

  /**
   * The title bar's switcher (Switch Folder or Window): the PC's folders (the current one marked, a
   * missing one disabled; each with an X that removes it and ends its terminals), Open Folder…, and
   * the VS Code windows. A folder brings the mirror back, a VS Code window turns it off here.
   */
  async function chooseWbPlace() {
    const w = wb;
    if (!w) return;
    const folders = hasFolders();
    const wins = vs.windows;
    if (!folders && !wins.length) {
      w.notify('No VS Code window is connected. Open VS Code with the TermPocket extension on the PC.', { severity: 'info' });
      vs.refresh();
      return;
    }
    const pc = app.machineName();
    const curWs = wbKind === 'workspace' ? wbWs : null;
    const curWin = wbKind === 'vscode' ? w.windowId : null;
    let list = folders ? recentFolders : [];
    let listError = '';
    let removedCurrent = false;
    let ctl = null;
    const picks = new Map(); // item value (a string: the pick keeps its focused row across updates) → what it opens
    const valueOf = (key, v) => { picks.set(key, v); return key; };
    const gone = new Set(); // folders removed with their X while the pick is open

    const removeFolder = async (ws, name) => {
      const removed = await endFolder({ call: (m, p, o) => conn.request(m, p, o), ws, name, dialog: (o) => w.dialog(o) });
      if (!removed) return false;
      gone.add(ws); // also when an older answer of workspace.recent comes in after this
      list = (list || []).filter((e) => e.ws !== ws);
      recentFolders = null;
      if (lsGet(wsPrefKey()) === ws) lsSet(wsPrefKey(), null);
      if (store.get('codeWindow', '') === `ws:${ws}`) store.set('codeWindow', '');
      if (windowId === `ws:${ws}`) selectWindow(null, { auto: true }); // the classic view behind the workbench
      if (ws === curWs) removedCurrent = true; // shown: no folder once the pick is closed
      return true;
    };
    const folderItem = (e) => {
      const root = (Array.isArray(e.roots) && e.roots[0]) || '';
      const name = String(e.name || folderName(root) || e.ws);
      const current = e.ws === curWs;
      return {
        label: name,
        description: [current ? 'current' : '', e.missing ? '(missing)' : ''].filter(Boolean).join(' · '),
        detail: root || undefined,
        icon: current ? 'check' : 'folder',
        disabled: !!e.missing,
        value: valueOf(`f:${e.ws}`, { kind: 'folder', ws: e.ws, name, path: root, missing: !!e.missing }),
        buttons: [{ icon: 'close', tooltip: 'Remove and end its terminals', run: () => removeFolder(e.ws, name) }],
      };
    };
    const build = () => {
      picks.clear();
      const items = [];
      if (folders) {
        items.push({ type: 'separator', label: `Folders on ${pc}` });
        if (list === null) {
          items.push({
            label: listError || (conn.online ? 'Loading the folders of the PC…' : 'Offline: the folders of the PC cannot be listed'),
            icon: listError ? 'warning' : 'loading', disabled: true, value: valueOf('none', { kind: 'none' }),
          });
        } else {
          for (const e of list.filter((x) => !gone.has(x.ws)).slice(0, PICK_FOLDERS_MAX)) items.push(folderItem(e));
        }
        items.push({ label: 'Open Folder…', icon: 'folder-opened', value: valueOf('open', { kind: 'open' }) });
      }
      if (wins.length) {
        items.push({ type: 'separator', label: 'VS Code windows' });
        for (const win of wins) {
          items.push({
            label: vs.label(win),
            description: win.windowId === curWin ? 'current window' : (win.focused ? 'focused on the PC' : ''),
            detail: (win.folders || []).join('  ·  ') || `VS Code ${win.vscodeVersion || ''}`,
            icon: win.windowId === curWin ? 'check' : 'window',
            value: valueOf(`w:${win.windowId}`, { kind: 'window', windowId: win.windowId }),
          });
        }
      }
      return items;
    };
    let listSettled = false;
    const picked = w.quickPick(build(), {
      placeholder: folders ? 'Switch to a folder of the PC or a VS Code window (type to filter)' : 'Select a VS Code window to switch to',
      matchOnDescription: true,
      onOpen: (c) => { ctl = c; if (listSettled) c.setItems(build()); },
    });
    if (folders && conn.online) {
      withTimeout(loadRecent(conn, 50), 8000).then((l) => { list = l; recentFolders = l; }, (err) => {
        if (list === null) listError = `Could not list the folders of the PC: ${err && err.message ? err.message : String(err)}`;
      }).finally(() => { listSettled = true; if (ctl && !ctl.closed) ctl.setItems(build()); });
    }

    const it = await picked;
    const v = it && typeof it.value === 'string' ? picks.get(it.value) || null : null;
    // Another folder or a VS Code window also replaces a removed current folder.
    if (v && v.kind === 'folder' && !v.missing) { await chooseWbFolder(v.ws); return; }
    if (v && v.kind === 'window') { await chooseWbWindow(v.windowId); return; }
    if (v && v.kind === 'open') await app.openFolder();
    // The folder shown was removed (its X) and nothing else was opened: no folder.
    if (removedCurrent && wb && wbKind === 'workspace' && wbWs === curWs) await switchWbFolder(null);
    if (v && v.kind === 'folder' && v.missing) wbNotify(`${v.path || v.name || 'That folder'} no longer exists on ${pc}.`, 'warning');
  }

  /** Open Folder (workbench): the remote folder picker, then workspace.open. */
  async function openFolderWb() {
    if (!hasFolders()) { wbNotify('This PC cannot open folders without VS Code yet: update TermPocket on the PC.'); return; }
    const w = wb;
    const path = await pickRemoteFolder({
      conn,
      quickPick: w ? (items, o) => w.quickPick(items, o) : phonePick,
      notify: (m, o) => wbNotify(m, (o && o.severity) || 'info'),
    });
    if (!path) return;
    const info = await openWorkspace(conn, path);
    if (!info || typeof info.ws !== 'string') throw new Error('The PC did not open that folder.');
    recentFolders = null;
    await chooseWbFolder(info.ws); // already shown: only published
  }

  /** Clone Repository (workbench): URL, parent folder of the PC, then git clone in a terminal. */
  async function cloneWb() {
    const w = wb;
    if (!w || !hasFolders()) { wbNotify('Clone needs the desktop layout and a PC that can open folders.'); return; }
    await cloneRepository({
      conn,
      quickPick: (items, o) => w.quickPick(items, o),
      notify: (m, o) => w.notify(m, o),
      pickFolder: () => pickRemoteFolder({ conn, quickPick: (items, o) => w.quickPick(items, o), notify: (m, o) => w.notify(m, o) }),
      ws: wbWs,
      onTerminal: () => { try { w.panel.show('terminal', { focus: true }); } catch { /* no terminal panel */ } },
    });
  }

  /* -------------------------------------------------- new repository / GitHub (newrepo.js) */

  /** "Open on GitHub": only https://github.com/ links, in a new browser tab. */
  function openGitHubUrl(url) {
    if (isGitHubUrl(url)) window.open(url, '_blank', 'noopener');
  }

  /** gh auth login (a fixed command) in a new terminal of the PC, shown in the workbench's panel. */
  async function wbTerminal(w, cmd, { cwd } = {}) {
    await startTerminal(conn, cmd, { cwd, ws: wbWs });
    try { w.panel.show('terminal', { focus: true }); } catch { /* no terminal panel */ }
  }

  /** New Repository… (workbench): then the new folder is shown in the workbench. */
  async function newRepoWb() {
    const w = wb;
    if (!w || !hasGit()) { wbNotify('New Repository needs the desktop layout and a PC that can open folders.'); return null; }
    return newRepository({
      conn,
      ui: desktopRepoUi(w),
      pickParent: remoteParentPicker({ conn, quickPick: (items, o) => w.quickPick(items, o), notify: (m, o) => w.notify(m, o) }),
      open: async ({ ws }) => { recentFolders = null; await chooseWbFolder(ws); },
      openTerminal: (cmd, o) => wbTerminal(w, cmd, o),
      openUrl: openGitHubUrl,
    });
  }

  /** Publish to GitHub… (workbench, Source Control) for a repository of the open folder. */
  async function publishRepoWb({ ws, root = null } = {}) {
    const w = wb;
    if (!w || !hasGit()) { wbNotify('Publishing to GitHub needs a PC that can open folders.'); return null; }
    return publishRepository({
      conn, ui: desktopRepoUi(w), ws: ws || wbWs, root,
      openTerminal: (cmd, o) => wbTerminal(w, cmd, o),
      openUrl: openGitHubUrl,
    });
  }

  /** Unsaved editors of workbench `w` (0 when it cannot tell). */
  function dirtyCount(w) {
    try { return w && w.editors && typeof w.editors.dirtyCount === 'function' ? w.editors.dirtyCount() : 0; } catch { return 0; }
  }

  /**
   * The PC's features, this device's mode or the stored folder changed: rebuild the workbench when
   * folders became available, the mode asks for the other source, or its folder is not the stored
   * one (a failed workspace.info is retried on the next connect). Losing the file services keeps the
   * workbench as it is: they usually come back (a restart of the service), and its calls fail with
   * E_NOSVC meanwhile. A hidden workbench is checked when it is shown again.
   * → true when a rebuild started (it shows the new workbench itself).
   */
  function recheckWb() {
    if (!wb || !visible) return false;
    if (srv) return false; // the server copy: only the user leaves it
    if (wantWorkspaceSource()) {
      if (wbKind === 'workspace' && validWs(lsGet(wsPrefKey())) === wbWs) return false;
    } else if (wbKind === 'vscode' || codeMode() !== 'vscode') {
      return false; // only this device's choice leaves the folders
    }
    if (dirtyCount(wb)) return false; // never drop unsaved edits behind the user's back; checked again on the next change
    rebuildWb();
    return true;
  }

  function ensureWb() {
    if (wb) return Promise.resolve(wb);
    if (!wbLoading) {
      const loading = (async () => {
        if (!(await monacoInstalled())) throw new Error('web/vendor/monaco is missing (run npm install in agent/)');
        const [mod, vscodeMod] = await Promise.all([import('./wb/shell.js'), import('./wb/source-vscode.js')]);
        if (srv) {
          // The server copy (step 3); when it cannot be opened, the usual source below.
          const sw = await srvBuild(mod, loading);
          if (sw || wbLoading !== loading) return sw || wb;
        }
        if (!hasFolders()) {
          // The PC's file services may still announce themselves: never the VS Code source first.
          if (!wbHost.firstChild) setChildren(wbHost, spinner('Connecting to the PC…'));
          await featuresKnown();
        }
        migrateMode();
        // The mirror: the PC's focus first, so the first build already shows its folder.
        if (mirrorOn() && !focusFetched) await withTimeout(refreshFocus(), 4000).catch(() => null);
        if (wbLoading !== loading) return wb; // replaced meanwhile (rebuildWb)
        wbPrefMoved = false;
        const src = await wbSource(vscodeMod);
        if (wbLoading !== loading) return wb; // replaced meanwhile (rebuildWb)
        wb = mod.createWorkbench(wbHost, app, src.opts);
        wbKind = src.kind;
        wbWs = src.ws;
        registerFolderCommands(wb);
        srvRegisterCommands(wb);
        // The file services were announced (ready / features.changed found no workbench to rebuild
        // then), or the mirror moved the stored folder, while this was loading: check again now.
        if ((wbKind === 'vscode' && wantWorkspaceSource()) || wbPrefMoved) {
          wbPrefMoved = false;
          setTimeout(() => recheckWb(), 0);
        }
        setTimeout(() => showMigrationNote(), 0);
        return wb;
      })().catch((err) => {
        console.warn('[termpocket] desktop workbench unavailable, using the classic Code view:', err && err.message);
        if (wbLoading !== loading) return null; // a rebuild replaced this attempt
        wbUnavailable = true;
        wbLoading = null;
        if (!wb) wbHost.replaceChildren();
        applyWbMode();
        if (isDesktop()) ensureDeck();
        renderContent();
        if (visible) loadSub();
        return null;
      });
      wbLoading = loading;
    }
    return wbLoading;
  }
  function showWb() {
    // aoUpdate: an always-on notice moves to the new workbench.
    ensureWb().then((w) => { if (w && visible && wbActive()) w.show(); aoUpdate(); });
  }

  /* ------------------------------------------------------------ mirror (PROTOCOL §10.7 focus) */

  /** workspace.focused, applied like an event (concurrent callers share it). → the Focus or null. */
  function refreshFocus() {
    if (!hasFocus() || !conn.online) return Promise.resolve(null);
    if (!focusLoad) {
      focusLoad = conn.request('workspace.focused', {}, { timeout: 15000 }).then((f) => {
        focusFetched = true;
        applyFocus(f);
        return f && typeof f === 'object' ? f : null;
      }, (err) => {
        console.warn('[termpocket] workspace.focused failed', err && err.message);
        return null;
      }).finally(() => { focusLoad = null; });
    }
    return focusLoad;
  }

  /**
   * A Focus of the PC (workspace.focused, or the workspace.focus event): followed when it is newer
   * than the last one applied or produced here. null (no focus yet) keeps the stored folder; a
   * focus whose ws became null (that folder was removed) closes it where it is shown.
   */
  function applyFocus(f) {
    if (!f || typeof f !== 'object') return;
    const rev = Number(f.rev) || 0;
    if (rev <= focusRev) return;
    const prev = focusWs;
    focusRev = rev;
    focusWs = validWs(f.ws);
    focusBy = f.by && typeof f.by.device === 'string' ? f.by.device : '';
    if (!mirrorOn()) return;
    if (focusWs) followAll({ ws: focusWs });
    else if (prev) followAll({ ws: null, removed: prev });
  }

  /** workspace.focus: this client's own (by.origin, or not newer) is ignored; the newest of a burst wins. */
  function onFocusEvent(p) {
    if (!p || typeof p !== 'object') return;
    const rev = Number(p.rev) || 0;
    if (rev <= focusRev) return;
    if (p.by && typeof p.by.origin === 'string' && p.by.origin === originId()) {
      focusRev = rev;
      focusWs = validWs(p.ws);
      return;
    }
    if (!focusEvent || rev > (Number(focusEvent.rev) || 0)) focusEvent = p;
    clearTimeout(focusEventTimer);
    focusEventTimer = setTimeout(() => {
      const f = focusEvent;
      focusEvent = null;
      applyFocus(f);
    }, FOLLOW_DEBOUNCE_MS);
  }

  /** This device chose folder `ws`: it becomes the PC's focus (the PC app and the Mac app follow). */
  function publishFocus(ws) {
    clearTimeout(focusEventTimer); // a follow still waiting is older than this choice
    focusEvent = null;
    wbFollow = undefined;
    classicFollow = undefined;
    endFollowAsk();
    if (!hasFocus() || !conn.online || !validWs(ws)) return;
    conn.request('workspace.focus', { ws, origin: originId() }, { timeout: 15000 }).then((f) => {
      const rev = f && typeof f === 'object' ? Number(f.rev) || 0 : 0;
      if (rev > 0 && rev >= focusRev) { focusRev = rev; focusWs = validWs(f.ws); }
    }, (err) => console.warn('[termpocket] workspace.focus failed', err && err.message));
  }

  /** The mirror moved to `t.ws` (null: `t.removed` was removed): both views follow, each when it may. */
  function followAll(t) {
    wbFollow = t;
    classicFollow = t;
    runWbFollow();
    runClassicFollow();
  }

  /**
   * Apply the mirror's pending folder (wbFollow) to the workbench when this device allows it: not
   * while it is hidden (on show), offline (on ready), in use (retried) or asking [Switch] [Stay].
   * → true when a rebuild started now (it shows the new workbench itself).
   */
  function runWbFollow() {
    clearTimeout(wbFollowTimer);
    const t = wbFollow;
    if (t === undefined) return false;
    if (srv) return false; // on the server copy: the folder is followed after leaving it
    if (!mirrorOn()) { wbFollow = undefined; return false; }
    if (!wb || wbKind !== 'workspace') {
      // Not built yet (or being built), or on the VS Code source for a moment (the mode changed and
      // its rebuild comes): the next build of the folders takes the stored folder.
      if (t.ws || lsGet(wsPrefKey()) === t.removed) {
        lsSet(wsPrefKey(), t.ws);
        if (!wb && wbLoading) wbPrefMoved = true;
      }
      wbFollow = undefined;
      return false;
    }
    if (t.ws ? t.ws === wbWs : t.removed !== wbWs) {
      if (t.ws) lsSet(wsPrefKey(), t.ws);
      wbFollow = undefined;
      endFollowAsk(); // nothing to ask any more
      return false;
    }
    if (followAsk) {
      // Still asked about this folder (its backup, then [Switch] [Stay]): the answer decides.
      if (followAsk.w === wb && followAsk.target.ws === t.ws && followAsk.target.removed === t.removed) return false;
      endFollowAsk(); // another folder since, or another workbench: asked again
    }
    if (!visible || !wbActive() || !conn.online) return false;
    if (wbBusy()) { wbFollowTimer = setTimeout(runWbFollow, 1000); return false; }
    if (dirtyCount(wb)) { followDirty(); return false; }
    switchFollow(t.ws);
    return true;
  }

  /** The workbench goes to the mirror's folder (null: no folder); WS_PREF keeps it as the last mirrored. */
  function switchFollow(ws) {
    wbFollow = undefined;
    const prev = wbKind === 'workspace' ? wbWs : null;
    lsSet(wsPrefKey(), ws || null);
    rebuildWb().then(() => { if (prev && prev !== ws) leaveRoom(prev); });
  }

  /** A follow with unsaved editors: backed up on the PC (hot exit) and switched, else [Switch] [Stay]. */
  async function followDirty() {
    const w = wb;
    const target = wbFollow;
    const ask = { w, target, close: () => {} };
    followAsk = ask;
    let ok = false;
    try { ok = w.can('buffers') && (await w.editors.backupAll({ timeoutMs: 2500 })) === true; } catch { ok = false; }
    if (followAsk !== ask) return; // another folder (or a choice here) since: that one decides
    if (w !== wb || wbFollow === undefined) { followAsk = null; return; }
    if (ok) {
      followAsk = null;
      // Backed up. The user may have started working again meanwhile: then it waits until idle.
      if (wbBusy()) wbFollowTimer = setTimeout(runWbFollow, 1000);
      else switchFollow(wbFollow.ws);
      return;
    }
    const name = target.ws ? await folderLabel(target.ws) : '';
    if (followAsk !== ask) return;
    if (w !== wb || wbFollow === undefined) { followAsk = null; return; } // chosen here meanwhile
    let timer = 0;
    let note = null;
    const answer = (go) => {
      if (followAsk !== ask) return; // superseded (another question, or none any more)
      followAsk = null;
      clearTimeout(timer);
      const t = wbFollow;
      wbFollow = undefined;
      if (go && t !== undefined && w === wb) switchFollow(t.ws);
    };
    const who = focusBy || 'Another device';
    const lost = 'Your unsaved changes here could not be backed up on the PC: switching loses them.';
    note = w.notify(target.ws ? `${who} opened ${name}. ${lost}` : `${who} removed this folder. ${lost}`, {
      severity: 'warning', timeout: 60000,
      actions: [{ label: 'Switch', run: () => answer(true) }, { label: 'Stay', run: () => answer(false) }],
    });
    ask.close = () => { clearTimeout(timer); try { if (note) note.close(); } catch { /* gone */ } };
    // Dismissed without an answer: stay (a later folder change asks again).
    timer = setTimeout(() => { try { note.close(); } catch { /* gone */ } answer(false); }, 61000);
  }

  /** The question about a follow is over (superseded, or nothing to ask any more): its notice goes. */
  function endFollowAsk() {
    const a = followAsk;
    followAsk = null;
    if (a) a.close();
  }

  /** The name of folder `ws` for a notice (workspace.recent). */
  async function folderLabel(ws) {
    const find = (list) => (Array.isArray(list) ? list : []).find((e) => e.ws === ws);
    let e = find(recentFolders);
    if (!e && conn.online) {
      try { recentFolders = await withTimeout(loadRecent(conn, 50), 5000); e = find(recentFolders); } catch { /* only a label */ }
    }
    return e ? String(e.name || folderName(e.roots && e.roots[0]) || 'a folder') : 'another folder';
  }

  /**
   * The classic view follows the mirror, also behind the workbench (then it holds the same folder's
   * room, and a layout change shows the right folder); never under an open phone editor.
   */
  function runClassicFollow() {
    clearTimeout(classicFollowTimer);
    const t = classicFollow;
    if (t === undefined) return;
    if (!mirrorOn()) { classicFollow = undefined; return; }
    if (phoneEditor && !phoneEditor.closed) { classicFollowTimer = setTimeout(runClassicFollow, 2000); return; }
    classicFollow = undefined;
    if (t.ws) {
      if (windowId !== `ws:${t.ws}`) selectWindow(`ws:${t.ws}`, { auto: true });
    } else if (t.removed && windowId === `ws:${t.removed}`) {
      if (store.get('codeWindow', '') === windowId) store.set('codeWindow', '');
      selectWindow(null, { auto: true });
      autoPickWindow(vs.windows);
    }
  }

  /**
   * Once per PC with `wsFocus`: the mode is set. A VS Code choice of an older build (SOURCE_PREF, or a
   * VS Code window in 'codeWindow') becomes the mirror, with one notice that offers to keep the VS
   * Code windows. SOURCE_PREF itself stays for the older builds.
   */
  function migrateMode() {
    const id = machineId();
    if (!id || !hasFocus() || lsGet(`${MODE_PREF}${id}`)) return;
    const cw = store.get('codeWindow', '');
    const hadVscode = lsGet(SOURCE_PREF) === 'vscode' || (typeof cw === 'string' && !!cw && !isWsWindow(cw));
    setMode('mirror');
    if (hadVscode) { migrationNote = true; showMigrationNote(); }
  }

  function showMigrationNote() {
    if (!migrationNote || !visible || (wbActive() && !wb)) return; // the workbench shows it once it is there
    migrationNote = false;
    const text = `The Code tab now mirrors TermPocket on ${app.machineName()}. VS Code windows are in the switcher.`;
    const label = 'Keep VS Code windows';
    if (wbActive()) wb.notify(text, { severity: 'info', timeout: 30000, actions: [{ label, run: () => keepVscodeWindows() }] });
    else toast(text, { timeout: 12000, action: { label, onClick: () => keepVscodeWindows() } });
  }

  /** "Keep VS Code windows": the VS Code windows again on this device (mode vscode). */
  function keepVscodeWindows() {
    useVscodeSource().catch((err) => wbNotify(err && err.message ? err.message : String(err), 'error'));
  }

  panel.style.setProperty('--side-w', `${clamp(Number(store.get('codeSideW', 340)) || 340, 240, 640)}px`);
  panel.style.setProperty('--panel-h', `${clamp(Number(store.get('codePanelH', 260)) || 260, 120, 900)}px`);
  resizer(handle, {
    get: () => side.getBoundingClientRect().width,
    set: (w) => panel.style.setProperty('--side-w', `${Math.round(w)}px`),
    min: 240, max: 640, onEnd: (w) => store.set('codeSideW', Math.round(w)),
  });
  resizer(vHandle, {
    axis: 'y', invert: true,
    get: () => codePanel.getBoundingClientRect().height,
    set: (px) => { panel.style.setProperty('--panel-h', `${Math.round(px)}px`); if (panelCollapsed) setPanelCollapsed(false); },
    min: 120, max: 900, onEnd: (px) => store.set('codePanelH', Math.round(px)),
  });
  setPanelCollapsed(panelCollapsed);

  function setPanelCollapsed(on) {
    panelCollapsed = !!on;
    store.set('codePanelCollapsed', panelCollapsed);
    main.classList.toggle('panel-collapsed', panelCollapsed);
    setChildren(collapseBtn, icon(panelCollapsed ? 'up' : 'chevronDown', { size: 18 }));
    collapseBtn.setAttribute('aria-label', panelCollapsed ? 'Show panel' : 'Hide panel');
    collapseBtn.title = panelCollapsed ? 'Show panel' : 'Hide panel';
  }

  let editorDeck = null;
  function ensureDeck() {
    if (editorDeck) return editorDeck;
    editorDeck = createDeck({
      cls: 'editor-deck',
      label: 'Open files',
      empty: () => emptyState({
        iconName: 'fileCode', title: windowId ? 'No file open' : 'No VS Code window',
        text: windowId
          ? 'Open a file from the explorer on the left. Edits are saved straight to the PC (Ctrl+S).'
          : 'Open VS Code on the PC with the TermPocket extension installed.',
      }),
      onChange: () => { if (visible && where('files')) markOpenFiles(); },
    });
    deckHost.append(editorDeck.el);
    return editorDeck;
  }
  if (isDesktop() && !wbActive()) ensureDeck();

  onLayoutChange((desk) => {
    applyWbMode();
    if (wbActive()) {
      if (visible && !runWbFollow() && !recheckWb()) showWb();
      return;
    }
    if (wb) wb.hide();
    if (desk) ensureDeck();
    applyWindowKind();
    runClassicFollow(); // a follow that came while the workbench was on screen
    renderContent();
    if (visible) loadSub();
  });

  const editorCtx = { conn, vs };

  /* ------------------------------------------------------------- events */

  vs.on('windows', (wins) => {
    if (isWsWindow(windowId)) { renderTop(); return; } // a folder: VS Code windows do not matter
    if (!windowId || !wins.some((w) => w.windowId === windowId)) autoPickWindow(wins);
    else renderTop();
  });

  conn.on('vsc.event', ({ windowId: wid, ev, p }) => {
    if (!p) return;
    if (ev === 'diagnostics.changed') {
      diagCounts.set(wid, { errors: p.errors | 0, warnings: p.warnings | 0 });
      if (wid === windowId) {
        renderBadges();
        if (visible && where('problems')) reloadProblemsSoon();
        else problems = null; // stale; refetch when opened
      }
    } else if (ev === 'editor.changed' && wid === windowId) {
      if (Array.isArray(p.tabs)) tabs = p.tabs;
      if ('active' in p) active = p.active;
      if (visible && where('tabs')) renderView('tabs');
    }
  });

  /** The PC's focus again (missed events), then a window for a classic view that has none. */
  function refreshMirror() {
    if (!hasFocus()) return;
    refreshFocus().finally(() => { if (!windowId && hasFolders()) autoPickWindow(vs.windows); });
  }

  conn.on('ready', () => {
    readyAt = Date.now();
    recentFolders = null;
    migrateMode();
    if (windowId) { wsInfo = null; loadWorkspace(); if (visible) loadSub(true); }
    else if (!mirrorOn()) autoPickWindow(vs.windows); // a stored folder can be picked once the features are known
    renderTop();
    renderContent();
    if (!runWbFollow()) recheckWb(); // a follow that waited for the connection
    refreshMirror();
  });
  // The PC's file services connect after the engine (and may go away): folders appear / disappear.
  conn.on('features.changed', () => {
    recentFolders = null;
    migrateMode();
    if (!windowId) { if (!mirrorOn()) autoPickWindow(vs.windows); }
    else if (isWsWindow(windowId) && hasFolders()) { wsInfo = null; loadWorkspace(); if (visible) loadSub(true); }
    renderTop();
    renderContent();
    recheckWb();
    refreshMirror();
  });
  conn.on('workspace.changed', (p) => { if (p && !p.ws && p.reason === 'recent') recentFolders = null; });
  conn.on('workspace.focus', (p) => onFocusEvent(p));
  // A folder's open editors (its shared state, PROTOCOL §10.10) on the phone's Tabs view.
  conn.on('state.changed', (p) => {
    if (!p || !isWsWindow(windowId) || p.ws !== windowId.slice(3)) return;
    const keys = Array.isArray(p.keys) ? p.keys : [];
    if (keys.includes('editors')) reloadWsTabsSoon();
    else if (keys.includes('viewState') && visible && where('tabs')) reloadWsLinesSoon();
  });

  const reloadProblemsSoon = debounce(() => loadProblems(), 600);
  const reloadWsTabs = () => { if (visible && where('tabs')) loadTabs(); else tabs = null; };
  const reloadWsTabsSoon = debounce(reloadWsTabs, 300);
  const reloadWsLinesSoon = debounce(reloadWsTabs, 1500); // the active line moves while typing on the PC

  autoPickWindow(vs.windows);

  /* ------------------------------------------------------ window choice */

  function autoPickWindow(wins) {
    const pref = store.get('codeWindow', '');
    // The mirror: the PC's focus.
    if (mirrorOn() && focusWs) { selectWindow(`ws:${focusWs}`, { auto: true }); return; }
    // A folder chosen before ('ws:<ws>'): kept while the PC can open folders (not after choosing VS Code).
    if (isWsWindow(pref) && hasFolders() && codeMode() !== 'vscode') { selectWindow(pref, { auto: true }); return; }
    if (!wins.length) { selectWindow(null, { auto: true }); return; }
    const w = wins.find((x) => vs.label(x) === pref) || wins.find((x) => x.focused) || wins[0];
    selectWindow(w.windowId, { auto: true });
  }

  /**
   * The window (or folder, 'ws:<ws>') shown; `auto`: not the user's choice (keeps a stored folder).
   * The user's folder is this device's mirror and the PC's focus; the user's VS Code window turns
   * the mirror off here. The folder left is closed for this socket (its room).
   */
  function selectWindow(id, { auto = false } = {}) {
    if (id === windowId && id) {
      if (!auto && isWsWindow(id)) chooseClassicFolder(id.slice(3)); // chosen again: published
      renderTop();
      return;
    }
    const prev = windowId;
    windowId = id;
    wsInfo = null; cwd = null; listing = null; filesState = 'idle'; filesErr = ''; filesSeq++;
    searchQ = ''; searchResults = null;
    tabs = null; active = null; problems = null; cmdList = null;
    // A request still running for the previous window must not leave its spinner behind.
    cmdState = 'idle'; cmdErr = ''; cmdSeq++;
    if (id && isWsWindow(id)) store.set('codeWindow', id);
    else if (id && !(auto && isWsWindow(store.get('codeWindow', '')))) store.set('codeWindow', vs.label(id));
    if (!auto && id && hasFolders()) {
      if (isWsWindow(id)) chooseClassicFolder(id.slice(3));
      else { setMode('vscode'); classicFollow = undefined; }
    }
    if (isWsWindow(prev)) leaveRoom(prev.slice(3));
    applyWindowKind();
    renderTop();
    renderBadges();
    renderContent();
    if (id) {
      loadWorkspace();
      if (visible) loadSub(true);
      if (!diagCounts.has(id)) loadProblems(true);
    }
  }

  /** A folder the user chose in the classic view: this device's mirror (both views) and the PC's focus. */
  function chooseClassicFolder(ws) {
    if (!validWs(ws)) return;
    setMode('mirror');
    lsSet(SOURCE_PREF, null);
    publishFocus(ws);
    lsSet(wsPrefKey(), ws); // the workbench (desktop layout of this device) shows it too
  }

  async function chooseWindow() {
    const wins = vs.windows;
    const folders = hasFolders() && conn.online;
    if (!wins.length && !folders) { toast('No VS Code window connected', { type: 'warn' }); vs.refresh(); return; }
    let recent = recentFolders || [];
    if (folders) {
      try { recent = await withTimeout(loadRecent(conn), 6000); recentFolders = recent; } catch { /* the last list */ }
    }
    const sections = [];
    // The PC's folders first (the mirror), then the VS Code windows.
    if (folders) {
      sections.push({
        title: 'Folders',
        actions: [
          ...recent.slice(0, 12).map((e) => {
            const root = (Array.isArray(e.roots) && e.roots[0]) || '';
            return {
              label: (e.name || folderName(root) || e.ws) + (`ws:${e.ws}` === windowId ? '  ✓' : ''),
              sub: e.missing ? `${root} (not found)` : root,
              iconName: 'folder', disabled: !!e.missing,
              onSelect: () => selectWindow(`ws:${e.ws}`),
            };
          }),
          { label: 'Open Folder…', sub: 'Browse the folders of the PC', iconName: 'plus', onSelect: () => openFolderClassic() },
          hasGit() && repoSupported(conn)
            ? { label: 'New Repository…', sub: 'A new folder with Git, also on GitHub', iconName: 'plus', onSelect: () => newRepoClassic() }
            : null,
        ],
      });
    }
    if (wins.length || !folders) {
      sections.push({
        title: 'VS Code windows',
        actions: wins.map((w) => ({
          label: vs.label(w) + (w.windowId === windowId ? '  ✓' : ''),
          sub: (w.folders || []).join(' · ') || `VS Code ${w.vscodeVersion || ''}`,
          iconName: 'window',
          onSelect: () => selectWindow(w.windowId),
        })),
      });
    }
    sectionSheet({ title: folders ? 'Open in the Code tab' : 'VS Code windows', sections });
  }

  /** Action sheet with captioned sections (VS Code windows / Folders). */
  function sectionSheet({ title, sections }) {
    sheet({
      title, cls: 'action-sheet',
      content: (api) => h('div', { class: 'action-list' }, sections.map((sec) => [
        sections.length > 1 ? h('div', { class: 'list-caption' }, sec.title) : null,
        sec.actions.filter(Boolean).map((a) => h('button', {
          type: 'button', class: ['action-item', a.danger && 'danger'], disabled: a.disabled,
          onClick: () => { api.close().then(() => { if (a.onSelect) a.onSelect(); }); },
        },
        a.iconName ? icon(a.iconName, { size: 20 }) : h('span', { class: 'ico-spacer' }),
        h('span', { class: 'action-labels' }, h('span', { class: 'action-label' }, a.label),
          a.sub ? h('span', { class: 'action-sub' }, a.sub) : null))),
      ])),
    });
  }

  /**
   * A quick pick for the phone (folders.js pickRemoteFolder, newrepo.js): a bottom sheet with one row
   * per item; an item whose value is null is an information line, not a choice. Resolves with the
   * chosen item, or null when dismissed.
   */
  function phonePick(items, { title, placeholder } = {}) {
    return new Promise((resolve) => {
      Promise.resolve(typeof items === 'function' ? items('') : items).then((list) => {
        let picking = false;
        let settled = false;
        const finish = (v) => { if (!settled) { settled = true; resolve(v); } };
        const rows = (Array.isArray(list) ? list : []).filter(Boolean);
        const iconOf = (it) => (it.value == null ? 'info' : it.icon === 'home' ? 'home' : /^⬆/.test(it.label) ? 'folderUp'
          : /^✓/.test(it.label) ? 'checkCircle' : it.icon === 'folder' ? 'folder' : 'chevron');
        sheet({
          title: title || 'Select', subtitle: placeholder || null, cls: 'action-sheet',
          onClose: () => { if (!picking) finish(null); },
          content: (api) => h('div', { class: 'action-list' }, rows.map((it) => h('button', {
            type: 'button', class: 'action-item', disabled: it.value == null,
            onClick: () => { if (it.value == null) return; picking = true; api.close().then(() => finish(it)); },
          },
          icon(iconOf(it), { size: 20 }),
          h('span', { class: 'action-labels' }, h('span', { class: 'action-label' }, it.label),
            it.description ? h('span', { class: 'action-sub' }, it.description) : null)))),
        });
      }, () => resolve(null));
    });
  }

  /** newrepo.js's `ui` on the phone: sheets, prompt / confirm dialogs and toasts. */
  function phoneRepoUi() {
    const lines = (text) => String(text || '').split('\n').filter(Boolean).map((line) => h('div', null, line));
    return {
      pick: (items, o) => phonePick(items, o),
      text: ({ title, placeholder, value, validate, secret } = {}) => promptDialog({ title, message: placeholder, value, validate, secret }),
      confirm: ({ message, detail, confirmLabel, type } = {}) => confirmDialog({
        title: message, message: detail ? lines(detail) : null, confirmText: confirmLabel || 'OK',
        danger: type === 'warning', iconName: type === 'warning' ? 'alert' : undefined,
      }),
      notify: (message, { severity = 'info', actions = [], timeout } = {}) => {
        const a = Array.isArray(actions) && actions[0];
        const remove = toast(message, {
          type: severity === 'error' ? 'err' : severity === 'warning' ? 'warn' : 'info', timeout,
          action: a ? { label: a.label, onClick: () => { try { a.run(); } catch (err) { console.warn('[termpocket]', err); } } } : undefined,
        });
        return { close: () => remove() };
      },
    };
  }

  /** New Repository… in the classic view: then the new folder is shown as 'ws:<ws>'. */
  async function newRepoClassic() {
    try {
      const ui = phoneRepoUi();
      await newRepository({
        conn,
        ui,
        pickParent: remoteParentPicker({ conn, quickPick: phonePick, notify: (m) => toast(m, { type: 'warn' }) }),
        open: ({ ws }) => { recentFolders = null; selectWindow(`ws:${ws}`); },
        openUrl: openGitHubUrl,
      });
    } catch (err) { toastError(err, 'Could not create the repository'); }
  }

  /** Open Folder… in the classic view: the remote picker, workspace.open, then show it as 'ws:<ws>'. */
  async function openFolderClassic() {
    try {
      const path = await pickRemoteFolder({ conn, quickPick: phonePick, notify: (m) => toast(m, { type: 'warn' }) });
      if (!path) return;
      const info = await openWorkspace(conn, path);
      if (!info || typeof info.ws !== 'string') throw new Error('The PC did not open that folder.');
      recentFolders = null;
      selectWindow(`ws:${info.ws}`);
    } catch (err) { toastError(err, 'Could not open the folder'); }
  }

  /**
   * Folders ('ws:' windows) show Files and search, and on the phone their open editors (Tabs, from
   * the folder's shared state): no problems or commands of VS Code.
   */
  function applyWindowKind() {
    const folder = isWsWindow(windowId);
    // style.display: these elements have a display of their own, which beats the hidden attribute.
    // Phone: the switch keeps Files and Tabs; desktop (classic): Files is the only view of a folder.
    seg.el.style.display = folder && isDesktop() ? 'none' : '';
    const segBtns = seg.el.querySelectorAll('.seg-btn'); // files, tabs, problems, commands
    for (const i of [2, 3]) if (segBtns[i]) segBtns[i].style.display = folder ? 'none' : '';
    if (folder && !FOLDER_SUBS.includes(sub)) { sub = 'files'; seg.set('files'); }
    codePanel.style.display = folder ? 'none' : '';
    vHandle.style.display = folder ? 'none' : '';
    saveAllBtn.style.display = folder ? 'none' : '';
  }

  function renderTop() {
    if (isWsWindow(windowId)) {
      const root = wsInfo && wsInfo.folders && wsInfo.folders[0] ? wsInfo.folders[0].path : '';
      const entry = (recentFolders || []).find((e) => `ws:${e.ws}` === windowId);
      const name = (wsInfo && wsInfo.name) || (entry && entry.name) || 'Folder';
      const path = root || (entry && entry.roots && entry.roots[0]) || '';
      setChildren(winBtn,
        icon('folder', { size: 18 }),
        h('span', { class: 'window-pick-text' },
          h('span', { class: 'window-pick-name' }, name),
          path
            ? h('span', { class: 'window-pick-sub lead-ellipsis', title: path }, `\u200E${path}\u200E`)
            : h('span', { class: 'window-pick-sub' }, conn.online ? 'Folder on the PC' : 'Offline')),
        icon('chevronDown', { size: 16 }));
      saveAllBtn.disabled = true;
      return;
    }
    const w = windowId ? vs.get(windowId) : null;
    setChildren(winBtn,
      icon('window', { size: 18 }),
      h('span', { class: 'window-pick-text' },
        h('span', { class: 'window-pick-name' }, w ? vs.label(w) : 'No VS Code window'),
        w && (w.folders || [])[0]
          // Folder path cut from the left, so its end (the part that identifies it) stays visible.
          ? h('span', { class: 'window-pick-sub lead-ellipsis', title: w.folders[0] }, `\u200E${w.folders[0]}\u200E`)
          : h('span', { class: 'window-pick-sub' }, w ? 'No folder open' : (!conn.online ? 'Offline' : hasFolders() ? 'Open a folder or a VS Code window' : 'Open VS Code with the TermPocket extension'))),
      vs.windows.length > 1 ? pill(String(vs.windows.length), 'muted') : null,
      icon('chevronDown', { size: 16 }));
    saveAllBtn.disabled = !w;
  }

  function renderBadges() {
    const c = windowId ? diagCounts.get(windowId) : null;
    for (const s of [seg, panelSeg]) {
      s.badge('problems', c && (c.errors || c.warnings) ? (c.errors || c.warnings) : '');
      const segBadge = s.el.querySelector('.seg-badge');
      if (segBadge) segBadge.classList.toggle('warn', !!c && !c.errors && !!c.warnings);
    }
    app.setBadge('code', c && c.errors ? c.errors : '');
  }

  /* -------------------------------------------------------------- loading */

  async function loadWorkspace() {
    if (!windowId || !conn.online) return;
    const wid = windowId;
    try {
      const info = await conn.vsc(wid, 'workspace.info');
      if (wid !== windowId) return;
      wsInfo = info;
      if (isWsWindow(wid)) { renderTop(); aoRemember({ ...info, ws: wid.slice(3) }); }
      if (visible && where('files') && !searchQ) renderView('files');
    } catch (err) {
      console.warn('[termpocket] workspace.info failed', err);
      // A folder the PC no longer knows (removed from Recent and forgotten): back to the picker.
      if (wid === windowId && isWsWindow(wid) && err && err.code === 'E_NOWS') {
        store.set('codeWindow', '');
        if (focusWs === wid.slice(3)) focusWs = null; // not picked again by the mirror
        toast('That folder is not open on the PC any more. Open it again.', { type: 'warn' });
        selectWindow(null);
        autoPickWindow(vs.windows);
      }
    }
  }

  function loadSub(force = false) {
    if (!windowId || !conn.online || wbActive()) return;
    for (const v of shownViews()) {
      if (v === 'files' && (force || !listing)) loadDir(cwd);
      else if (v === 'tabs' && (force || !tabs)) loadTabs();
      else if (v === 'problems' && (force || !problems)) loadProblems();
      else if (v === 'commands' && (force || !cmdList)) loadCommands();
    }
  }

  async function loadDir(path) {
    const wid = windowId;
    const seq = ++filesSeq;
    filesState = 'loading';
    if (visible && where('files') && !searchQ) renderView('files');
    try {
      if (!wid) throw new Error('No VS Code window is connected');
      const r = await conn.vsc(wid, 'fs.list', path ? { path } : {});
      if (seq !== filesSeq || wid !== windowId) return;
      listing = r;
      cwd = r.path;
      filesState = 'idle';
    } catch (err) {
      if (seq !== filesSeq || wid !== windowId) return;
      filesState = 'error';
      filesErr = err.message;
    }
    if (where('files') && !searchQ) renderView('files');
  }

  async function loadTabs() {
    const wid = windowId;
    tabsErr = '';
    try {
      const [t, a] = await Promise.all([
        conn.vsc(wid, 'editor.tabs'),
        conn.vsc(wid, 'editor.active').catch(() => null),
      ]);
      if (wid !== windowId) return;
      tabs = Array.isArray(t) ? t : [];
      active = a;
    } catch (err) {
      if (wid !== windowId) return;
      tabsErr = err.message;
    }
    if (where('tabs')) renderView('tabs');
  }

  async function loadProblems(countsOnly = false) {
    const wid = windowId;
    if (!wid || !conn.online) return;
    problemsErr = '';
    try {
      const list = await conn.vsc(wid, 'diagnostics.list', {});
      if (wid !== windowId) return;
      problems = Array.isArray(list) ? list : [];
      diagCounts.set(wid, {
        errors: problems.filter((d) => d.severity === 'error').length,
        warnings: problems.filter((d) => d.severity === 'warning').length,
      });
      renderBadges();
    } catch (err) {
      if (wid !== windowId) return;
      problemsErr = err.message;
    }
    if (where('problems') && (!countsOnly || problems || problemsErr)) renderView('problems');
  }

  async function loadCommands() {
    const wid = windowId;
    const seq = ++cmdSeq;
    cmdState = 'loading';
    renderCommandResults();
    try {
      if (!wid) throw new Error('No VS Code window is connected');
      const list = await conn.vsc(wid, 'commands.list', cmdFilter ? { filter: cmdFilter } : {});
      if (seq !== cmdSeq || wid !== windowId) return;
      // A newer extension may answer with {id, title} objects; this list shows ids.
      cmdList = Array.isArray(list) ? list.map((c) => (c && typeof c === 'object' ? String(c.id) : String(c))) : [];
      cmdState = 'idle';
    } catch (err) {
      if (seq !== cmdSeq || wid !== windowId) return;
      cmdState = 'error';
      cmdErr = err.message;
      cmdList = null;
    }
    renderCommandResults();
  }

  /* -------------------------------------------------------------- render */

  /** A folder's sub-view: Files, or on the phone its open editors (Tabs). */
  function folderSub() { return !isDesktop() && FOLDER_SUBS.includes(sub) ? sub : 'files'; }

  /** Sub-views currently on screen: phone → the selected one; desktop → Files + the panel's one. */
  function shownViews() {
    if (isWsWindow(windowId)) return [folderSub()]; // a folder: Files and search (+ Tabs on the phone)
    return isDesktop() ? ['files', panelSub] : [sub];
  }

  /** The container a sub-view renders into, or null when it isn't on screen. */
  function where(name) {
    if (isWsWindow(windowId)) return name === folderSub() ? content : null;
    if (isDesktop()) return name === 'files' ? content : name === panelSub ? panelContent : null;
    return name === sub ? content : null;
  }

  /** No window chosen, and the PC can open folders: its Recent folders and Open Folder. */
  let recentLoading = false;
  function renderNoWindowFolders(el) {
    if (recentFolders === null && !recentLoading && conn.online) {
      recentLoading = true;
      withTimeout(loadRecent(conn), 8000).then((list) => { recentFolders = list; }, () => { recentFolders = []; })
        .finally(() => { recentLoading = false; if (!windowId) renderContent(); });
    }
    const list = (recentFolders || []).filter((e) => !e.missing).slice(0, 8);
    setChildren(el,
      emptyState({
        iconName: 'folder', title: 'Open a folder',
        text: vs.windows.length
          ? 'Open a folder of the PC, or pick one of the VS Code windows above.'
          : 'Open a folder of the PC to browse and edit its files. VS Code does not need to run.',
        action: btn('Open Folder…', { small: true, iconName: 'folder', variant: 'primary', onClick: () => openFolderClassic() }),
      }),
      list.length ? h('div', { class: 'list-caption' }, 'Recent folders') : null,
      list.length ? h('div', { class: 'list file-list' }, list.map((e) => {
        const root = (Array.isArray(e.roots) && e.roots[0]) || '';
        return h('div', { class: 'file-row-wrap' },
          h('button', { type: 'button', class: 'file-row dir', title: root, onClick: () => selectWindow(`ws:${e.ws}`) },
            h('span', { class: 'file-ico' }, icon('folder', { size: 18 })),
            h('span', { class: 'file-name' }, e.name || folderName(root) || e.ws),
            h('span', { class: 'file-meta' }, e.lastOpened ? relTime(e.lastOpened) : '')));
      })) : (recentFolders === null && conn.online ? spinner('Loading recent folders…') : null));
  }

  function renderView(name) {
    const el = where(name);
    if (!el) return;
    if (!windowId && el === content && hasFolders() && conn.online) { renderNoWindowFolders(el); return; }
    if (!windowId) {
      setChildren(el, el === content ? emptyState({
        iconName: 'code', title: 'No VS Code window',
        text: conn.online
          ? 'Open VS Code on the PC with the TermPocket extension installed. Windows appear here automatically.'
          : 'Waiting for the connection to the PC…',
        action: conn.online ? btn('Check again', { small: true, iconName: 'refresh', onClick: () => vs.refresh() }) : null,
      }) : h('div', { class: 'muted-note' }, 'No VS Code window connected.'));
      return;
    }
    if (name === 'files') renderFiles(el);
    else if (name === 'tabs') renderTabs(el);
    else if (name === 'problems') renderProblems(el);
    else renderCommands(el);
  }

  function renderContent() {
    for (const v of shownViews()) renderView(v);
    if (editorDeck) editorDeck.refreshEmpty();
  }

  /* Files ---------------------------------------------------------------- */

  let searchInput = null;
  let searchClear = null;
  let searchBar = null;
  let filesBody = null;

  function renderFiles(el = content) {
    if (!searchInput) {
      searchInput = h('input', {
        class: 'input search-input', type: 'search', placeholder: 'Search files by name…',
        autocomplete: 'off', spellcheck: false, autocapitalize: 'off', enterKeyHint: 'search',
        'aria-label': 'Search files',
      });
      searchClear = iconBtn('x', 'Clear search', () => {
        searchQ = ''; searchInput.value = ''; searchResults = null; searchSeq++; searchClear.hidden = true; renderFilesBody();
      }, { cls: 'sm' });
      searchInput.addEventListener('input', () => {
        searchQ = searchInput.value.trim();
        searchClear.hidden = !searchQ;
        runSearchSoon();
      });
      searchBar = h('div', { class: 'searchbar' }, icon('search', { size: 18 }), searchInput, searchClear);
    }
    if (searchInput.value.trim() !== searchQ) searchInput.value = searchQ;
    searchClear.hidden = !searchQ;
    filesBody = h('div', { class: 'files-body' });
    setChildren(el, searchBar, filesBody);
    renderFilesBody();
  }

  /** Desktop: highlight explorer rows whose file is open in an editor tab. */
  function markOpenFiles() {
    if (!filesBody) return;
    const deckKeys = new Set(editorDeck ? editorDeck.keys : []);
    const act = editorDeck ? editorDeck.active : null;
    for (const row of filesBody.querySelectorAll('.file-row[data-path]')) {
      const key = fileKey(row.dataset.path);
      row.classList.toggle('is-open', deckKeys.has(key));
      row.classList.toggle('is-current', key === act);
    }
  }

  function fileKey(path) { return `file:${windowId}:${String(path).toLowerCase()}`; }

  function renderFilesBody() {
    if (!filesBody) return;
    if (searchQ) { renderSearchResults(); return; }
    const nodes = [];
    const folders = (wsInfo && wsInfo.folders) || [];
    if (folders.length > 1) {
      nodes.push(h('div', { class: 'chips folder-chips' }, folders.map((f) =>
        h('button', { type: 'button', class: ['chip', cwd && cwd.toLowerCase().startsWith(String(f.path).toLowerCase()) && 'active'], onClick: () => loadDir(f.path) },
          icon('folder', { size: 14 }), f.name || basename(f.path)))));
    }
    if (cwd) nodes.push(crumbs(cwd));
    if (filesState === 'loading' && !listing) nodes.push(spinner('Loading…'));
    else if (filesState === 'idle' && !listing && windowId) {
      // Nothing requested yet (offline, or the window just changed while hidden): never a blank pane.
      nodes.push(emptyState({ iconName: 'folder', title: conn.online ? 'Folder not loaded' : 'Offline', text: conn.online ? '' : 'Not connected to the PC.',
        action: btn('Retry', { small: true, onClick: () => loadDir(cwd) }) }));
    }
    else if (filesState === 'error') {
      nodes.push(emptyState({ iconName: 'alert', title: 'Couldn’t open folder', text: filesErr, tone: 'err',
        action: btn('Retry', { small: true, onClick: () => loadDir(cwd) }) }));
    } else if (listing) {
      const entries = listing.entries || [];
      const list = h('div', { class: ['list', 'file-list', filesState === 'loading' && 'busy'] });
      const segs = splitPath(cwd);
      if (segs.length > 1) {
        list.append(h('button', { type: 'button', class: 'file-row up', onClick: () => loadDir(dirname(cwd)) },
          h('span', { class: 'file-ico' }, icon('folderUp', { size: 18 })), h('span', { class: 'file-name' }, '..')));
      }
      if (!entries.length) list.append(h('div', { class: 'muted-note' }, 'This folder is empty.'));
      for (const e of entries) list.append(fileRow(e));
      nodes.push(list);
    } else if (!conn.online) nodes.push(h('div', { class: 'muted-note' }, 'Offline.'));
    setChildren(filesBody, nodes);
    markOpenFiles();
  }

  function crumbs(path) {
    const segs = splitPath(path);
    const el = h('nav', { class: 'crumbs', 'aria-label': 'Path' },
      iconBtn('home', 'Workspace root', () => loadDir(null), { cls: 'crumb-home sm' }),
      segs.map((s, i) => [
        h('span', { class: 'crumb-sep', 'aria-hidden': 'true' }, '/'),
        h('button', { type: 'button', class: ['crumb', i === segs.length - 1 && 'current'], onClick: () => loadDir(s.path) }, s.name),
      ]));
    requestAnimationFrame(() => { el.scrollLeft = el.scrollWidth; });
    return el;
  }

  function fileRow(e) {
    const full = joinPath(cwd, e.name);
    const isDir = e.type === 'dir';
    const meta = [];
    if (!isDir && e.size != null) meta.push(fmtBytes(e.size));
    if (e.mtime) meta.push(relTime(e.mtime));
    const row = h('div', { class: 'file-row-wrap' },
      h('button', {
        type: 'button', class: ['file-row', isDir && 'dir'], 'data-path': isDir ? null : full, title: full,
        onClick: () => (isDir ? loadDir(full) : e.type === 'symlink' ? openSymlink(full) : openFile(full)),
      },
      h('span', { class: 'file-ico' }, icon(isDir ? 'folder' : e.type === 'symlink' ? 'link2' : 'file', { size: 18 })),
      h('span', { class: 'file-name' }, e.name),
      h('span', { class: 'file-meta' }, meta.join(' · '))),
      iconBtn('more', 'More', () => fileMenu(full, e), { cls: 'row-more sm' }));
    return row;
  }

  async function openSymlink(full) {
    try {
      const r = await conn.vsc(windowId, 'fs.list', { path: full });
      listing = r; cwd = r.path; filesState = 'idle'; renderView('files');
    } catch { openFile(full); }
  }

  function fileMenu(full, e) {
    const isDir = e.type === 'dir';
    const folder = isWsWindow(windowId); // no VS Code behind it: only this app's editor
    actionSheet({
      title: e.name,
      subtitle: full,
      actions: [
        isDir
          ? { label: 'Open folder', iconName: 'folder', onSelect: () => loadDir(full) }
          : { label: isDesktop() ? 'Open in editor' : 'Open in phone editor', iconName: 'edit', onSelect: () => openFile(full) },
        !isDir && !folder && { label: 'Open on PC', iconName: 'external', onSelect: () => openOnPc(full) },
        isDir && { label: 'Terminal here', sub: folder ? 'New terminal of the PC in this folder' : 'New mirrored terminal in this folder', iconName: 'terminal', onSelect: () => terminalHere(full) },
        { label: 'Copy path', iconName: 'copy', onSelect: async () => toast((await copyText(full)) ? 'Path copied' : 'Copy failed') },
      ],
    });
  }

  function openFile(path, line, column) {
    if (!windowId) return;
    if (!isDesktop()) { phoneEditor = openEditor(editorCtx, { windowId, path, line, column }); return; }
    const deck = ensureDeck();
    const key = fileKey(path);
    const existing = deck.get(key);
    if (existing) {
      deck.activate(key);
      if (line && existing.api && existing.api.goTo) existing.api.goTo(line, column);
      return;
    }
    const wid = windowId;
    deck.open(key, {
      title: basename(path), iconName: 'fileCode', tooltip: path,
      build: (pane, hooks) => openEditor(editorCtx, {
        windowId: wid, path, line, column,
        embed: { host: pane, onClosed: hooks.onClosed },
        onDirty: hooks.setDirty,
        onTitle: (name, full) => hooks.setTitle(name, full),
      }),
    });
  }

  async function openOnPc(path, line, column) {
    try {
      await conn.vsc(windowId, 'editor.open', { path, line, column, preview: false });
      toast('Opened in VS Code', { type: 'ok', timeout: 1500 });
    } catch (err) { toastError(err, 'Open on PC failed'); }
  }

  async function terminalHere(folder) {
    try {
      // A folder opened in TermPocket: the terminal belongs to it (pty.create {ws}); a VS Code window
      // mirrors it.
      const params = isWsWindow(windowId)
        ? { cwd: folder, ws: windowId.slice(3), title: basename(folder) }
        : { cwd: folder, vscodeWindowId: windowId, title: basename(folder) };
      const s = await conn.request('pty.create', params, { timeout: 30000 });
      if (isDesktop() && app.openTerminalSession) app.openTerminalSession(s);
      else openTermView({ conn, vs, getSession: () => s, windowsPty: app.windowsPty }, { id: s.id, title: s.title });
    } catch (err) { toastError(err, 'Could not start terminal'); }
  }

  const runSearchSoon = debounce(() => runSearch(), 300);

  async function runSearch() {
    const q = searchQ;
    if (!q) { searchResults = null; renderFilesBody(); return; }
    const seq = ++searchSeq;
    searchState = 'loading';
    renderFilesBody();
    try {
      const r = await conn.vsc(windowId, 'fs.search', { query: q, max: 50 });
      if (seq !== searchSeq) return;
      searchResults = Array.isArray(r) ? r : [];
      searchState = 'idle';
    } catch (err) {
      if (seq !== searchSeq) return;
      searchState = 'error';
      searchResults = null;
      filesErr = err.message;
    }
    renderFilesBody();
  }

  function renderSearchResults() {
    const roots = ((wsInfo && wsInfo.folders) || []).map((f) => f.path);
    if (searchState === 'loading' && !searchResults) { setChildren(filesBody, spinner('Searching…')); return; }
    if (searchState === 'error') { setChildren(filesBody, emptyState({ iconName: 'alert', title: 'Search failed', text: filesErr, tone: 'err' })); return; }
    if (!searchResults) { setChildren(filesBody); return; }
    if (!searchResults.length) { setChildren(filesBody, emptyState({ iconName: 'search', title: 'No matches', text: `No file names contain “${searchQ}”.` })); return; }
    setChildren(filesBody,
      h('div', { class: 'list-caption' }, `${searchResults.length}${searchResults.length >= 50 ? '+' : ''} files`),
      h('div', { class: ['list', 'file-list', searchState === 'loading' && 'busy'] }, searchResults.map((p) => {
        const rel = relPath(p, roots);
        return h('div', { class: 'file-row-wrap' },
          h('button', { type: 'button', class: 'file-row', onClick: () => openFile(p) },
            h('span', { class: 'file-ico' }, icon('file', { size: 18 })),
            h('span', { class: 'file-name' }, basename(p)),
            h('span', { class: 'file-meta mono' }, dirname(rel) === rel ? '' : dirname(rel))),
          isWsWindow(windowId) ? null : iconBtn('external', 'Open on PC', () => openOnPc(p), { cls: 'row-more sm' }));
      })));
  }

  /* Tabs ----------------------------------------------------------------- */

  function renderTabs(el = content) {
    const nodes = [];
    if (active && active.path) {
      nodes.push(h('button', { type: 'button', class: 'active-editor', onClick: () => openFile(active.path, active.line, active.column) },
        h('span', { class: 'active-label' }, 'Active editor'),
        h('span', { class: 'active-file' }, icon('fileCode', { size: 18 }), h('span', { class: 'ellipsis' }, basename(active.path)),
          h('span', { class: 'mono active-pos' }, `${active.line || 1}:${active.column || 1}`)),
        active.selectionText ? h('span', { class: 'active-sel mono' }, String(active.selectionText).slice(0, 200)) : null));
    }
    const folder = isWsWindow(windowId); // the folder's tabs in TermPocket (its shared state), not VS Code's
    if (!tabs) nodes.push(tabsErr ? emptyState({ iconName: 'alert', title: 'Couldn’t load tabs', text: tabsErr, tone: 'err', action: btn('Retry', { small: true, onClick: loadTabs }) }) : spinner('Loading tabs…'));
    else if (!tabs.length) {
      nodes.push(emptyState({
        iconName: 'layers', title: 'No open editors',
        text: folder ? `Files open in TermPocket on ${app.machineName()} show up here.` : 'Files you open in VS Code show up here.',
      }));
    } else {
      const groups = new Map();
      for (const t of tabs) {
        const g = t.group ?? 0;
        if (!groups.has(g)) groups.set(g, []);
        groups.get(g).push(t);
      }
      for (const [g, list] of groups) {
        if (groups.size > 1) nodes.push(h('div', { class: 'list-caption' }, `Group ${g}`));
        nodes.push(h('div', { class: 'list file-list' }, list.map((t) => h('div', { class: 'file-row-wrap' },
          h('button', {
            type: 'button', class: ['file-row', t.isActive && 'is-active'], disabled: !t.path,
            // A folder's tab opens where the PC's editor is (its line from the shared view state).
            onClick: () => t.path && openFile(t.path, t.line, t.column),
          },
          h('span', { class: 'file-ico' }, icon(t.path ? 'fileCode' : 'layers', { size: 18 })),
          h('span', { class: 'file-name' }, t.label || basename(t.path || '')),
          h('span', { class: 'file-meta' },
            t.isDirty ? h('span', { class: 'dirty-dot', title: 'Unsaved' }) : null,
            t.isPinned ? icon('pin', { size: 14 }) : null,
            t.path ? h('span', { class: 'mono' }, basename(dirname(t.path))) : 'not a file')),
          t.path ? iconBtn('more', 'Tab actions', () => tabMenu(t), { cls: 'row-more sm' }) : null))));
      }
    }
    setChildren(el, h('div', { class: 'tabs-body' }, nodes));
  }

  function tabMenu(t) {
    // A folder opened in TermPocket has no VS Code behind it: the PC-only actions are left out.
    const vscode = !isWsWindow(windowId);
    actionSheet({
      title: t.label,
      subtitle: t.path,
      actions: [
        { label: isDesktop() ? 'Open in editor' : 'Open in phone editor', iconName: 'edit', onSelect: () => openFile(t.path, t.line, t.column) },
        vscode && { label: 'Show on PC', iconName: 'external', onSelect: () => openOnPc(t.path) },
        vscode && t.isDirty && { label: 'Save on PC', iconName: 'save', onSelect: async () => {
          try { await conn.vsc(windowId, 'editor.save', { path: t.path }); toast('Saved', { type: 'ok' }); } catch (err) { toastError(err, 'Save failed'); }
        } },
        vscode && { label: 'Close tab on PC', iconName: 'x', danger: true, onSelect: async () => {
          try { await conn.vsc(windowId, 'editor.close', { path: t.path }); loadTabs(); } catch (err) { toastError(err, 'Close failed'); }
        } },
        !vscode && { label: 'Copy path', iconName: 'copy', onSelect: async () => toast((await copyText(t.path)) ? 'Path copied' : 'Copy failed') },
      ],
    });
  }

  /* Problems ------------------------------------------------------------- */

  function renderProblems(el = content) {
    const filterSeg = segmented([
      { value: 'all', label: 'All' },
      { value: 'error', label: 'Errors' },
      { value: 'warning', label: 'Warnings' },
    ], problemsFilter, (v) => { problemsFilter = v; renderView('problems'); }, { cls: 'seg-sm' });
    const head = h('div', { class: 'sub-head' }, filterSeg.el, iconBtn('refresh', 'Refresh problems', () => loadProblems(), { cls: 'sm' }));
    let body;
    if (!problems) {
      body = problemsErr
        ? emptyState({ iconName: 'alert', title: 'Couldn’t load problems', text: problemsErr, tone: 'err', action: btn('Retry', { small: true, onClick: () => loadProblems() }) })
        : spinner('Loading problems…');
    } else {
      const list = problems.filter((d) => problemsFilter === 'all' || d.severity === problemsFilter);
      if (!list.length) {
        body = emptyState({ iconName: 'checkCircle', title: problemsFilter === 'all' ? 'No problems' : `No ${problemsFilter}s`, text: 'The workspace is clean.', tone: 'ok' });
      } else {
        const byFile = new Map();
        for (const d of list) {
          if (!byFile.has(d.path)) byFile.set(d.path, []);
          byFile.get(d.path).push(d);
        }
        body = h('div', { class: 'problems' }, [...byFile].map(([path, items]) => h('div', { class: 'problem-file' },
          h('div', { class: 'problem-file-head' },
            icon('fileCode', { size: 16 }), h('span', { class: 'ellipsis' }, basename(path)),
            h('span', { class: 'problem-dir mono ellipsis', title: dirname(path) }, relPath(dirname(path), ((wsInfo && wsInfo.folders) || []).map((f) => f.path))),
            pill(String(items.length), items.some((x) => x.severity === 'error') ? 'err' : items.some((x) => x.severity === 'warning') ? 'warn' : 'info')),
          items.map((d) => h('button', { type: 'button', class: ['problem', d.severity], onClick: () => openFile(path, d.line, d.column) },
            h('span', { class: 'sev-ico' }, icon(d.severity === 'error' ? 'errorCircle' : d.severity === 'warning' ? 'alert' : 'info', { size: 16 })),
            h('span', { class: 'problem-text' },
              h('span', { class: 'problem-msg' }, d.message),
              h('span', { class: 'problem-meta mono' },
                `${d.line}:${d.column}`,
                d.source ? `  ${d.source}` : '',
                d.code != null && d.code !== '' ? `(${typeof d.code === 'object' ? (d.code.value ?? '') : d.code})` : '')))))));
        if (problems.length >= 500) body.append(h('div', { class: 'muted-note' }, 'Showing the first 500 problems.'));
      }
    }
    setChildren(el, head, body);
  }

  /* Commands ------------------------------------------------------------- */

  let cmdInput = null;
  let cmdResults = null;
  const loadCommandsSoon = debounce(() => loadCommands(), 280);

  function renderCommands(el = content) {
    if (!cmdInput) {
      cmdInput = h('input', {
        class: 'input search-input mono', type: 'search', placeholder: 'Filter commands, e.g. git.',
        autocomplete: 'off', spellcheck: false, autocapitalize: 'off', enterKeyHint: 'search',
        'aria-label': 'Filter commands',
      });
      cmdInput.addEventListener('input', () => { cmdFilter = cmdInput.value.trim(); loadCommandsSoon(); });
      cmdInput.addEventListener('keydown', (e) => {
        if (e.key === 'Enter' && cmdFilter && cmdList && cmdList.includes(cmdFilter)) runCommand(cmdFilter);
      });
    }
    cmdResults = h('div', { class: 'cmd-results' });
    const recent = store.get('recentCommands', []);
    setChildren(el,
      h('div', { class: 'searchbar' }, icon('command', { size: 18 }), cmdInput),
      !cmdFilter ? h('div', { class: 'quick-cmds' },
        h('div', { class: 'list-caption' }, 'Quick'),
        h('div', { class: 'chips' }, QUICK_COMMANDS.map((c) => h('button', { type: 'button', class: 'chip', title: c.id, onClick: () => runCommand(c.id, undefined, c) }, c.label))),
        recent.length ? h('div', { class: 'list-caption' }, 'Recent') : null,
        recent.length ? h('div', { class: 'chips' }, recent.map((id) => h('button', { type: 'button', class: 'chip mono', onClick: () => runCommand(id) }, id))) : null) : null,
      cmdResults);
    renderCommandResults();
  }

  function renderCommandResults() {
    if (!cmdResults || !where('commands')) return;
    if (cmdState === 'loading' && !cmdList) { setChildren(cmdResults, spinner('Loading commands…')); return; }
    if (cmdState === 'error') {
      setChildren(cmdResults, emptyState({ iconName: 'alert', title: 'Couldn’t load commands', text: cmdErr, tone: 'err',
        action: btn('Retry', { small: true, onClick: () => loadCommands() }) }));
      return;
    }
    if (!cmdList) { setChildren(cmdResults); return; }
    if (!cmdList.length) { setChildren(cmdResults, emptyState({ iconName: 'command', title: 'No commands match', text: cmdFilter })); return; }
    setChildren(cmdResults,
      h('div', { class: 'list-caption' }, `${cmdList.length}${cmdList.length >= 300 ? '+' : ''} commands`),
      h('div', { class: ['list', 'cmd-list', cmdState === 'loading' && 'busy'] }, cmdList.map((id) => h('div', { class: 'file-row-wrap' },
        h('button', { type: 'button', class: 'file-row cmd-row', onClick: () => runCommand(id) },
          h('span', { class: 'file-ico' }, icon('command', { size: 16 })),
          h('span', { class: 'file-name mono' }, id)),
        iconBtn('more', 'Run with arguments', () => runWithArgs(id), { cls: 'row-more sm' })))));
  }

  async function runWithArgs(id) {
    const text = await promptDialog({
      title: 'Run with arguments', message: `${id}\nArguments as a JSON array, e.g. ["value", 1]`,
      value: '[]', mono: true, confirmText: 'Run',
      validate: (v) => { try { return Array.isArray(JSON.parse(v)) ? null : 'Must be a JSON array'; } catch { return 'Invalid JSON'; } },
    });
    if (text == null) return;
    runCommand(id, JSON.parse(text));
  }

  async function runCommand(id, args, meta) {
    if (!windowId) return;
    if (meta && meta.confirm) {
      const ok = await confirmDialog({ title: `${meta.label}?`, message: id, confirmText: 'Run' });
      if (!ok) return;
    }
    const recent = store.get('recentCommands', []).filter((x) => x !== id);
    recent.unshift(id);
    store.set('recentCommands', recent.slice(0, 8));
    try {
      const r = await conn.vsc(windowId, 'commands.run', args ? { command: id, args } : { command: id });
      const result = r ? r.result : undefined;
      if (result === undefined || result === null || result === '') toast(`Ran ${id}`, { type: 'ok', timeout: 1600 });
      else {
        const text = typeof result === 'string' ? result : JSON.stringify(result, null, 2);
        sheet({ title: 'Command result', subtitle: id, content: h('pre', { class: 'result-pre mono' }, text) });
      }
    } catch (err) { toastError(err, id); }
    if (!cmdFilter && where('commands')) renderView('commands');
  }

  /* Save all ------------------------------------------------------------- */

  async function saveAll() {
    if (!windowId) return;
    try {
      await conn.vsc(windowId, 'editor.save', {});
      toast('All files saved', { type: 'ok' });
      if (where('tabs')) loadTabs();
    } catch (err) { toastError(err, 'Save all failed'); }
  }

  /* ------------------------------------------- always-on: the copy on another computer (step 2) */
  // Only with app.machines (the saved computers: app.js / machines.js); without it nothing here acts.
  // While connected, this computer's open folder (store termpocket.code.folder.<id>; also
  // app.codeFolder(id)) and its sync.links (termpocket.links.<id>, slimmed: no key, code or secret)
  // are kept. When the page's computer is offline (a 4503 close from the relay, or its health says
  // offline) and another saved computer that is online has a copy of that folder (alwayson.js
  // findCopy over the two cached link lists): "<PC> is offline. Open the copy on <Mac> (updated 3 min
  // ago)." [Open]. With the Code tab shown, after 30 s offline as seen by this page, nothing typed for
  // 3 s, nothing unsaved and "Move to <Mac> when <PC> goes offline" on (termpocket.alwayson.move,
  // default on), it opens it by itself, once per outage (termpocket.alwayson.moved). Open = back up the
  // workbench (at most 2 s), then app.machines.switchTo(<Mac>, {reason: 'offline', from, path}): the
  // page reloads on that computer. On boot the switch record (termpocket.switch) is read once and the
  // folder opened here (the Code tab's own note of the copy, else the path mapped through the links;
  // on the way back the path as it is): "You are on the copy on <Mac>. <PC> is offline."; while <PC> is away
  // (termpocket.alwayson.from) its health is watched: "<PC> is back." [Open on <PC>], never by itself.
  // Desktop layout: workbench notifications; phone layout: a bar above the files.
  const aoIcon = h('span', { class: 'code-ao-icon', 'aria-hidden': 'true' });
  const aoText = h('span', { class: 'offline-text' });
  const aoBtn = h('button', { type: 'button', class: 'offline-retry', hidden: true });
  const aoClose = iconBtn('x', 'Close', () => aoDismiss(), { cls: 'sm', size: 16 });
  const aoBarEl = h('div', { class: 'offline-bar code-ao-bar', role: 'status', hidden: true }, aoIcon, aoText, aoBtn, aoClose);
  aoText.style.whiteSpace = 'normal';
  aoBtn.style.flex = 'none';
  aoClose.style.color = 'inherit';
  aoBarEl.style.borderRadius = '10px';
  aoBarEl.style.marginBottom = '10px';
  side.insertBefore(aoBarEl, top);
  let aoBarRun = null;      // the bar's button
  aoBtn.addEventListener('click', () => { const fn = aoBarRun; if (fn) fn(); });
  let aoBar = null;         // shown: {key, text, icon, tone?, action?: {label, run}, dismiss?, until?}
  let aoWbNote = null;      // {key, w, n}: the workbench notification that shows it
  let aoNote = null;        // a passing note (after a switch), shaped like aoBar
  let aoNoteSeq = 0;
  let aoSeenAt = 0;         // when this page saw its computer go offline (0: it does not)
  let aoTypedAt = 0;        // the last key typed on this page
  let aoTimer = 0;
  let aoGoing = false;      // a switch is being prepared
  let aoSubscribed = false;
  let aoBootDone = false;
  let aoBoot = null;        // {rec, note}: the switch to finish on this computer
  for (const type of ['keydown', 'input']) {
    document.addEventListener(type, () => { aoTypedAt = Date.now(); }, { capture: true, passive: true });
  }

  function aoMachines() {
    const m = app.machines;
    return m && typeof m === 'object' && typeof m.current === 'function' && typeof m.switchTo === 'function' ? m : null;
  }
  function aoTry(fn, def) {
    try { const v = fn(); return v === undefined || v === null ? def : v; } catch { return def; }
  }
  /** The computer this page is on (app.machines.current(), else the connected one). */
  function aoCurrent() {
    const m = aoMachines();
    const id = m ? aoTry(() => m.current(), '') : '';
    return (typeof id === 'string' && id) || machineId() || '';
  }
  function aoList() {
    const m = aoMachines();
    const list = m && typeof m.list === 'function' ? aoTry(() => m.list(), []) : [];
    return Array.isArray(list) ? list.filter((e) => e && typeof e === 'object' && typeof e.id === 'string' && e.id) : [];
  }
  function aoHealth(id) {
    const m = aoMachines();
    const v = m && id && typeof m.health === 'function' ? aoTry(() => m.health(id), null) : null;
    return v && typeof v === 'object' ? v : null;
  }
  /** A saved computer's name ('' when not known). */
  function aoName(id) {
    const e = aoList().find((x) => x.id === id);
    if (e && typeof e.name === 'string' && e.name.trim()) return e.name.trim();
    return id && id === machineId() && conn.info && typeof conn.info.hostname === 'string' ? conn.info.hostname : '';
  }
  function aoFolder(id) {
    const v = id ? store.get(webFolderKey(id), null) : null;
    return v && typeof v === 'object' && typeof v.path === 'string' && v.path ? v : null;
  }
  function aoFolderPath(id) {
    const f = aoFolder(id);
    return f ? f.path : null;
  }
  function aoLinks(id) {
    const v = id ? store.get(webLinksKey(id), null) : null;
    return v && typeof v === 'object' && Array.isArray(v.links) ? v.links : null;
  }
  function ssGet(key) { try { return sessionStorage.getItem(key); } catch { return null; } }
  function ssJson(key) {
    const v = ssGet(key);
    if (!v) return null;
    try { const o = JSON.parse(v); return o && typeof o === 'object' && !Array.isArray(o) ? o : null; } catch { return null; }
  }
  function ssSet(key, value) {
    try { sessionStorage.setItem(key, typeof value === 'string' ? value : JSON.stringify(value)); } catch { /* storage unavailable */ }
  }
  function ssDel(key) { try { sessionStorage.removeItem(key); } catch { /* storage unavailable */ } }

  /** A folder shown here (its workspace.info): this computer's open folder, for its copy elsewhere. */
  function aoRemember(info) {
    const id = machineId();
    if (!aoMachines() || !id || !info || typeof info !== 'object' || info.missing === true) return;
    const ws = validWs(info.ws || info.id);
    const f0 = Array.isArray(info.folders) && info.folders[0] && typeof info.folders[0].path === 'string' ? info.folders[0].path : '';
    const r0 = Array.isArray(info.roots) && typeof info.roots[0] === 'string' ? info.roots[0] : '';
    const path = f0 || r0;
    if (!path || !ws) return;
    store.set(webFolderKey(id), { path, name: String(info.name || folderName(path) || ''), ws, at: Date.now() });
  }

  /** This computer's sync.links (with auto-sync), kept for the copies; without ws: no folder room joined. */
  function aoKeepLinks() {
    const id = machineId();
    if (!aoMachines() || !id || !conn.online || !conn.has('syncAuto')) return;
    conn.request('sync.links', {}, { timeout: 15000 }).then((r) => {
      if (machineId() === id) store.set(webLinksKey(id), { at: Date.now(), links: slimLinks(r) });
    }, (err) => console.warn('[termpocket] always-on: sync.links failed', err && err.message));
  }
  const aoKeepLinksSoon = debounce(() => aoKeepLinks(), 3000);

  /**
   * The page's computer is offline, as this page sees it: a 4503 close from the relay, or its health
   * says offline (then it stays offline through other drops). Online (connected, or its health says
   * so) ends the outage.
   */
  function aoOffline(cur) {
    const mine = !machineId() || machineId() === cur;
    if (conn.online && mine) { aoOutageOver(cur); return false; }
    if (conn.status === STATUS.UNAUTHORIZED) return false;
    const h = aoHealth(cur);
    const refused = !conn.online && !!conn.lastClose && conn.lastClose.code === 4503;
    if (!refused && h && h.online === true) { aoOutageOver(cur); return false; }
    if (refused || (h && h.online === false)) {
      if (!aoSeenAt) aoSeenAt = Date.now();
      return true;
    }
    return aoSeenAt > 0;
  }

  /** The outage of computer `id` is over: the 30 s count and the once-per-outage guard start again. */
  function aoOutageOver(id) {
    if (id && id === aoCurrent()) aoSeenAt = 0;
    const g = ssJson(WEB_MOVED_KEY);
    if (g && g.pc === id) ssDel(WEB_MOVED_KEY);
  }

  /** Unsaved edits, an open phone editor or a workbench dialog: never moved by itself. */
  function aoBusy() {
    if (srv) return true; // on the server copy: only the user leaves it
    if (phoneEditor && !phoneEditor.closed) return true;
    if (dirtyCount(wb) > 0 || wbHost.querySelector('.wb-dialog, .wb-qi')) return true;
    try { return anyEditorDirty(); } catch { return false; }
  }

  /** The copy of this computer's open folder on a saved computer that is online → {to, toName, copy, pcPath} or null. */
  function aoFindOffer(cur) {
    const folder = aoFolder(cur);
    if (!folder) return null;
    const fromLinks = aoLinks(cur);
    for (const e of aoList()) {
      if (e.id === cur || e.online !== true) continue;
      const copy = findCopy({ path: folder.path, ws: validWs(folder.ws), fromId: cur, toId: e.id, fromLinks, toLinks: aoLinks(e.id) });
      if (copy) return { to: e.id, toName: aoName(e.id), copy, pcPath: folder.path };
    }
    return null;
  }

  /** Look again: the offer (and the move by itself), the way back, a passing note. */
  function aoUpdate() {
    clearTimeout(aoTimer);
    aoTimer = 0;
    if (!aoMachines()) { aoShow(null); return; }
    const cur = aoCurrent();
    const now = Date.now();
    if (srv) { srvUpdate(now); return; } // on the server copy: the computer that is on again
    const offline = aoOffline(cur);
    const offer = offline ? aoFindOffer(cur) : null;
    const guard = ssJson(WEB_MOVED_KEY);
    const act = offlineAction({
      offline, seenAt: aoSeenAt, now, copy: offer,
      shown: visible && document.visibilityState === 'visible',
      auto: store.get(WEB_MOVE_KEY, true) !== false,
      typedAt: aoTypedAt, moved: !!guard && guard.pc === cur, busy: aoBusy(),
    });
    let wait = act.wait == null ? Infinity : act.wait;
    // The way back: this page is here because `from` was offline.
    let from = ssGet(WEB_FROM_KEY);
    if (from && from === cur) { ssDel(WEB_FROM_KEY); from = null; }
    const fh = from ? aoHealth(from) : null;
    if (from && fh && fh.online === true) aoOutageOver(from);
    if (act.bar === 'offer') {
      const pc = aoName(cur) || app.machineName();
      aoShow({
        key: `offer:${offer.to}:${offer.copy.ws || offer.copy.path || offer.copy.top}`, icon: 'wifiOff', tone: 'warn',
        text: offerText(pc, offer.toName, updatedAgo(offer.copy.at, now)),
        action: { label: 'Open', run: () => aoOpenCopy(offer, false) },
      });
    } else if (backOffer(from, cur, fh)) {
      const name = aoName(from) || 'The PC';
      aoShow({ key: `back:${from}`, icon: 'info', text: backText(name), action: { label: openOnText(name), run: () => aoBack(from) }, dismiss: true });
    } else if (aoNote && aoNote.until > now) {
      aoShow(aoNote);
      wait = Math.min(wait, aoNote.until - now);
    } else {
      aoNote = null;
      // Every computer is off (step 3): the server copy, or how to get it.
      aoShow(!offer ? srvOfferBar(cur, offline) : null);
    }
    if (act.move) aoOpenCopy(offer, true);
    if (offline || from) wait = Math.min(wait, 15000); // health, the copy's age
    if (Number.isFinite(wait)) aoTimer = setTimeout(aoUpdate, Math.max(250, wait + 50));
  }

  /** Show `s` (null: nothing): the bar of the phone layout, or a workbench notification (desktop layout). */
  function aoShow(s) {
    aoBar = s || null;
    aoBarEl.hidden = !aoBar;
    aoBarRun = aoBar && aoBar.action ? aoBar.action.run : null;
    if (aoBar) {
      setChildren(aoIcon, icon(aoBar.icon || 'info', { size: 16 }));
      aoText.textContent = aoBar.text;
      aoBtn.hidden = !aoBar.action;
      aoBtn.textContent = aoBar.action ? aoBar.action.label : '';
      aoClose.hidden = !aoBar.dismiss;
    }
    const w = aoBar && visible && wbActive() ? wb : null;
    const key = w ? aoBar.key : null;
    if (aoWbNote && (aoWbNote.key !== key || aoWbNote.w !== w)) {
      try { aoWbNote.n.close(); } catch { /* gone */ }
      aoWbNote = null;
    }
    if (!key || aoWbNote) return;
    const shown = aoBar;
    try {
      const n = w.notify(shown.text, {
        severity: shown.tone === 'warn' ? 'warning' : 'info',
        timeout: shown.until ? Math.max(1000, shown.until - Date.now()) : 10 * 60 * 1000,
        actions: shown.action ? [{ label: shown.action.label, run: () => shown.action.run() }] : [],
      });
      aoWbNote = { key, w, n };
    } catch (err) { console.warn('[termpocket] always-on notice', err); }
  }

  /** A passing note: 6 s (15 s with a button). When the Code tab is not shown: a toast. */
  function aoSay(text, { action = null, tone = 'info' } = {}) {
    const life = action ? 15000 : BOOT_NOTE_MS;
    if (!visible) {
      toast(text, { type: tone === 'warn' ? 'warn' : 'info', timeout: life, action: action ? { label: action.label, onClick: () => action.run() } : undefined });
      return;
    }
    aoNote = { key: `note:${++aoNoteSeq}`, text, icon: tone === 'warn' ? 'alert' : 'info', tone, action, dismiss: true, until: Date.now() + life };
    aoUpdate();
  }

  /** The bar's X: the way back is not wanted (the page stays here), or a note was read. */
  function aoDismiss() {
    const b = aoBar;
    if (!b) return;
    if (b.key.startsWith('back:')) ssDel(WEB_FROM_KEY);
    if (b.key.startsWith('srv:')) ssSet(`${SRV_KEY}.seen.${b.key}`, '1'); // the step 3 notes: once a session
    if (aoNote && b.key === aoNote.key) aoNote = null;
    aoUpdate();
  }

  /** Back up the workbench (hot exit, its state) before the page goes: at most 2 s. */
  function aoSettle() {
    const w = wb;
    if (!w) return Promise.resolve();
    return Promise.race([settleWb(w), new Promise((resolve) => { setTimeout(resolve, 2000); })]);
  }

  /**
   * Switch the page to computer `to` after the backup (app.machines.switchTo reloads it there). note:
   * the folder to open there (the Code tab's own note, termpocket.alwayson.open); still(): asked again
   * after the backup (a move by itself); ready(): runs just before the switch.
   */
  async function aoSwitch(to, hint, note, { still = null, ready = null } = {}) {
    const m = aoMachines();
    if (!m || aoGoing) return;
    aoGoing = true;
    try {
      await aoSettle();
      if (still && !still()) return;
      if (ready) ready();
      ssSet(WEB_OPEN_KEY, { ...note, to, at: Date.now() });
      // app.js's switch asks first about unsaved edits that are not backed up (a reload drops them).
      const viaApp = typeof app.switchComputer === 'function';
      const r = viaApp ? await app.switchComputer(to, hint) : await m.switchTo(to, hint);
      if (r === false && viaApp) { ssDel(WEB_OPEN_KEY); return; } // kept here: app.js said why
      if (r === false) throw new Error('this browser is not paired with it');
    } catch (err) {
      ssDel(WEB_OPEN_KEY);
      aoSay(`Could not switch to ${aoName(to) || 'that computer'}: ${err && err.message ? err.message : String(err)}`, { tone: 'warn' });
    } finally {
      aoGoing = false;
    }
  }

  /** [Open], or the move by itself: the copy on the other computer. */
  function aoOpenCopy(offer, auto) {
    const cur = aoCurrent();
    if (!offer || !cur) return;
    const c = offer.copy;
    const there = c.path || c.top || null;
    aoSwitch(offer.to, { reason: 'offline', from: cur, path: there || offer.pcPath }, { path: there, ws: c.ws || null, auto: !!auto }, {
      still: auto ? () => visible && aoOffline(cur) && !aoBusy() && Date.now() - aoTypedAt >= TYPING_GUARD_MS : null,
      ready: auto ? () => ssSet(WEB_MOVED_KEY, { pc: cur, at: Date.now() }) : null,
    });
  }

  /** [Open on <PC>]: back to `from`, in the same folder there (mapped back through the links) when known. */
  function aoBack(from) {
    const cur = aoCurrent();
    const here = aoFolder(cur);
    const c = here ? findCopy({ path: here.path, ws: validWs(here.ws), fromId: cur, toId: from, fromLinks: aoLinks(cur), toLinks: aoLinks(from) }) : null;
    const theirs = aoFolder(from);
    const path = (c && (c.path || c.top)) || (theirs ? theirs.path : null);
    aoSwitch(from, { reason: 'back', from: cur, path }, { path, ws: (c && c.ws) || null, auto: false });
  }

  /** app.machines is there: follow its changes, and finish a switch that brought the page here. */
  function aoInit() {
    const m = aoMachines();
    if (!m) return;
    if (!aoSubscribed) {
      aoSubscribed = true;
      if (typeof m.onChange === 'function') aoTry(() => m.onChange(() => aoUpdate()), null);
    }
    aoReadBoot();
    aoOpenBoot().catch((err) => console.warn('[termpocket] always-on: the folder after the switch', err));
  }

  /** The switch record (app.machines.switchTo), read once: what to open here, and who this page left offline. */
  function aoReadBoot() {
    if (aoBootDone) return;
    aoBootDone = true;
    const cur = aoCurrent();
    const rec = readSwitch(ssGet(SWITCH_KEY), { current: cur });
    ssDel(SWITCH_KEY);
    const note = ssJson(WEB_OPEN_KEY);
    ssDel(WEB_OPEN_KEY);
    if (rec && rec.reason === 'offline' && rec.from) ssSet(WEB_FROM_KEY, rec.from);
    else if (rec) ssDel(WEB_FROM_KEY);
    if (rec && rec.reason !== 'user') aoBoot = { rec, note };
  }

  /** Once connected (and the file services known): open the switch's folder here, then say where the page is. */
  async function aoOpenBoot() {
    const b = aoBoot;
    if (!b || !conn.online) return; // again on ready
    aoBoot = null;
    await featuresKnown();
    if (!conn.online) { aoBoot = b; return; }
    const cur = aoCurrent();
    const here = aoName(cur) || app.machineName();
    const { rec } = b;
    const note = b.note && b.note.to === cur ? b.note : null;
    const fromName = (rec.from && aoName(rec.from)) || 'The PC';
    let hereLinks = aoLinks(cur);
    if (conn.has('syncAuto')) {
      try {
        hereLinks = slimLinks(await conn.request('sync.links', {}, { timeout: 15000 }));
        if (machineId()) store.set(webLinksKey(machineId()), { at: Date.now(), links: hereLinks });
      } catch { /* the kept ones */ }
    }
    const targets = bootTargets({
      rec, note, current: cur, hereLinks,
      fromFolder: rec.from ? aoFolder(rec.from) : null, fromLinks: rec.from ? aoLinks(rec.from) : null,
    });
    let opened = false;
    for (const t of hasFolders() ? targets : []) {
      let info = null;
      try {
        info = t.ws ? await conn.request('workspace.info', { ws: t.ws }, { timeout: 30000 }) : await openWorkspace(conn, t.path);
      } catch { info = null; }
      const ws = info && typeof info === 'object' && info.missing !== true ? validWs(info.ws || info.id) : null;
      if (!ws) continue;
      await aoShowFolder(ws);
      opened = true;
      break;
    }
    if (note && note.srv) {
      // Back from the server copy (step 3): where its changes are.
      if (!opened && targets.length) aoSay(notFoundText(here), { tone: 'warn' });
      else srvAfterLeave(note.srv, here);
      return;
    }
    if (rec.reason === 'back') {
      if (opened || !targets.length) aoSay(backOnText(here));
      else aoSay(notFoundText(here), { tone: 'warn' });
      return;
    }
    if (!opened) { aoSay(notFoundText(here), { tone: 'warn' }); return; }
    const auto = store.get(WEB_MOVE_KEY, true) !== false;
    let action = null;
    if (auto && note && note.auto === true) {
      action = { label: 'Don\u2019t move by itself', run: () => { store.set(WEB_MOVE_KEY, false); aoSay(ASK_FIRST_TEXT); } };
    } else if (!auto) {
      action = { label: 'Move by itself next time', run: () => { store.set(WEB_MOVE_KEY, true); aoSay(moveOnText(fromName)); } };
    }
    aoSay(onCopyText(here, fromName), { action });
  }

  /** Folder `ws` (opened on this computer) in the Code tab, as if chosen here: published as its focus. */
  async function aoShowFolder(ws) {
    // The computer's own focus first, so this choice is the newer one.
    if (hasFocus()) await withTimeout(refreshFocus(), 4000).catch(() => null);
    if (wbActive()) await chooseWbFolder(ws);
    else selectWindow(`ws:${ws}`);
  }

  /* ------------------------------------------- always-on: the server copy (step 3) */
  // Only with app.srvCopy (app.js) and this browser set up (localStorage termpocket.vault, written by
  // the Server copy panel). The copy (wb/srvcopy.js) is the one of app.js; the workbench is built on
  // wb/source-server.js; the computers' saved terminals are the panel of wb/srvterm.js.
  let srvCopyNow = null;    // the copy the workbench uses
  let srvOpened = null;     // copy.open(): {group, tag, entry, tree}
  let srvCarry = null;      // unsaved editors carried in: {from, items:[{path, content, baseHash}]}
  let srvEntering = false;
  let srvLeaving = false;
  let srvOffs = [];
  let srvTerm = null;
  let srvCheck = { ok: false, at: 0, busy: null };
  let srvRekeyAt = 0;       // the "new sync key" note: at most every 10 min
  let srvRevokedAt = 0;     // "no longer accepts this browser": the same
  const srvErr = (err) => (err && err.message ? err.message : String(err));

  /** The session's record of the server copy ({group, tag}), or null. */
  function srvRead() {
    try {
      const o = JSON.parse(sessionStorage.getItem(SRV_KEY) || 'null');
      return o && typeof o === 'object' && typeof o.group === 'string' && o.group ? { group: o.group, tag: typeof o.tag === 'string' ? o.tag : null } : null;
    } catch { return null; }
  }
  /** This browser is set up for the server copy, and this app.js has it. */
  const srvSetUp = () => typeof app.srvCopy === 'function' && lsGet(SRV_FLAG_KEY) === '1';
  async function srvGetCopy() {
    if (!srvSetUp()) return null;
    try { return (await app.srvCopy()) || null; } catch (err) { console.warn('[termpocket] server copy', srvErr(err)); return null; }
  }
  function srvSetMode(on) {
    app.srvMode = !!on;
    try { if (typeof app.renderStatus === 'function') app.renderStatus(); } catch { /* ignore */ }
  }
  /** Out of server mode (the record is dropped; the workbench is rebuilt by the caller). */
  function srvDrop() {
    srv = null;
    srvFromBoot = false;
    ssDel(SRV_KEY);
    srvSetMode(false);
  }
  function srvUnwire() {
    for (const off of srvOffs.splice(0)) { try { off(); } catch { /* ignore */ } }
    if (srvTerm) { try { srvTerm.dispose(); } catch { /* ignore */ } srvTerm = null; }
  }

  /** The server copy can be offered: set up, the relay has it (web:1), at least one project (GET /vault at most every 5 min). */
  function srvCheckSoon() {
    if (srvCheck.busy || Date.now() - srvCheck.at < 5 * 60 * 1000) return;
    // Never a vault read for a page nobody looks at (aoUpdate runs every 15 s while offline).
    if (typeof document !== 'undefined' && document.visibilityState === 'hidden') return;
    srvCheck.busy = (async () => {
      let ok = false;
      try {
        const copy = await srvGetCopy();
        if (copy) {
          await copy.refresh();
          ok = copy.web !== false && copy.projects().length > 0;
        }
      } catch { ok = false; }
      srvCheck = { ok, at: Date.now(), busy: null };
      if (ok) aoUpdate();
    })();
  }

  /** The bar when every saved computer is off (the page's one as aoOffline sees it): the offer, else how to get it. */
  function srvOfferBar(cur, offline) {
    if (typeof app.srvCopy !== 'function' || !offline || conn.online) return null;
    const list = aoList();
    if (!list.length || list.some((e) => e.online === true)) return null;
    const seen = (key) => ssGet(`${SRV_KEY}.seen.${key}`) === '1';
    if (!srvSetUp()) {
      if (lsGet(SRV_OFFER_KEY) !== '1' || seen('srv:setup')) return null;
      return { key: 'srv:setup', icon: 'info', text: srvSetupNote(), dismiss: true };
    }
    srvCheckSoon();
    if (!srvCheck.ok) return null;
    if (!wbActive()) return seen('srv:phone') ? null : { key: 'srv:phone', icon: 'info', text: SRV_PHONE_TEXT, dismiss: true };
    const names = list.map((e) => aoName(e.id) || (typeof e.name === 'string' ? e.name : '')).filter(Boolean);
    return { key: 'srv:offer', icon: 'wifiOff', tone: 'warn', text: srvOfferText(names), action: { label: SRV_OPEN_TEXT, run: () => srvEnter() } };
  }

  /** On the server copy: a saved computer that is on again (the project's own first), from app.machines only. */
  function srvBackTarget() {
    const online = aoList().filter((e) => e.online === true);
    if (!online.length) return null;
    const members = srvOpened ? srvOpened.group.members.map((m) => m.machine.id) : [];
    const owner = srvOpened && srvOpened.entry ? srvOpened.entry.machine.id : null;
    return online.find((e) => e.id === owner) || online.find((e) => members.includes(e.id)) || online[0];
  }
  const srvPending = () => {
    try { return srvCopyNow && srv && srv.tag ? srvCopyNow.edits.pending(srv.tag) : 0; } catch { return 0; }
  };

  /** aoUpdate on the server copy: the phone text, a computer that is on again, a passing note. */
  function srvUpdate(now) {
    let wait = 15000;
    const back = srvBackTarget();
    if (!wbActive()) {
      aoShow({ key: 'srv:phone', icon: 'info', text: SRV_PHONE_TEXT });
    } else if (back) {
      const name = aoName(back.id) || (typeof back.name === 'string' && back.name) || 'Your computer';
      const n = srvPending();
      aoShow({ key: `srv:back:${back.id}:${n}`, icon: 'info', text: srvBackText(name, n), action: { label: openOnText(name), run: () => srvLeave({ to: back.id }) } });
    } else if (aoNote && aoNote.until > now) {
      aoShow(aoNote);
      wait = Math.min(wait, aoNote.until - now);
    } else {
      aoNote = null;
      aoShow(null);
    }
    aoTimer = setTimeout(aoUpdate, Math.max(250, wait + 50));
  }

  /** The unsaved editors of workbench `w` (carried into the server copy as this browser's backups). */
  function srvDirtyTexts(w) {
    try {
      if (!w || !w.editors || typeof w.editors.dirtyTexts !== 'function') return null;
      const items = w.editors.dirtyTexts();
      const f = w.workspace && Array.isArray(w.workspace.folders) && w.workspace.folders[0];
      return items && items.length ? { from: f && typeof f.path === 'string' ? f.path : '', items } : null;
    } catch { return null; }
  }
  async function srvCarryInto(copy, opened) {
    const c = srvCarry;
    srvCarry = null;
    if (!c || !c.from) return;
    const top = opened.tree && opened.tree.top;
    const wk = `srv:${opened.group.id}`;
    for (const it of c.items) {
      const path = top ? mapPath(it.path, c.from, top) : null;
      if (!path) continue;
      try {
        await copy.buffers.put(wk, { path, baseHash: typeof it.baseHash === 'string' ? it.baseHash : null, content: String(it.content), origin: originId(), savedAt: Date.now() });
      } catch (err) { console.warn('[termpocket] server copy: unsaved editor', srvErr(err)); }
    }
  }

  /** Choose a project of the copy (newest first). → a group or null. */
  async function srvPickGroup(groups) {
    const w = wb;
    if (!w || typeof w.quickPick !== 'function') return groups[0] || null;
    const items = groups.map((g) => {
      const m = g.members[0];
      const pend = Number(g.pending) || 0;
      return {
        label: g.name,
        description: [srv && srv.group === g.id ? 'current' : '', pend ? `${pend} change${pend === 1 ? '' : 's'} not applied yet` : ''].filter(Boolean).join(' · '),
        detail: srvPickDetail(g.changed, m && m.machine ? m.machine.name : ''),
        icon: 'cloud',
        value: g.id,
      };
    });
    const it = await w.quickPick(items, { placeholder: SRV_PICK_TEXT, matchOnDescription: true });
    return it ? groups.find((g) => g.id === it.value) || null : null;
  }

  /** [Open the server copy] and "Open the Server Copy of a Project…": choose a project, then build on it. */
  async function srvEnter() {
    if (srvEntering || srvLeaving) return;
    srvEntering = true;
    try {
      const copy = await srvGetCopy();
      if (!copy) { wbNotify(srvSetupNote()); return; }
      if (!wbActive()) { wbNotify(SRV_PHONE_TEXT); return; }
      try { await copy.refresh(); } catch (err) { wbNotify(`Could not read the server copy: ${srvErr(err)}`, 'error'); return; }
      const groups = copy.projects();
      if (!groups.length) { wbNotify(SRV_EMPTY_TEXT); return; }
      const g = groups.length === 1 && !srv ? groups[0] : await srvPickGroup(groups);
      if (!g || (srv && wbKind === 'server' && srv.group === g.id)) return;
      if (srv && srvCopyNow && srv.tag) { try { await srvCopyNow.edits.flush(srv.tag, { timeoutMs: 5000 }); } catch { /* sent later */ } }
      srvCarry = wb && wbKind !== 'server' ? srvDirtyTexts(wb) : null;
      srv = { group: g.id, tag: null };
      srvFromBoot = false;
      ssSet(SRV_KEY, srv);
      srvSetMode(true);
      srvUnwire();
      await rebuildWb();
    } finally {
      srvEntering = false;
    }
  }

  /** The workbench on the server copy (ensureWb). → the workbench, or null (then the usual source). */
  async function srvBuild(mod, loading) {
    const want = srv;
    if (srvFromBoot) {
      // A reload of a tab that was on the server copy: only while the computers are still off.
      srvFromBoot = false;
      const t0 = Date.now();
      while (!conn.online && Date.now() - t0 < 4000) await new Promise((resolve) => { setTimeout(resolve, 250); });
      if (conn.online || !srvSetUp()) { srvDrop(); return null; }
    }
    if (!wbHost.firstChild) setChildren(wbHost, spinner('Opening the server copy…'));
    try {
      const copy = await srvGetCopy();
      if (!copy) throw new Error('this browser is not set up for it');
      const opened = await copy.open(want.group, { tag: want.tag || null });
      if (wbLoading !== loading || srv !== want) return null;
      const { createServerSource } = await import('./wb/source-server.js');
      if (wbLoading !== loading || srv !== want) return null;
      await srvCarryInto(copy, opened);
      const source = createServerSource({ copy, group: opened, onPick: () => srvEnter(), onLeave: () => srvLeave() });
      const w = mod.createWorkbench(wbHost, app, { source });
      wb = w;
      wbKind = 'server';
      wbWs = null;
      srvCopyNow = copy;
      srvOpened = opened;
      srv = { group: opened.group.id, tag: opened.tag };
      ssSet(SRV_KEY, srv);
      srvSetMode(true);
      srvWire(w, copy);
      srvRegisterCommands(w);
      return w;
    } catch (err) {
      srvCarry = null;
      srvDrop();
      const rotated = !!(err && err.data && err.data.cause === 'E_SYNC_KEY');
      setTimeout(() => { if (rotated) srvRekeyNote(wb); else wbNotify(`Could not open the server copy: ${srvErr(err)}`, 'error'); }, 0);
      return null;
    }
  }

  function srvWire(w, copy) {
    srvUnwire();
    import('./wb/srvterm.js').then((m) => {
      if (wb === w && wbKind === 'server') srvTerm = m.registerSrvTerminals(w, { copy });
    }).catch((err) => console.warn('[termpocket] server copy terminals', srvErr(err)));
    srvOffs.push(copy.on('edits', () => aoUpdate()));
    srvOffs.push(copy.on('auth', (p) => {
      const s = p && p.state;
      if (s === 'rotated') srvRekeyNote(w);
      else if (s === 'revoked' && Date.now() - srvRevokedAt > 10 * 60 * 1000) {
        srvRevokedAt = Date.now();
        wbNotify('Your server no longer accepts this browser. Set it up again while your PC or Mac is on.', 'warning');
      }
    }));
  }
  /** The computers use a new sync key: the Server copy panel (app.js, vaultkey-ui.js) takes the new code. */
  function srvRekeyNote(w) {
    if (Date.now() - srvRekeyAt < 10 * 60 * 1000) return;
    srvRekeyAt = Date.now();
    const text = 'Your computers use a new sync key now. Type the new sync code in this browser.';
    const open = typeof app.openServerCopy === 'function' ? () => app.openServerCopy('rekey') : null;
    try {
      if (w && open) { w.notify(text, { severity: 'warning', actions: [{ label: 'Type the Sync Code', run: open }] }); return; }
    } catch { /* below */ }
    wbNotify(text, 'warning');
  }

  function srvRegisterCommands(w) {
    if (!w || !w.commands || !srvSetUp()) return;
    const reg = (id, title, fn) => { try { w.commands.register(id, title, fn, { category: 'Server Copy' }); } catch (err) { console.warn('[termpocket] command', id, err); } };
    reg('termpocket.srv.open', 'Open the Server Copy of a Project…', () => srvEnter());
    if (wbKind === 'server') reg('termpocket.srv.leave', 'Leave the Server Copy', () => srvLeave());
  }

  /**
   * Leave the server copy: its edits are sent (at most 5 s), unsaved editors are asked about, then the
   * page goes to computer `to` (a computer that is on again; app.machines.switchTo) or the workbench is
   * built again here.
   */
  async function srvLeave({ to = null } = {}) {
    if (!srv || srvLeaving) return;
    srvLeaving = true;
    try {
      const copy = srvCopyNow;
      const tag = srv.tag;
      const w = wb;
      if (copy && tag) { try { await copy.edits.flush(tag, { timeoutMs: 5000 }); } catch { /* sent later */ } }
      const dirty = dirtyCount(w);
      if (dirty && !(await confirmDialog({
        title: 'Leave the server copy?',
        message: `${dirty} file${dirty === 1 ? ' has' : 's have'} unsaved changes. They stay in this browser: open the server copy again to save them.`,
        confirmText: 'Leave', iconName: 'alert',
      }))) return;
      const target = to || (srvBackTarget() || {}).id || null;
      const member = srvOpened && target ? srvOpened.group.members.find((m) => m.machine.id === target) : null;
      if (target && target !== aoCurrent()) {
        // The page goes there (it reloads): this tab must not come back to the server copy. If the
        // switch does not happen, the workbench stays on the server copy.
        const path = member && member.top ? member.top : null;
        ssDel(SRV_KEY);
        await aoSwitch(target, { reason: 'offline', path }, { path, ws: member ? validWs(member.ws) : null, auto: false, srv: tag });
        return;
      }
      srvUnwire();
      srvDrop();
      srvOpened = null;
      if (member && validWs(member.ws) && machineId() === target) lsSet(wsPrefKey(), member.ws);
      await rebuildWb();
      if (tag) srvAfterLeave(tag, aoName(target || aoCurrent()) || app.machineName());
    } finally {
      srvLeaving = false;
    }
  }

  /** After leaving (here, or on the computer the page went to): where the edits of tree `tag` are. */
  async function srvAfterLeave(tag, name) {
    const copy = srvCopyNow || (await srvGetCopy());
    if (!copy || typeof tag !== 'string') { aoSay(backOnText(name)); return; }
    let list = [];
    try { list = await copy.edits.list(tag); } catch { list = []; }
    const edits = list.filter((r) => r && r.op !== 'dir');
    const pending = () => { try { return copy.edits.pending(tag); } catch { return 0; } };
    if (!edits.length) { aoSay(backOnText(name)); return; }
    if (!pending()) { aoSay(srvLeftText(name)); return; }
    aoSay(srvBackText(name, pending()));
    let off = null;
    off = copy.on('edits', (p) => {
      if (!p || p.tag !== tag || pending()) return;
      if (off) off();
      aoSay(srvLeftText(name));
    });
    copy.refresh().catch(() => {});
  }

  conn.on('status', () => aoUpdate());
  conn.on('ready', () => { aoInit(); aoKeepLinksSoon(); aoUpdate(); });
  for (const ev of ['features.changed', 'sync.mirror.changed', 'sync.changed', 'sync.auto']) conn.on(ev, () => aoKeepLinksSoon());
  document.addEventListener('visibilitychange', () => aoUpdate());
  setInterval(() => { if (conn.online && document.visibilityState === 'visible') aoKeepLinks(); }, 5 * 60 * 1000);
  setTimeout(() => { aoInit(); aoUpdate(); }, 0);

  renderTop();
  renderContent();

  return {
    onShow() {
      visible = true;
      applyWbMode();
      aoInit();
      aoUpdate();
      if (wbActive()) {
        // A follow or a change that came while hidden: rebuilt now (the new workbench is shown then).
        if (!runWbFollow() && !recheckWb()) showWb();
        showMigrationNote();
        refreshMirror();
        return;
      }
      runClassicFollow();
      if (!windowId && (vs.windows.length || hasFolders())) autoPickWindow(vs.windows);
      renderContent();
      loadSub();
      showMigrationNote();
      refreshMirror();
    },
    onHide() { visible = false; if (wb) wb.hide(); aoUpdate(); },
  };
}
