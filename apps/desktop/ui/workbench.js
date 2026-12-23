// TermPocket desktop app — one editor window (workbench.html). Staged next to the web app (web/ is
// copied into the same folder), so the web modules are imported as ./js/...
//
// Boot (blueprint §3, M2 spec §6.1):
//   1. window.__TP_BOOT__ = {machineId: 'local'|<id>, ws: null|<ws>, device}, injected by the Rust side;
//   2. invoke('machine_connect', {id}) → {wsUrl, token, name}: the token stays in this page's memory;
//   3. Conn (web/js/conn.js, auth with `device`) to that machine's /ws, wait (briefly) for it to be
//      ready; a window for a folder (`ws`) also waits up to 10 s for the file services (the engine
//      advertises fs/git/workspace/state only once the services pipe is connected);
//   4. workspace.info {ws} → the folder; on failure the window opens without a folder and says why
//      (and reloads itself once the file services arrive, if they were what was missing);
//   5. createWorkbench(root, app, {source}): the workspace source (backend.js: this PC's durable
//      terminals, plus the folder's files, git, state and unsaved buffers), or a VS Code window
//      (source-vscode.js) after "Open through a VS Code window" (remembered per window in
//      sessionStorage);
//   6. Welcome page (Open Folder, Clone, Recent) + "<PC> · phone access" status item (welcome.js).
// Hot exit: closing the window, Close Folder and Quit back up unsaved editors on the PC
// (wb.editors.backupAll, buffer.*) and flush wb.state before the window goes away.
// Everything OS-level goes through Tauri invoke (window.__TAURI__, withGlobalTauri). Remote strings are
// rendered with textContent only.

import { Conn } from './js/conn.js';
import { createVsState } from './js/vsstate.js';
import { anyEditorDirty } from './js/editor.js';
import { createWorkbench } from './js/wb/shell.js';
import { createVscodeSource } from './js/wb/source-vscode.js';
import { createWorkspaceSource } from './js/wb/backend.js';
import { installWelcome, installMachineStatus, noFolderViews, cloneInTerminal } from './js/wb/welcome.js';
import { pickRemoteFolder, openWorkspace, loadRecent, forgetWorkspace } from './js/wb/folders.js';

const APP_VERSION = '0.2.0';
const SOURCE_KEY = 'termpocket.desktop.source'; // sessionStorage (per window): 'workspace' | 'vscode'
const READY_WAIT_MS = 4000;
const FEATURES_WAIT_MS = 10000;
/** Features the engine advertises while the file services are connected (PROTOCOL §10.6). */
const SVC_FEATURES = ['fs', 'git', 'workspace', 'state'];
const WS_RE = /^[0-9a-f]{16}$/;
const NO_SERVICES = 'Opening folders needs the file services of TermPocket on that PC. If your previous TermPocket install still serves it, move it into the app (Welcome page), or update TermPocket.';

const rootEl = document.getElementById('wb');
const TAURI = window.__TAURI__;
const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));
const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });

/* ------------------------------------------------------------------ fatal screen */

function showFatal(title, text, retry) {
  const box = document.createElement('div');
  box.className = 'tpd-fail';
  const h1 = document.createElement('h1');
  h1.textContent = title;
  const p = document.createElement('p');
  p.textContent = text;
  box.append(h1, p);
  if (retry) {
    const b = document.createElement('button');
    b.type = 'button';
    b.textContent = 'Try Again';
    b.addEventListener('click', retry);
    box.append(b);
  }
  rootEl.replaceChildren(box);
}

if (!TAURI || !TAURI.core || typeof TAURI.core.invoke !== 'function') {
  showFatal('TermPocket', 'This page is part of the TermPocket desktop app and only works inside it.');
} else {
  boot().catch((err) => {
    console.error('[termpocket] window failed to start', err);
    showFatal('This window could not start', errText(err), () => location.reload());
  });
}

/* ------------------------------------------------------------------ boot */

