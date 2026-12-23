// TermPocket desktop app — one editor window (workbench.html). Staged next to the web app (web/ is
// copied into the same folder), so the web modules are imported as ./js/...
//
// Boot (blueprint §3):
//   1. window.__TP_BOOT__ = {machineId: 'local'|<id>, ws: null|<string>}, injected by the Rust side;
//   2. invoke('machine_connect', {id}) → {wsUrl, token, name}: the token stays in this page's memory;
//   3. Conn (web/js/conn.js) to that machine's /ws, wait (briefly) for it to be ready;
//   4. createWorkbench(root, app, {source}): the workspace source (backend.js: this PC's durable
//      terminals; no folder in M1), or a VS Code window (source-vscode.js) after "Open through a VS
//      Code window" (remembered for this window in sessionStorage);
//   5. Welcome page + "<PC> · phone access" status item (welcome.js), host-status events.
// Everything OS-level goes through Tauri invoke (window.__TAURI__, withGlobalTauri). Remote strings are
// rendered with textContent only.

import { Conn } from './js/conn.js';
import { createVsState } from './js/vsstate.js';
import { anyEditorDirty } from './js/editor.js';
import { createWorkbench } from './js/wb/shell.js';
import { createVscodeSource } from './js/wb/source-vscode.js';
import { createWorkspaceSource } from './js/wb/backend.js';
import { installWelcome, installMachineStatus, noFolderViews } from './js/wb/welcome.js';

const APP_VERSION = '0.2.0';
const SOURCE_KEY = 'termpocket.desktop.source'; // sessionStorage (per window): 'workspace' | 'vscode'
const READY_WAIT_MS = 4000;
const FOLDER_SOON = 'Opening folders comes in the next update of TermPocket. Until then, use File › Open through a VS Code Window.';

const rootEl = document.getElementById('wb');
const TAURI = window.__TAURI__;
const errText = (err) => (err && err.message) || (typeof err === 'string' ? err : String(err || 'Unknown error'));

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
  const machine = { id: machineId, name: '', local: machineId === 'local' };
  let sourceKind = 'workspace';
  try { if (sessionStorage.getItem(SOURCE_KEY) === 'vscode') sourceKind = 'vscode'; } catch { /* storage unavailable */ }

  installBrowserKeyGuard();

  let wb = null;          // the workbench, once built (handlers below may run before that)
  let leaving = false;    // reloading on purpose (source switch): no "unsaved changes" prompt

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
  const conn = new Conn({ getToken: () => (cred ? cred.token : null), url: 'ws://127.0.0.1/ws' });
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

  await connect();
  if (!cred && connectError) {
    // Keep trying in the background; the workbench shows "offline" until it works.
    console.warn('[termpocket] starting without a connection:', connectError);
  }
  await new Promise((resolve) => {
    if (conn.online) { resolve(); return; }
    const t = setTimeout(resolve, READY_WAIT_MS);
    conn.once('ready', () => { clearTimeout(t); resolve(); });
  });

  /* ------------------------------------------------------------ app object for the workbench */
  const app = {
    conn,
    vs,
    version: APP_VERSION,
    desktop: true,
    /** xterm `windowsPty` option derived from the PC's Windows build (better reflow with ConPTY). */
    windowsPty: null,
    setBadge() { /* no tab bar in the desktop app */ },
    noteSysInfo(info) {
      if (!info) return;
      const m = /(\d+)\.(\d+)\.(\d+)/.exec(String(info.release || ''));
      if (m && /win/i.test(String(info.os || info.platform || 'windows'))) app.windowsPty = { backend: 'conpty', buildNumber: Number(m[3]) };
    },
  };
  conn.on('ready', () => {
    conn.request('sys.info').then((si) => app.noteSysInfo(si)).catch(() => {});
    if (!machine.name && conn.info && conn.info.hostname) { machine.name = String(conn.info.hostname); updateTitle(); }
  });
  if (conn.online) conn.request('sys.info').then((si) => app.noteSysInfo(si)).catch(() => {});
  if (!machine.name && conn.info && conn.info.hostname) machine.name = String(conn.info.hostname);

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

  /* ------------------------------------------------------------ the workbench */
  const source = sourceKind === 'vscode'
    ? createVscodeSource
    : createWorkspaceSource({
      name: () => machine.name,
      views: noFolderViews({ canOpenFolder: false, onUseVscode: () => switchSource('vscode') }),
    });
  wb = createWorkbench(rootEl, app, {
    source,
    defaultView: 'scm',
    onSettings: () => wb.commands.run('workbench.action.openWelcome'),
  });
  wb.show();

  const bridge = {
    machine,
    source: sourceKind,
    canOpenFolder: false,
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
    openFolder: () => wb.notify(FOLDER_SOON, { severity: 'info' }),
    openThroughVscode: sourceKind === 'workspace' ? () => switchSource('vscode') : null,
    backToTerminals: sourceKind === 'vscode' ? () => switchSource('workspace') : null,
  };
  installWelcome(wb, bridge);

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

  /* ------------------------------------------------------------ commands */
  const reg = (id, title, fn, o) => { try { wb.commands.register(id, title, fn, o); } catch (err) { console.warn('[termpocket] command', id, err); } };
  reg('termpocket.newWindow', 'New Window', () => bridge.openWindow(machineId), { category: 'File', keybinding: 'ctrl+shift+n' });
  reg('workbench.action.files.openFolder', 'Open Folder... (next update)', () => bridge.openFolder(), { category: 'File' });
  if (sourceKind === 'workspace') reg('termpocket.openThroughVscode', 'Open through a VS Code Window...', () => switchSource('vscode'), { category: 'File' });
  else reg('termpocket.useWorkspaceSource', 'Back to This PC\'s Terminals', () => switchSource('workspace'), { category: 'File' });
  if (machine.local) reg('termpocket.pairDevice', 'Pair a Device...', () => pairDevice().catch((err) => wb.notify(errText(err), { severity: 'error' })), { category: 'TermPocket' });
  reg('termpocket.closeWindow', 'Close Window', async () => {
    const w = currentWindow();
    try { if (w) await w.close(); else window.close(); } catch (err) { wb.notify(`Could not close the window: ${errText(err)}`, { severity: 'error' }); }
  }, { category: 'File', keybinding: 'ctrl+shift+w' });
  reg('termpocket.quit', 'Quit TermPocket (Terminals Keep Running)', () => invoke('app_quit', { endTerminals: false }), { category: 'TermPocket' });
  reg('termpocket.quitEndTerminals', 'Quit TermPocket and End All Terminals', async () => {
    const i = await wb.dialog({
      message: 'Quit TermPocket and end all terminals?',
      detail: 'Every terminal of this PC ends, including programs running in them (also on your phone). Phones cannot connect until TermPocket starts again.',
      buttons: ['Quit and End Terminals', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i === 0) await invoke('app_quit', { endTerminals: true });
  }, { category: 'TermPocket' });

  /* ------------------------------------------------------------ status bar + title */
  wb.modulesReady.then(() => {
    installMachineStatus(wb, bridge);
    // No folder → no problems to count (statusbar.js keeps its item; this hides it).
    if (sourceKind === 'workspace') wb.status.add({ id: 'status.problems', side: 'left', order: 20, text: '', hidden: true });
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

  // Unsaved editor changes: ask before a reload drops them (closing the window is handled natively).
  window.addEventListener('beforeunload', (e) => {
    if (leaving || !anyEditorDirty()) return;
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
