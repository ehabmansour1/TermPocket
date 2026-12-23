// Code tab: VS Code window picker, file browser (+breadcrumbs, search), open tabs,
// problems, command runner and Save all — all relayed through vsc.call (§4.2, §5.2).
//
// Folders without VS Code (PROTOCOL §10.7, when the PC advertises the `fs` and `workspace`
// features):
//   * desktop layout: the workbench runs on the workspace source (backend.js) for the folder kept in
//     localStorage['termpocket.code.ws.<machineId>'], with Open Folder (remote picker) and Recent;
//     localStorage['termpocket.code.source'] = 'vscode' keeps the VS Code window source instead;
//   * phone layout (this classic view): the window picker also lists the PC's folders; a folder is
//     the pseudo window 'ws:<ws>', which conn.vsc routes to the native fs.* methods (conn.js). Only
//     Files and search are shown for it, and files open in the phone editor (safe save, baseHash).

import {
  h, btn, iconBtn, toast, toastError, actionSheet, sheet, promptDialog, confirmDialog, setChildren,
  segmented, emptyState, spinner, pill, store, debounce, fmtBytes, relTime, basename, dirname,
  splitPath, joinPath, relPath, copyText, resizer, clamp,
} from './ui.js';
import { icon } from './icons.js';
import { openEditor } from './editor.js';
import { isWsWindow } from './conn.js';
import { deviceName } from './device.js';
import { createWorkspaceSource } from './wb/backend.js';
import { pickRemoteFolder, openWorkspace, loadRecent, noFolderViews, cloneRepository, folderName } from './wb/folders.js';
import {
  newRepository, publishRepository, addGitHubToken, removeGitHubToken, desktopRepoUi, remoteParentPicker,
  startTerminal, isGitHubUrl, repoSupported,
} from './wb/newrepo.js';
import { openTermView } from './termview.js';
import { createDeck } from './deck.js';
import { isDesktop, onLayoutChange } from './layout.js';