async function boot() {
  const invoke = (cmd, args) => TAURI.core.invoke(cmd, args);
  const listen = (ev, fn) => (TAURI.event && typeof TAURI.event.listen === 'function'
    ? TAURI.event.listen(ev, (e) => fn(e && e.payload)) : Promise.resolve(() => {}));
  const currentWindow = () => {
    try { return TAURI.window && TAURI.window.getCurrentWindow ? TAURI.window.getCurrentWindow() : null; } catch { return null; }
  };

  const BOOT = window.__TP_BOOT__ && typeof window.__TP_BOOT__ === 'object' ? window.__TP_BOOT__ : {};
  const machineId = typeof BOOT.machineId === 'string' && BOOT.machineId ? BOOT.machineId : 'local';
  const bootWs = typeof BOOT.ws === 'string' && WS_RE.test(BOOT.ws) ? BOOT.ws : null;
  const bootDevice = typeof BOOT.device === 'string' ? BOOT.device.trim().slice(0, 64) : '';
  const machine = { id: machineId, name: '', local: machineId === 'local' };
  let sourceKind = 'workspace';
  try { if (sessionStorage.getItem(SOURCE_KEY) === 'vscode') sourceKind = 'vscode'; } catch { /* storage unavailable */ }

  installBrowserKeyGuard();

  let wb = null;          // the workbench, once built (handlers below may run before that)
  let leaving = false;    // reloading on purpose (source switch): no "unsaved changes" prompt
  let closingNow = false; // closing on purpose (Close Folder, Don't Save): no second prompt

  /* ------------------------------------------------------------ host status (this PC) */
  let hostStatus = null;
  const statusListeners = new Set();
  let lastPort = null;
  let lastEngine = null;
  function setHostStatus(st) {
    if (!st || typeof st !== 'object') return;
    hostStatus = st;
    for (const fn of [...statusListeners]) { try { fn(st); } catch (err) { console.error('[termpocket] host-status listener failed', err); } }
    // This PC's engine (re)started or moved to another port: fetch the address + token again.
    if (machine.local && (st.port !== lastPort || (st.engine !== lastEngine && (st.engine === 'running' || st.engine === 'legacy')))) {
      lastPort = st.port;
      lastEngine = st.engine;
      if (st.engine === 'running' || st.engine === 'legacy') connect();
    }
    lastEngine = st.engine;
  }
  const refreshHostStatus = () => invoke('host_status').then(setHostStatus, (err) => console.warn('[termpocket] host_status failed', errText(err)));
  listen('host-status', setHostStatus).catch(() => {});
  refreshHostStatus();

  /* ------------------------------------------------------------ connection */
  let cred = null; // {wsUrl, token, name} — memory only, never stored or put into a URL
  let connectAttempt = 0;
  let connectTimer = null;
  let connecting = null;
  let rejectedToken = null;
  let connectError = '';
  const conn = new Conn({ getToken: () => (cred ? cred.token : null), url: 'ws://127.0.0.1/ws', device: bootDevice });
  // Before the first connect: the shared VS Code window list refreshes on every 'ready'.
  const vs = createVsState(conn);

  function connect() {
    if (connecting) return connecting;
    clearTimeout(connectTimer);
    connecting = (async () => {
      try {
        const r = await invoke('machine_connect', { id: machineId });
        if (!r || !r.wsUrl || !r.token) throw new Error('No address or pairing token is known for this PC.');
        const next = { wsUrl: String(r.wsUrl), token: String(r.token), name: r.name ? String(r.name) : '' };
        const changed = !cred || cred.wsUrl !== next.wsUrl || cred.token !== next.token;
        cred = next;
        if (next.name) machine.name = next.name;
        connectAttempt = 0;
        if (changed) { conn.stop(); conn.url = next.wsUrl; conn.start(); }
        else if (conn.status === 'offline' || conn.status === 'idle') conn.reconnectNow();
        updateTitle();
      } catch (err) {
        connectAttempt++;
        const delay = Math.min(30000, 1000 * 2 ** Math.min(connectAttempt, 5));
        console.warn(`[termpocket] machine_connect failed (retry in ${delay} ms):`, errText(err));
        connectError = errText(err);
        connectTimer = setTimeout(() => connect(), delay);
      } finally {
        connecting = null;
      }
    })();
    return connecting;
  }

  conn.on('unauthorized', async ({ reason } = {}) => {
    if (!cred || reason === 'not paired') return;
    // This PC: the token may have changed (moved install, new pairing) — read it again once.
    if (machine.local && rejectedToken !== cred.token) {
      rejectedToken = cred.token;
      cred = null;
      await connect();
      return;
    }
    if (wb) {
      wb.notify(machine.local
        ? 'TermPocket on this PC rejected the pairing token. Restart TermPocket from the tray.'
        : `${machine.name || 'This PC'} rejected the saved pairing token. Remove it on the Welcome page and add it again with a new token.`,
      { severity: 'error' });
    }
  });

  /** Resolve once `test()` holds (checked now and on each of `events`), or after `ms`. */
  function waitFor(test, ms, events) {
    return new Promise((resolve) => {
      if (test()) { resolve(true); return; }
      const offs = [];
      const finish = (v) => { clearTimeout(t); offs.forEach((off) => off()); resolve(v); };
      const t = setTimeout(() => finish(false), ms);
      for (const ev of events) offs.push(conn.on(ev, () => { if (test()) finish(true); }));
    });
  }

  const features = () => (conn.info && Array.isArray(conn.info.features) ? conn.info.features : []);
  const svcReady = () => SVC_FEATURES.every((f) => features().includes(f));
  /** Live: the file services can connect after this window opened (features.changed). */
  const canOpenFolder = () => (machine.local ? svcReady() : features().includes('fs') && features().includes('workspace'));
  const deviceLabel = () => bootDevice || (conn.info && conn.info.hostname ? String(conn.info.hostname) : '');

  await connect();
  if (!cred && connectError) {
    // Keep trying in the background; the workbench shows "offline" until it works.
    console.warn('[termpocket] starting without a connection:', connectError);
  }
  await waitFor(() => conn.online, READY_WAIT_MS, ['ready']);

  /* ------------------------------------------------------------ the folder of this window */
  let info = null;            // WorkspaceInfo of BOOT.ws, when it could be opened
  let folderError = '';
  let missingServices = false; // fell back to "no folder" because the file services were not there yet
  let svcMissingAtBoot = false; // … because they were not advertised (not: a call that failed)
  if (bootWs && sourceKind === 'workspace') {
    if (!(conn.online && svcReady())) await waitFor(() => conn.online && svcReady(), FEATURES_WAIT_MS, ['ready', 'features.changed']);
    if (!conn.online) {
      folderError = 'TermPocket is not connected';
      missingServices = true;
      svcMissingAtBoot = true;
    } else if (!svcReady()) {
      folderError = 'the file services of TermPocket are not running';
      missingServices = true;
      svcMissingAtBoot = true;
    } else {
      try {
        const r = await conn.request('workspace.info', { ws: bootWs }, { timeout: 30000 });
        if (r && typeof r === 'object' && (r.ws || r.id) === bootWs) info = r;
        else folderError = 'the PC answered with another folder';
      } catch (err) {
        folderError = errText(err);
        if (err && (err.code === 'E_NOSVC' || err.name === 'ConnError')) missingServices = true;
      }
    }
  }

  /* ------------------------------------------------------------ app object for the workbench */
  const app = {
    conn,
    vs,
    version: APP_VERSION,
    desktop: true,
    /** xterm `windowsPty` option derived from the PC's Windows build (better reflow with ConPTY). */
    windowsPty: null,
    setBadge() { /* no tab bar in the desktop app */ },
    noteSysInfo(sysInfo) {
      if (!sysInfo) return;
      const m = /(\d+)\.(\d+)\.(\d+)/.exec(String(sysInfo.release || ''));
      if (m && /win/i.test(String(sysInfo.os || sysInfo.platform || 'windows'))) app.windowsPty = { backend: 'conpty', buildNumber: Number(m[3]) };
    },
    machineName: () => machine.name || (conn.info && conn.info.hostname ? String(conn.info.hostname) : '') || 'This PC',
    openFolder: () => openFolder().catch(report),
    reveal: undefined,
    clone: () => cloneRepo().catch(report),
  };
  Object.defineProperty(app, 'deviceName', { get: deviceLabel, enumerable: true });
  if (machine.local && info) app.reveal = (path) => invoke('reveal', { ws: bootWs, path: String(path) });
  conn.on('ready', () => {
    conn.request('sys.info').then((si) => app.noteSysInfo(si)).catch(() => {});
    if (!machine.name && conn.info && conn.info.hostname) { machine.name = String(conn.info.hostname); updateTitle(); }
  });
  if (conn.online) conn.request('sys.info').then((si) => app.noteSysInfo(si)).catch(() => {});
  if (!machine.name && conn.info && conn.info.hostname) machine.name = String(conn.info.hostname);

  function report(err) {
    const msg = errText(err);
    if (wb) wb.notify(msg, { severity: 'error' });
    else console.warn('[termpocket]', msg);
  }
  const run = (p) => { Promise.resolve(p).catch(report); };

  /* ------------------------------------------------------------ source switching */
  async function switchSource(kind) {
    if (kind === sourceKind) return;
    if (anyEditorDirty() && wb) {
      const i = await wb.dialog({
        message: 'Switch and lose unsaved changes?',
        detail: 'Some open files have changes that are not saved yet. Save them first, or switch anyway.',
        buttons: ['Switch Anyway', 'Cancel'], type: 'warning', cancelId: 1,
      });
      if (i !== 0) return;
    }
    try { sessionStorage.setItem(SOURCE_KEY, kind); } catch { /* storage unavailable */ }
    leaving = true;
    location.reload(); // terminals only detach: they keep running on the PC
  }

  /* ------------------------------------------------------------ folders */
  /** The folder dialog of the machine this window shows: native on This PC, remote otherwise. */
  async function pickFolder() {
    if (machine.local) {
      const p = await invoke('pick_folder');
      return typeof p === 'string' && p ? p : null;
    }
    return pickRemoteFolder({ conn, quickPick: (items, o) => wb.quickPick(items, o), notify: (m, o) => wb.notify(m, o) });
  }

  async function openFolder() {
    if (!canOpenFolder()) { if (wb) wb.notify(NO_SERVICES, { severity: 'info' }); return; }
    if (machine.local) {
      const p = await invoke('pick_folder');
      if (typeof p !== 'string' || !p) return;
      const opened = await invoke('folder_open', { path: p });
      // A window without a folder is replaced by the folder's window (unless that is this one).
      if (!info && !(opened && opened.ws && opened.ws === bootWs)) closeThisWindow();
      return;
    }
    const path = await pickRemoteFolder({ conn, quickPick: (items, o) => wb.quickPick(items, o), notify: (m, o) => wb.notify(m, o) });
    if (!path) return;
    const opened = await openWorkspace(conn, path);
    if (!opened || typeof opened.ws !== 'string') throw new Error('The PC did not open that folder.');
    await invoke('window_open', { machineId, ws: opened.ws });
  }

  function cloneRepo() {
    if (!canOpenFolder()) { if (wb) wb.notify(NO_SERVICES, { severity: 'info' }); return Promise.resolve(null); }
    return cloneInTerminal(wb, { pickFolder, ws: info ? bootWs : null });
  }

  /* ------------------------------------------------------------ bridge for welcome.js */
  const bridge = {
    machine,
    source: sourceKind,
    get canOpenFolder() { return canOpenFolder(); },
    get deviceName() { return deviceLabel(); },
    status: () => hostStatus,
    onStatus(fn) { statusListeners.add(fn); return () => statusListeners.delete(fn); },
    pairDevice,
    migrationRun: async () => { try { return await invoke('migration_run'); } finally { refreshHostStatus(); } },
    migrationDecline: async () => { try { return await invoke('migration_decline'); } finally { refreshHostStatus(); } },
    migrationRevert: async () => { try { return await invoke('migration_revert'); } finally { refreshHostStatus(); } },
    autostartGet: () => invoke('autostart_get'),
    autostartSet: (enabled) => invoke('autostart_set', { enabled: !!enabled }),
    machinesList: () => invoke('machines_list'),
    machineSave: (m) => invoke('machine_save', { machine: m }),
    machineDelete: (id) => invoke('machine_delete', { id }),
    openWindow: (id) => invoke('window_open', { machineId: id }),
    openFolder,
    openWorkspace: (ws) => invoke('window_open', { machineId, ws: String(ws) }),
    recent: () => loadRecent(conn),
    forget: (ws) => forgetWorkspace(conn, ws),
    pickFolder,
    clone: cloneRepo,
    reveal: app.reveal,
    openThroughVscode: sourceKind === 'workspace' ? () => switchSource('vscode') : null,
    backToTerminals: sourceKind === 'vscode' ? () => switchSource('workspace') : null,
  };

  /* ------------------------------------------------------------ the workbench */
  const source = sourceKind === 'vscode'
    ? createVscodeSource
    : createWorkspaceSource({
      name: () => machine.name,
      info,
      device: deviceLabel(),
      onOpenFolder: () => run(openFolder()),
      views: info ? [] : noFolderViews({
        canOpenFolder: () => canOpenFolder(),
        onOpenFolder: () => run(openFolder()),
        onClone: () => run(cloneRepo()),
        onUseVscode: () => switchSource('vscode'),
      }),
    });
  wb = createWorkbench(rootEl, app, {
    source,
    defaultView: 'scm',
    onSettings: () => wb.commands.run('workbench.action.openWelcome'),
  });
  wb.show();
  installWelcome(wb, bridge);

  if (folderError) wb.notify(`This folder could not be opened: ${folderError}`, { severity: 'error' });
  else if (info && info.missing) {
    wb.notify(`The folder ${(Array.isArray(info.roots) && info.roots[0]) || info.name || ''} no longer exists on ${app.machineName()}.`, { severity: 'warning' });
  }

  // A folder window that opened without its folder because the file services were not connected
  // yet: reload once they are (the engine announces them with features.changed).
  const reloadWhenServices = () => {
    if (!missingServices || leaving || !svcReady()) return;
    leaving = true;
    location.reload();
  };
  conn.on('features.changed', reloadWhenServices);
  conn.on('ready', reloadWhenServices);
  // The services may have connected while the workbench was being built (no event left to wait for).
  if (svcMissingAtBoot) reloadWhenServices();

  /** "Pair a device…": the engine's loopback /pair page (QR code), in its own window or the browser. */
  async function pairDevice() {
    try {
      await invoke('pair_open');
      return;
    } catch (err) {
      console.info('[termpocket] pair_open unavailable, opening /pair in the browser:', errText(err));
    }
    const url = hostStatus && hostStatus.pairUrl;
    if (!url) throw new Error('The pairing page is not available yet: TermPocket is still starting.');
    try {
      await invoke('plugin:opener|open_url', { url });
    } catch (err) {
      wb.notify(`Open ${url} in a browser on this PC to see the pairing QR code.`, { severity: 'info' });
    }
  }

  /* ------------------------------------------------------------ hot exit */
  const dirtyCount = () => {
    const eds = wb && wb.editors;
    if (eds && typeof eds.dirtyCount === 'function') {
      try { return Number(eds.dirtyCount()) || 0; } catch { /* fall through */ }
    }
    return anyEditorDirty() ? 1 : 0;
  };
  const flushState = (ms) => Promise.race([Promise.resolve().then(() => wb.state.flush()).catch(() => {}), sleep(ms)]);
  /** Back up every unsaved editor on the PC (buffer.*): true when all are safe (or none is dirty). */
  async function backupAll(timeoutMs) {
    const eds = wb && wb.editors;
    if (!wb || !wb.can('buffers') || !eds || typeof eds.backupAll !== 'function') return dirtyCount() === 0;
    try {
      return !!(await Promise.race([eds.backupAll({ timeoutMs }), sleep(timeoutMs + 500).then(() => false)]));
    } catch { return false; }
  }
  /**
   * Before this window (or its folder) closes: back up unsaved editors; when that is not possible,
   * ask Save All / Don't Save / Cancel. Resolves true to go on closing.
   */
  async function readyToClose(timeoutMs) {
    if (!dirtyCount()) return true;
    if (await backupAll(timeoutMs)) return true;
    return askSaveBeforeClose();
  }
  /** Save All / Don't Save / Cancel for unsaved editors that could not be backed up. */
  async function askSaveBeforeClose() {
    const n = dirtyCount();
    if (!n) return true;
    const i = await wb.dialog({
      message: n === 1 ? 'Do you want to save the changes you made to 1 file?' : `Do you want to save the changes you made to ${n} files?`,
      detail: wb.can('buffers')
        ? 'They could not be backed up on the PC. Your changes will be lost if you don\'t save them.'
        : 'Your changes will be lost if you don\'t save them.',
      buttons: ['Save All', 'Don\'t Save', 'Cancel'], type: 'warning', cancelId: 2,
    });
    if (i === 1) return true;
    if (i !== 0) return false;
    await wb.commands.run('workbench.action.files.saveAll');
    if (dirtyCount()) { wb.notify('Some files could not be saved, so the window stays open.', { severity: 'error' }); return false; }
    return true;
  }
  async function destroyThisWindow() {
    closingNow = true;
    const w = currentWindow();
    if (!w) { window.close(); return; }
    try {
      if (typeof w.destroy === 'function') await w.destroy();
      else await w.close();
    } catch (err) {
      console.warn('[termpocket] destroy failed, closing instead:', errText(err));
      try { await w.close(); } catch (e) { report(e); }
    }
  }
  function closeThisWindow() {
    const w = currentWindow();
    Promise.resolve().then(() => (w ? w.close() : window.close())).catch(report);
  }
  /** Quit (tray or menu): the host stops the engine right after; back up first (≤ timeoutMs). */
  function prepareQuit(timeoutMs) {
    if (!wb) return Promise.resolve();
    return Promise.all([flushState(timeoutMs), backupAll(timeoutMs)]).then(() => {});
  }

  const win = currentWindow();
  if (win && typeof win.onCloseRequested === 'function') {
    Promise.resolve(win.onCloseRequested(async (e) => {
      if (!wb || closingNow) return;
      // tabs / view state: the 500 ms coalesced state.patch may still be pending
      await flushState(1000);
      if (!dirtyCount()) return;
      if (await backupAll(3000)) return;
      e.preventDefault();
      if (await askSaveBeforeClose()) destroyThisWindow();
    })).catch((err) => console.warn('[termpocket] onCloseRequested unavailable', errText(err)));
  }
  listen('tp-before-quit', () => { prepareQuit(1200); }).catch(() => {});

  /* ------------------------------------------------------------ commands */
  const reg = (id, title, fn, o) => { try { wb.commands.register(id, title, fn, o); } catch (err) { console.warn('[termpocket] command', id, err); } };
  reg('termpocket.newWindow', 'New Window', () => bridge.openWindow(machineId), { category: 'File', keybinding: 'ctrl+shift+n' });
  reg('workbench.action.files.openFolder', 'Open Folder...', () => run(openFolder()), { category: 'File' });
  installOpenFolderChord();
  reg('termpocket.cloneRepository', 'Clone Repository...', () => run(cloneRepo()), { category: 'Git' });
  if (sourceKind === 'workspace') reg('termpocket.openThroughVscode', 'Open through a VS Code Window...', () => switchSource('vscode'), { category: 'File' });
  else reg('termpocket.useWorkspaceSource', 'Back to This PC (Folders and Terminals)', () => switchSource('workspace'), { category: 'File' });
  if (info) {
    reg('workbench.action.closeFolder', 'Close Folder', async () => {
      if (!(await readyToClose(3000))) return;
      await flushState(2000);
      await invoke('window_open', { machineId, ws: null });
      await destroyThisWindow();
    }, { category: 'File' });
  }
  if (machine.local) reg('termpocket.pairDevice', 'Pair a Device...', () => pairDevice().catch(report), { category: 'TermPocket' });
  reg('termpocket.closeWindow', 'Close Window', async () => {
    const w = currentWindow();
    try { if (w) await w.close(); else window.close(); } catch (err) { wb.notify(`Could not close the window: ${errText(err)}`, { severity: 'error' }); }
  }, { category: 'File', keybinding: 'ctrl+shift+w' });
  reg('termpocket.quit', 'Quit TermPocket (Terminals Keep Running)', async () => {
    await prepareQuit(1200);
    await invoke('app_quit', { endTerminals: false });
  }, { category: 'TermPocket' });
  reg('termpocket.quitEndTerminals', 'Quit TermPocket and End All Terminals', async () => {
    const i = await wb.dialog({
      message: 'Quit TermPocket and end all terminals?',
      detail: 'Every terminal of this PC ends, including programs running in them (also on your phone). Phones cannot connect until TermPocket starts again.',
      buttons: ['Quit and End Terminals', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    await prepareQuit(1200);
    await invoke('app_quit', { endTerminals: true });
  }, { category: 'TermPocket' });

  /** Ctrl+K Ctrl+O (VS Code's Open Folder chord). Ctrl+K alone stays with the editor / terminal. */
  function installOpenFolderChord() {
    let chordAt = 0;
    try {
      wb.keys.bind('ctrl+k', () => { chordAt = Date.now(); return false; }, { input: true });
      wb.keys.bind('ctrl+o', () => {
        if (!chordAt || Date.now() - chordAt > 1500) return false;
        chordAt = 0;
        wb.commands.run('workbench.action.files.openFolder');
        return true;
      }, { input: true });
      const entry = wb.commands.get('workbench.action.files.openFolder');
      if (entry) entry.keybinding = 'ctrl+k ctrl+o'; // shown in the menu and the palette
    } catch (err) { console.warn('[termpocket] Open Folder keybinding', err); }
  }

  /* ------------------------------------------------------------ status bar + title */
  wb.modulesReady.then(() => {
    installMachineStatus(wb, bridge);
    // No folder → no problems to count (statusbar.js keeps its item; this hides it).
    if (sourceKind === 'workspace' && !info) wb.status.add({ id: 'status.problems', side: 'left', order: 20, text: '', hidden: true });
  }).catch((err) => console.warn('[termpocket] status item', err));
  conn.on('ready', () => updateTitle());
  try { wb.onWorkspaceChange(() => updateTitle()); } catch { /* ignore */ }
  function updateTitle() {
    if (!wb) return;
    const ws = wb.workspace;
    const name = machine.name || 'TermPocket';
    const t = ws && ws.name ? `${ws.name} — ${name} — TermPocket` : `${name} — TermPocket`;
    if (document.title === t) return;
    document.title = t;
    const w = currentWindow();
    if (w && typeof w.setTitle === 'function') w.setTitle(t).catch(() => {});
  }
  updateTitle();

  // A reload (or the page going away) with unsaved editors: with hot exit they are backed up on the
  // PC (best effort, not awaited); without it, ask first. Closing the window is handled above.
  window.addEventListener('beforeunload', (e) => {
    if (leaving || closingNow || !wb) return;
    if (wb.can('buffers')) {
      flushState(1000);
      if (dirtyCount()) backupAll(1000);
      return;
    }
    if (!anyEditorDirty()) return;
    e.preventDefault();
    e.returnValue = '';
  });
}

/* ------------------------------------------------------------------ browser keys */

/**
 * WebView2 / WKWebView browser shortcuts must not reload, print, open a find bar or navigate the
 * editor window (the Rust side also turns off WebView2's accelerator keys). Bubbling phase: the
 * workbench, Monaco and xterm handle their keys first (xterm stops the ones it sends to the shell).
 */
function installBrowserKeyGuard() {
  const BLOCK = new Set([
    'f5', 'ctrl+f5', 'ctrl+r', 'ctrl+shift+r', 'ctrl+p', 'ctrl+shift+p', 'ctrl+n', 'ctrl+shift+n', 'ctrl+t', 'ctrl+shift+t',
    'ctrl+f', 'f3', 'shift+f3', 'ctrl+g', 'ctrl+shift+g', 'ctrl+h', 'ctrl+j', 'ctrl+u', 'ctrl+s', 'ctrl+o', 'ctrl+d', 'ctrl+e',
    'ctrl+l', 'ctrl+k', 'f7', 'alt+left', 'alt+right', 'alt+home', 'browserback', 'browserforward', 'browserrefresh',
  ]);
  const comboOf = (e) => {
    const k = String(e.key || '').toLowerCase();
    if (!k || k === 'control' || k === 'shift' || k === 'alt' || k === 'meta') return '';
    const key = k === 'arrowleft' ? 'left' : k === 'arrowright' ? 'right' : k;
    return `${e.ctrlKey || e.metaKey ? 'ctrl+' : ''}${e.shiftKey ? 'shift+' : ''}${e.altKey ? 'alt+' : ''}${key}`;
  };
  window.addEventListener('keydown', (e) => {
    if (e.defaultPrevented) return;
    if (BLOCK.has(comboOf(e))) e.preventDefault();
  });
  // Mouse back / forward buttons would navigate away from the workbench.
  const noNav = (e) => { if (e.button === 3 || e.button === 4) e.preventDefault(); };
  window.addEventListener('mouseup', noNav);
  window.addEventListener('auxclick', noNav);
  // The browser's own context menu (Reload, Print, …) only where text can be edited or is selected.
  window.addEventListener('contextmenu', (e) => {
    if (e.defaultPrevented) return;
    const t = e.target instanceof Element ? e.target : null;
    const editable = t && (t.closest('input, textarea, [contenteditable="true"]'));
    const sel = window.getSelection && String(window.getSelection() || '');
    if (!editable && !sel) e.preventDefault();
  });
}