const PANEL_VIEWS = ['tabs', 'problems', 'commands'];
const SOURCE_PREF = 'termpocket.code.source'; // 'vscode' → the workbench keeps the VS Code window source
const WS_PREF = 'termpocket.code.ws.';        // + machineId → the folder the workbench shows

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
  /** The PC can open folders without VS Code (its file services are connected). */
  const hasFolders = () => {
    const f = (conn.info && Array.isArray(conn.info.features)) ? conn.info.features : [];
    return f.includes('fs') && f.includes('workspace');
  };
  /** … and has Git through them (New Repository, Publish to GitHub). */
  const hasGit = () => hasFolders() && conn.info.features.includes('git');
  const wsPrefKey = () => `${WS_PREF}${(conn.info && conn.info.machineId) || ''}`;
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

  let wbKind = null; // the source the workbench was built with: 'workspace' | 'vscode'
  let wbWs = null;   // its folder (workspace source), or null
  const wantWorkspaceSource = () => hasFolders() && lsGet(SOURCE_PREF) !== 'vscode';

  /**
   * The workbench's source: the workspace source (with the stored folder, or without one) when the
   * PC can open folders and the user did not choose VS Code; else the VS Code window source.
   */
  async function wbSource() {
    if (!wantWorkspaceSource()) return { kind: 'vscode', ws: null, opts: {} };
    const key = wsPrefKey();
    let ws = lsGet(key);
    if (ws && !/^[0-9a-f]{16}$/.test(ws)) { lsSet(key, null); ws = null; } // not a folder id
    let info = null;
    if (ws) {
      try {
        info = await conn.request('workspace.info', { ws }, { timeout: 30000 });
        if (!info || typeof info !== 'object' || (info.ws || info.id) !== ws) info = null;
      } catch (err) {
        // Forgotten on the PC (or refused): drop the choice, else every reconnect would rebuild.
        if (err && (err.code === 'E_NOWS' || err.code === 'E_BADPARAM')) lsSet(key, null);
        console.warn('[termpocket] workspace.info failed', err && err.message);
        info = null;
      }
    }
    const factory = createWorkspaceSource({
      name: () => (conn.info && conn.info.hostname) || 'PC',
      info,
      device: app.deviceName,
      onOpenFolder: () => app.openFolder(),
      views: info ? [] : noFolderViews({
        openFolder: () => app.openFolder(),
        recent: () => loadRecent(conn),
        openRecent: (id) => switchWbFolder(id),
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
      reg('termpocket.useWorkspaceSource', 'Back to This PC (Folders and Terminals)', async () => {
        if (!(await mayLeaveWb())) return;
        lsSet(SOURCE_PREF, null);
        await rebuildWb();
      }, { category: 'File' });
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

  /** Show folder `ws` (null: no folder) in the workbench. */
  async function switchWbFolder(ws) {
    if (!(await mayLeaveWb())) return;
    const prev = wbWs;
    lsSet(wsPrefKey(), ws || null);
    await rebuildWb();
    // Stop the previous folder's events for this device (the room membership of this socket).
    if (prev && prev !== ws && conn.online) conn.request('workspace.close', { ws: prev }).catch(() => {});
  }

  async function useVscodeSource() {
    if (!(await mayLeaveWb())) return;
    lsSet(SOURCE_PREF, 'vscode');
    await rebuildWb();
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
    if (wbKind === 'workspace' && wbWs === info.ws) return; // already shown
    lsSet(SOURCE_PREF, null);
    await switchWbFolder(info.ws);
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
      open: async ({ ws }) => { lsSet(SOURCE_PREF, null); await switchWbFolder(ws); },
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

  /**
   * The PC's features or the stored folder changed: rebuild the workbench when folders became
   * available, or its folder is not the stored one (a failed workspace.info is retried on the next
   * connect). Losing the file services keeps the workbench as it is: they usually come back (a
   * restart of the service), and its calls fail with E_NOSVC meanwhile.
   */
  function recheckWb() {
    if (!wb || !wantWorkspaceSource()) return;
    const ws = lsGet(wsPrefKey()) || null;
    if (wbKind === 'workspace' && ws === wbWs) return;
    let dirty = 0;
    try { dirty = wb.editors && typeof wb.editors.dirtyCount === 'function' ? wb.editors.dirtyCount() : 0; } catch { dirty = 0; }
    if (dirty) return; // never drop unsaved edits behind the user's back; checked again on the next change
    rebuildWb();
  }

  function ensureWb() {
    if (wb) return Promise.resolve(wb);
    if (!wbLoading) {
      const loading = (async () => {
        if (!(await monacoInstalled())) throw new Error('web/vendor/monaco is missing (run npm install in agent/)');
        const mod = await import('./wb/shell.js');
        const src = await wbSource();
        if (wbLoading !== loading) return wb; // replaced meanwhile (rebuildWb)
        wb = mod.createWorkbench(wbHost, app, src.opts);
        wbKind = src.kind;
        wbWs = src.ws;
        registerFolderCommands(wb);
        // The file services were announced while this was loading (ready / features.changed found
        // no workbench to rebuild then): switch to the workspace source now.
        if (wbKind === 'vscode' && wantWorkspaceSource()) setTimeout(() => recheckWb(), 0);
        return wb;
      })().catch((err) => {
        console.warn('[termpocket] desktop workbench unavailable, using the classic Code view:', err && err.message);
        if (wbLoading !== loading) return null; // a rebuild replaced this attempt
        wbUnavailable = true;
        wbLoading = null;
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
    ensureWb().then((w) => { if (w && visible && wbActive()) w.show(); });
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
    if (wbActive()) { if (visible) showWb(); return; }
    if (wb) wb.hide();
    if (desk) ensureDeck();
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

  conn.on('ready', () => {
    recentFolders = null;
    if (windowId) { wsInfo = null; loadWorkspace(); if (visible) loadSub(true); }
    else autoPickWindow(vs.windows); // a stored folder can be picked once the features are known
    renderTop();
    renderContent();
    recheckWb();
  });
  // The PC's file services connect after the engine (and may go away): folders appear / disappear.
  conn.on('features.changed', () => {
    recentFolders = null;
    if (!windowId) autoPickWindow(vs.windows);
    else if (isWsWindow(windowId) && hasFolders()) { wsInfo = null; loadWorkspace(); if (visible) loadSub(true); }
    renderTop();
    renderContent();
    recheckWb();
  });
  conn.on('workspace.changed', (p) => { if (p && !p.ws && p.reason === 'recent') recentFolders = null; });

  const reloadProblemsSoon = debounce(() => loadProblems(), 600);

  autoPickWindow(vs.windows);

  /* ------------------------------------------------------ window choice */

  function autoPickWindow(wins) {
    const pref = store.get('codeWindow', '');
    // A folder chosen before ('ws:<ws>'): kept while the PC can open folders.
    if (isWsWindow(pref) && hasFolders()) { selectWindow(pref, { auto: true }); return; }
    if (!wins.length) { selectWindow(null, { auto: true }); return; }
    const w = wins.find((x) => vs.label(x) === pref) || wins.find((x) => x.focused) || wins[0];
    selectWindow(w.windowId, { auto: true });
  }

  /** The window (or folder, 'ws:<ws>') shown; `auto`: not the user's choice (keeps a stored folder). */
  function selectWindow(id, { auto = false } = {}) {
    if (id === windowId && id) { renderTop(); return; }
    windowId = id;
    wsInfo = null; cwd = null; listing = null; filesState = 'idle'; filesErr = ''; filesSeq++;
    searchQ = ''; searchResults = null;
    tabs = null; active = null; problems = null; cmdList = null;
    // A request still running for the previous window must not leave its spinner behind.
    cmdState = 'idle'; cmdErr = ''; cmdSeq++;
    if (id && isWsWindow(id)) store.set('codeWindow', id);
    else if (id && !(auto && isWsWindow(store.get('codeWindow', '')))) store.set('codeWindow', vs.label(id));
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

  async function chooseWindow() {
    const wins = vs.windows;
    const folders = hasFolders() && conn.online;
    if (!wins.length && !folders) { toast('No VS Code window connected', { type: 'warn' }); vs.refresh(); return; }
    let recent = recentFolders || [];
    if (folders) {
      try { recent = await withTimeout(loadRecent(conn), 6000); recentFolders = recent; } catch { /* the last list */ }
    }
    const sections = [];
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

  /** Folders ('ws:' windows) show Files and search only: no tabs, problems or commands of VS Code. */
  function applyWindowKind() {
    const folder = isWsWindow(windowId);
    // style.display: these elements have a display of their own, which beats the hidden attribute.
    // The Files / Tabs / Problems / Cmds switch is hidden: Files is the only view of a folder.
    seg.el.style.display = folder ? 'none' : '';
    if (folder && sub !== 'files') { sub = 'files'; seg.set('files'); }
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
      if (isWsWindow(wid)) renderTop();
      if (visible && where('files') && !searchQ) renderView('files');
    } catch (err) {
      console.warn('[termpocket] workspace.info failed', err);
      // A folder the PC no longer knows (removed from Recent and forgotten): back to the picker.
      if (wid === windowId && isWsWindow(wid) && err && err.code === 'E_NOWS') {
        store.set('codeWindow', '');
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

  /** Sub-views currently on screen: phone → the selected one; desktop → Files + the panel's one. */
  function shownViews() {
    if (isWsWindow(windowId)) return ['files']; // a folder: Files and search only
    return isDesktop() ? ['files', panelSub] : [sub];
  }

  /** The container a sub-view renders into, or null when it isn't on screen. */
  function where(name) {
    if (isWsWindow(windowId)) return name === 'files' ? content : null;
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
    if (!isDesktop()) { openEditor(editorCtx, { windowId, path, line, column }); return; }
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
    if (!tabs) nodes.push(tabsErr ? emptyState({ iconName: 'alert', title: 'Couldn’t load tabs', text: tabsErr, tone: 'err', action: btn('Retry', { small: true, onClick: loadTabs }) }) : spinner('Loading tabs…'));
    else if (!tabs.length) nodes.push(emptyState({ iconName: 'layers', title: 'No open editors', text: 'Files you open in VS Code show up here.' }));
    else {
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
            onClick: () => t.path && openFile(t.path),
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
    actionSheet({
      title: t.label,
      subtitle: t.path,
      actions: [
        { label: isDesktop() ? 'Open in editor' : 'Open in phone editor', iconName: 'edit', onSelect: () => openFile(t.path) },
        { label: 'Show on PC', iconName: 'external', onSelect: () => openOnPc(t.path) },
        t.isDirty && { label: 'Save on PC', iconName: 'save', onSelect: async () => {
          try { await conn.vsc(windowId, 'editor.save', { path: t.path }); toast('Saved', { type: 'ok' }); } catch (err) { toastError(err, 'Save failed'); }
        } },
        { label: 'Close tab on PC', iconName: 'x', danger: true, onSelect: async () => {
          try { await conn.vsc(windowId, 'editor.close', { path: t.path }); loadTabs(); } catch (err) { toastError(err, 'Close failed'); }
        } },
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

  renderTop();
  renderContent();

  return {
    onShow() {
      visible = true;
      applyWbMode();
      if (wbActive()) { showWb(); return; }
      if (!windowId && (vs.windows.length || hasFolders())) autoPickWindow(vs.windows);
      renderContent();
      loadSub();
    },
    onHide() { visible = false; if (wb) wb.hide(); },
  };
}
