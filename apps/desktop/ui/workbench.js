// TermPocket desktop app — an editor window (workbench.html, labels wb-main, wb-2, wb-3, …). Staged next to the web
// app (web/ is copied into the same folder), so the web modules are imported as ./js/...
//
// Windows: each one shows one place (This PC or a saved PC, and maybe one of its folders). Opening a
// place (app.openPlace) shows it in this window while it has no folder, else in a window of its own
// (window_open, which brings the window that shows it already to the front). A window can also show
// another place itself ("Open in This Window", Close Folder, a follow or a move below):
// app.switchTo(machineId, ws) backs up unsaved editors (or asks Save All / Don't Save / Cancel), flushes wb.state, retargets the window
// (window_switch) and reloads. The host asks a window without a folder for a switch with
// the `tp-switch` event (`TermPocket open <folder>`); the newest request wins. The title bar's place chip
// and Ctrl+R / ⌘R (switcher.js) list this computer's folders and every saved PC's.
//
// Mirror (PROTOCOL §10.7 workspace.focus, feature wsFocus): one folder focus per PC. A deliberate
// switch to a folder publishes it once the new page opened it; this window follows the focus that
// another device (the phone's Code tab, the Mac app, the PC app) publishes on the PC it shows —
// debounced, while this device is idle, without asking or taking the focus, unsaved editors backed
// up first ("Mirror folder changes from other devices", Welcome › This PC, per device). Only the one
// window of a PC follows: with several windows on it, each keeps its folder.
//
// Always-on (work continues when the PC is off): a window on another PC's folder moves to the copy of
// that folder on this computer once the PC has been offline for 30 s, its unsaved editors carried over
// as buffers of the copy, and the copy offers to go back when the PC is online again (see the section
// "always-on" below; app.alwaysOn tells the TERMINAL panel whose terminals' last output to list).
//
// Boot (blueprint §3, M2 spec §6.1):
//   1. invoke('window_boot') → {machineId: 'local'|<id>, ws: null|<ws>, device, titleBar, os} (the
//      window's current target; window.__TP_BOOT__, injected by the Rust side, is the fallback);
//      titleBar 'custom' (Windows) / 'overlay' (macOS): one title row with the window controls
//      (winframe.js) instead of a native title bar above the workbench's; os → html.os-<os> (Mac
//      fonts and ⌘ keys);
//   2. invoke('machine_connect', {id}) → {wsUrl, routes, token, name, machineId}: the token stays in
//      this page's memory. Another PC (M3 spec §8.1): its routes are raced in the window (routes.js:
//      Tailscale first, the relay with ?m= a second later, a typed address) and the first one that
//      answers as the expected machineId wins; offline → "offline since 12:40" and a retry with
//      backoff; a rejected pairing stops and offers "Pair again…"; a dead route is re-probed and
//      switched (Tailscale ↔ relay); learned routes are filtered and saved (D22);
//   3. Conn (web/js/conn.js, auth with `device`) to that machine's /ws, wait (briefly) for it to be
//      ready; a window for a folder (`ws`) also waits up to 10 s for the file services (the engine
//      advertises fs/git/workspace/state only once the services pipe is connected);
//   4. workspace.info {ws} → the folder; on failure the window opens without a folder and says why
//      (and reloads itself once the file services arrive, if they were what was missing);
//   5. createWorkbench(root, app, {source, placeKey}): the workspace source (backend.js: this PC's durable
//      terminals, plus the folder's files, git, state and unsaved buffers), or a VS Code window
//      (source-vscode.js) after "Open through a VS Code window" (remembered per window in
//      sessionStorage);
//   6. Welcome page (Open Folder, Clone, Recent) + "<PC> · phone access" status item (welcome.js),
//      the place chip and Open Recent (switcher.js).
// Hot exit: closing the window, a switch, Close Folder and Quit back up unsaved editors on the PC
// (wb.editors.backupAll, buffer.*) and flush wb.state before the page goes away.
// For other modules (H1–H4): app.openPlace, app.switchTo, app.local / machineId / pcEngineId() / thisEngineId() /
// thisComputerName() / thisComputerLabel() / os, app.thisComputer (this computer's engine from any
// window: call / features / on / pickFolder) and app.savedPcFor(engineMachineId).
// Everything OS-level goes through Tauri invoke (window.__TAURI__, withGlobalTauri). Remote strings are
// rendered with textContent only.

import { Conn, originId } from './js/conn.js';
import { windowsPtyOf } from './js/rtlview.js';
import { store, OS as UA_OS, setClipboardReader, setUrlOpener } from './js/ui.js';
import { createVsState } from './js/vsstate.js';
import { anyEditorDirty } from './js/editor.js';
import { createWorkbench } from './js/wb/shell.js';
import { createVscodeSource } from './js/wb/source-vscode.js';
import { createWorkspaceSource } from './js/wb/backend.js';
import { installWelcome, installMachineStatus, noFolderViews, cloneInTerminal, desktopRepoUi } from './js/wb/welcome.js';
import { pickRemoteFolder, openWorkspace, loadRecent, forgetWorkspace, folderName } from './js/wb/folders.js';
import {
  newRepository, publishRepository, addGitHubToken, removeGitHubToken, remoteParentPicker, startTerminal, isGitHubUrl,
} from './js/wb/newrepo.js';
import {
  MACHINE_RE, pickRoute, tryRoute, routeVerdict, relayHealth, filterRoutes, sameRoutes, httpOrigin,
  isVerifiedRoute, routeLabel, cacheGet, cachePut,
} from './js/routes.js';
import { addPlace, PLACES_KEY } from './js/wb/pcs.js';
import { agoText } from './js/wb/sync.js';
import {
  offlineMoveIn, planMove, updatedAt, movedText, backText, openCopyText, inSentence, moveKey, modelAuthority,
} from './js/wb/alwayson.js';
import { installWindowFrame } from './winframe.js';
import { installSwitcher } from './switcher.js';
import { installUpdates } from './updates.js';
// handoff: U1 imports begin
import { notifyOfflineFolder } from './js/wb/welcome.js';
// handoff: U1 imports end
// handoff: U2 imports begin
import {
  hasHandoff, mapOk, continueText, backOfferText, readContinued, continuedLive, CONTINUED_KEY, CATCHUP_WAIT_MS,
  STAY_HERE_TEXT, openInNewWindowText,
} from './js/wb/alwayson.js';
// handoff: U2 imports end

const SOURCE_KEY = 'termpocket.desktop.source'; // sessionStorage (per window): 'workspace' | 'vscode'
/**
 * sessionStorage: a switch is reloading the page ({label, reason}: label "my-repo on WINDOWS-PC" for
 * the boot text; reason 'user' (a deliberate switch: the folder it opens becomes the PC's folder
 * focus) or 'follow' (it follows another device's focus: never published)).
 */
const SWITCHING_KEY = 'termpocket.desktop.switching';
/**
 * sessionStorage: a switch to a copy on this computer of another PC's folder (always-on) —
 * {id, name, engineId, ws, localWs, note?}: the saved PC, its engine machineId and folder, the copy's
 * ws here, and what the page it loads says first (after a move: "<PC> is offline. You are on the copy…").
 */
const COPY_KEY = 'termpocket.desktop.copyOf';
/** buffer.put refuses more than this per file (services §3.12). */
const BUFFER_MAX_BYTES = 4 * 1024 * 1024;
/** A copy on this computer checks whether its PC is back this often (while it is offline / online). */
const COPY_POLL_OFFLINE_MS = 30000;
const COPY_POLL_ONLINE_MS = 60000;
/** store key (localStorage termpocket.mirror.follow, per device): follow other devices' folder focus. */
const MIRROR_KEY = 'mirror.follow';
/** sessionStorage: {machineId, rev} — the newest folder focus this window applied, published or let pass. */
const MIRROR_REV_KEY = 'termpocket.desktop.mirrorRev';
/** A follow waits for newer focus events (the newest wins) … */
const FOLLOW_DEBOUNCE_MS = 1500;
/** … and while this device is being used: input in the last 3 s (checked again every second). */
const FOLLOW_IDLE_MS = 3000;
const FOLLOW_RETRY_MS = 1000;
/**
 * Open while this device is being used: a dialog, quick pick or menu (base.js; the Command Palette
 * and Quick Open are palette.js .wbc-qi, c-common.js menus .wbc-menu), a pairing (the Add a PC
 * form, a computer code shown: pcs.js, welcome.js).
 */
const FOLLOW_BUSY_SELECTOR = '.wb-dialog, .wb-qi, .wb-menu, .wbc-qi, .wbc-menu, .tpw-add .tpw-form, .tpw-waiting:not([hidden]), .tpw-computer-code .tpw-code-big';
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
/** Another PC: retries while it is offline (ms), then every minute. */
const OFFLINE_RETRY_MS = [5000, 10000, 20000, 40000, 60000];
/** Re-probe after connection trouble: debounced, and at least this far apart. */
const REPROBE_DEBOUNCE_MS = 5000;
const REPROBE_GAP_MS = 15000;
/** While on the relay: check every 5 minutes whether the Tailscale route works (again). */
const TAILSCALE_CHECK_MS = 5 * 60 * 1000;
/** Short sockets to another PC (relay.share, devices.revoke). */
const SHORT_CALL_MS = 3000;
/** app.thisComputer from a window of another PC: wait this long for this computer's engine. */
const LOCAL_READY_MS = 8000;
/** … and close that socket after this long without calls or listeners. */
const LOCAL_IDLE_MS = 120000;
const LOCAL_NOT_RUNNING = 'TermPocket on this computer is not running yet.';

/** Routes of a machine_connect answer: `routes`, else the M2 `wsUrl` as a typed address. */
function routesOf(r) {
  if (r && Array.isArray(r.routes)) {
    const list = r.routes.filter((x) => x && typeof x.wsUrl === 'string' && x.wsUrl)
      .map((x) => ({ kind: typeof x.kind === 'string' ? x.kind : 'manual', wsUrl: x.wsUrl }));
    if (list.length) return list;
  }
  return r && typeof r.wsUrl === 'string' && r.wsUrl ? [{ kind: 'manual', wsUrl: r.wsUrl }] : [];
}
const validMachineId = (id) => (typeof id === 'string' && MACHINE_RE.test(id) ? id : null);

/** One line for the failures of a route race. */
function failureText(failed) {
  const list = Array.isArray(failed) ? failed : [];
  const f = list.find((x) => x.reason === 'old-relay') || list.find((x) => x.reason === 'wrong-pc') || list[0];
  if (!f) return '';
  if (f.reason === 'old-relay') return 'Your relay is older than 1.1 and serves another PC: update the relay (docs/relay.md).';
  if (f.reason === 'wrong-pc') return `Another PC answered at that address (${f.detail || 'wrong PC'}).`;
  if (f.reason === 'unknown-pc') return 'The relay has not seen this PC yet.';
  return f.detail ? String(f.detail) : '';
}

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

  // Switch requests from the host (tp-switch {machineId, ws}). Before the workbench exists there is
  // nothing to save: retarget and reload at once. Afterwards requestSwitch (below) queues them.
  let onSwitchRequest = null;
  let earlySwitching = false;
  const ownLabel = (() => { try { return String(currentWindow().label || ''); } catch { return ''; } })();
  const switchListening = listen('tp-switch', (p) => {
    // Every window hears it: only the one it names switches.
    if (p && typeof p.label === 'string' && ownLabel && p.label !== ownLabel) return;
    if (onSwitchRequest) { onSwitchRequest(p); return; }
    if (earlySwitching || !p || typeof p.machineId !== 'string' || !p.machineId) return;
    earlySwitching = true;
    const ws = typeof p.ws === 'string' && WS_RE.test(p.ws) ? p.ws : null;
    try {
      sessionStorage.removeItem(SOURCE_KEY);
      // The host asks for what the user opened (`TermPocket open <folder>`): a deliberate switch.
      sessionStorage.setItem(SWITCHING_KEY, JSON.stringify({ label: '', reason: 'user' }));
    } catch { /* storage unavailable */ }
    invoke('window_switch', { machineId: p.machineId, ws }).then((ok) => {
      if (ok !== false) { location.reload(); return; }
      // Another window shows that folder already: bring it to the front.
      earlySwitching = false;
      try { sessionStorage.removeItem(SWITCHING_KEY); } catch { /* storage unavailable */ }
      invoke('window_open', { machineId: p.machineId, ws }).catch((err) => console.warn('[termpocket] window_open failed', errText(err)));
    }, (err) => {
      earlySwitching = false;
      try { sessionStorage.removeItem(SWITCHING_KEY); } catch { /* storage unavailable */ }
      console.warn('[termpocket] window_switch failed', errText(err));
    });
  }).catch(() => {});

  // A switch reloaded this page: "Opening my-repo on WINDOWS-PC…" until the workbench is built.
  /** The switch that loaded this page ({label, reason}), or null: a cold launch or a plain reload. */
  let bootSwitch = null;
  try {
    const s = sessionStorage.getItem(SWITCHING_KEY);
    if (s) {
      sessionStorage.removeItem(SWITCHING_KEY);
      const j = JSON.parse(s);
      if (j && typeof j === 'object') bootSwitch = j;
      const el = rootEl.querySelector('.tpd-boot-text');
      if (el && j && typeof j.label === 'string' && j.label) el.textContent = `Opening ${j.label.slice(0, 200)}…`;
    }
  } catch { /* storage unavailable */ }
  /** 'user' (a deliberate switch: publish its folder), 'follow' (another device's focus) or null. */
  let bootReason = bootSwitch && (bootSwitch.reason === 'user' || bootSwitch.reason === 'follow') ? bootSwitch.reason : null;

  let BOOT = window.__TP_BOOT__ && typeof window.__TP_BOOT__ === 'object' ? window.__TP_BOOT__ : {};
  // The boot screen gets the OS's fonts at once (window_boot below carries the same os).
  if (['mac', 'windows', 'linux'].includes(BOOT.os)) {
    try { document.documentElement.classList.add(`os-${BOOT.os}`); } catch { /* ignore */ }
  }
  if (BOOT.dynamic) {
    // The window's current target (it changes with every switch; __TP_BOOT__ is the first one).
    try {
      // The listener first: the host sends tp-switch only to a page that asked window_boot.
      await switchListening;
      const b = await invoke('window_boot');
      if (b && typeof b === 'object') BOOT = { ...BOOT, ...b };
      // A new window for a place the user opened: as deliberate as a switch (told once).
      if (!bootReason && b && b.reason === 'user') bootReason = 'user';
    } catch (err) {
      console.warn('[termpocket] window_boot failed, using the boot script:', errText(err));
    }
  }
  /** 'mac' | 'windows' | 'linux': the host's OS, else the user agent's. */
  const os = ['mac', 'windows', 'linux'].includes(BOOT.os) ? BOOT.os : (UA_OS === 'mac' || UA_OS === 'linux' ? UA_OS : 'windows');
  try { document.documentElement.classList.add(`os-${os}`); } catch { /* ignore */ }
  // Right-click paste: WKWebView asks with a "Paste" bubble each time, so the Mac app reads the clipboard
  // itself (Windows: the webview's own clipboard is allowed, wins.rs).
  if (os === 'mac') setClipboardReader(() => invoke('clipboard_read'));
  // Ctrl+click on a link in a terminal (termlinks.js): the computer's default browser.
  setUrlOpener((url) => invoke('plugin:opener|open_url', { url }));
  const machineId = typeof BOOT.machineId === 'string' && BOOT.machineId ? BOOT.machineId : 'local';
  const bootWs = typeof BOOT.ws === 'string' && WS_RE.test(BOOT.ws) ? BOOT.ws : null;
  const bootDevice = typeof BOOT.device === 'string' ? BOOT.device.trim().slice(0, 64) : '';
  const machine = { id: machineId, name: '', local: machineId === 'local' };
  let sourceKind = 'workspace';
  try { if (sessionStorage.getItem(SOURCE_KEY) === 'vscode') sourceKind = 'vscode'; } catch { /* storage unavailable */ }

  installBrowserKeyGuard();
  // When this device was last used (keys, pointer, wheel): a follow waits while it is. Capture
  // phase, so the keys that xterm and Monaco stop count too.
  let lastInputAt = 0;
  for (const ev of ['keydown', 'pointerdown', 'wheel']) {
    window.addEventListener(ev, () => { lastInputAt = Date.now(); }, { capture: true, passive: true });
  }
  /** Native folder dialogs open now (they send the page no input events): a follow waits. */
  let nativeDialogs = 0;
  /** invoke('pick_folder') (the OS folder dialog); its close counts as input (the folder opens next). */
  async function pickFolderNative() {
    nativeDialogs++;
    try {
      return await invoke('pick_folder');
    } finally {
      nativeDialogs--;
      lastInputAt = Date.now();
    }
  }
  try { installWindowFrame({ root: rootEl, getWindow: currentWindow, titleBar: BOOT.titleBar }); } catch (err) { console.warn('[termpocket] window frame', err); }

  let wb = null;          // the workbench, once built (handlers below may run before that)
  let welcomeApi = null;  // installWelcome's {show, repair, …}, once installed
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
  const conn = new Conn({ getToken: () => (cred ? cred.token : null), url: 'ws://127.0.0.1/ws', device: bootDevice, client: 'desktop' });
  // Before the first connect: the shared VS Code window list refreshes on every 'ready'.
  const vs = createVsState(conn);

  // Another PC (M3 spec §8.1): its routes, the one in use, and the machine's state for the status
  // bar, the title and the Welcome page.
  let routes = [];             // [{kind, wsUrl}] of the last machine_connect
  let routeKind = machine.local ? 'local' : null; // the route the connection uses
  let expectedMachine = null;  // machineId the PC must answer with (D9)
  let touched = false;         // machine_connect marked the PC as used once; later calls are probes (D20)
  let manualBad = false;       // the typed address answered "bad token": another PC has that address now
  let offlineAttempt = 0;
  let probeTimer = null;
  let probeDue = 0;
  let lastProbeAt = 0;
  let closesWithoutReady = 0;
  let stoppingOnPurpose = false;
  let rejectedAt = 0;          // when the pairing was refused (a newer pairedAt in the cache = paired again)
  let mstate = { state: machine.local ? 'online' : 'connecting', since: null, detail: '' };
  const mstateListeners = new Set();
  const early = []; // notifications raised before the workbench exists

  function notifyWb(message, opts) {
    if (wb) wb.notify(message, opts);
    else early.push([message, opts]);
  }
  function setMachineState(next) {
    const prev = mstate;
    mstate = { state: next.state, since: next.since ?? null, detail: next.detail || '' };
    if (prev.state === mstate.state && prev.since === mstate.since && prev.detail === mstate.detail) return;
    for (const fn of [...mstateListeners]) {
      try { fn({ ...mstate }); } catch (err) { console.error('[termpocket] machine-state listener failed', err); }
    }
    updateTitle();
  }
  /** conn.stop() that our own close handlers ignore (route switch, offline, rejected). */
  function stopConn() {
    stoppingOnPurpose = true;
    try { conn.stop(); } finally { stoppingOnPurpose = false; }
  }

  function connect() {
    if (connecting) return connecting;
    clearTimeout(connectTimer);
    connecting = (async () => {
      try {
        if (machine.local) await connectLocal();
        else await connectRemote();
      } catch (err) {
        connectAttempt++;
        const delay = Math.min(30000, 1000 * 2 ** Math.min(connectAttempt, 5));
        console.warn(`[termpocket] machine_connect failed (retry in ${delay} ms):`, errText(err));
        connectError = errText(err);
        if (!machine.local && mstate.state !== 'rejected') {
          setMachineState({ state: 'offline', since: (cacheGet(machineId) || {}).lastSeen || null, detail: connectError });
        }
        connectTimer = setTimeout(() => connect(), delay);
      } finally {
        connecting = null;
      }
    })();
    return connecting;
  }

  /** This PC: the engine (or the previous install) on loopback. */
  async function connectLocal() {
    const r = await invoke('machine_connect', { id: machineId });
    const first = routesOf(r)[0];
    if (!first || !r.token) throw new Error('No address or pairing token is known for this PC.');
    const next = { wsUrl: String(first.wsUrl), token: String(r.token), name: r.name ? String(r.name) : '' };
    const changed = !cred || cred.wsUrl !== next.wsUrl || cred.token !== next.token;
    cred = next;
    if (next.name) machine.name = next.name;
    connectAttempt = 0;
    if (changed) { conn.stop(); conn.url = next.wsUrl; conn.start(); }
    else if (conn.status === 'offline' || conn.status === 'idle') conn.reconnectNow();
    updateTitle();
  }

  /** Another PC: race its routes, then connect through the winner (or wait offline / stop rejected). */
  async function connectRemote() {
    if (mstate.state === 'rejected') return;
    lastProbeAt = Date.now();
    const r = await invoke('machine_connect', touched ? { id: machineId, probe: true } : { id: machineId });
    touched = true;
    connectAttempt = 0;
    if (!r || !r.token) throw new Error('No pairing token is saved for this PC.');
    if (r.name) machine.name = String(r.name);
    routes = routesOf(r);
    if (!routes.length) throw new Error(`No address is saved for ${machine.name || 'this PC'}.`);
    expectedMachine = validMachineId(r.machineId);
    const token = String(r.token);
    const tried = manualBad ? routes.filter((x) => x.kind !== 'manual') : routes;
    if (!tried.length) { setRejected('rejected', false); return; }
    const res = await pickRoute(tried, { token, device: bootDevice, machineId: expectedMachine, probe: false });
    if (mstate.state === 'rejected' || leaving) return;
    const verdict = routeVerdict(res);
    // The typed address refused the pairing (also when another route won): leave it out from now on.
    const manualRefused = (res.failed || []).some((f) => f && f.manualRejected);
    if (manualRefused) {
      manualBad = true;
      cachePut(machineId, { manualRejectedAt: Date.now() }); // the Welcome probes skip it too (pcs.js)
    }
    if (verdict === 'ok') {
      offlineAttempt = 0;
      useRoute(res.route, token);
      return;
    }
    if (verdict === 'rejected' || verdict === 'revoked') { setRejected(verdict, true); return; }
    if (manualRefused && !routes.some((x) => x.kind !== 'manual')) { setRejected('rejected', false); return; }
    // The connection came back by itself while the race ran (Conn retries too): keep it.
    if (conn.online) return;
    await goOffline(res.failed);
  }

  /** Connect the window through `route` (a no-op when it already does). */
  function useRoute(route, token) {
    const prevKind = routeKind;
    const next = { wsUrl: route.wsUrl, token, name: machine.name };
    const changed = !cred || cred.wsUrl !== next.wsUrl || cred.token !== next.token;
    cred = next;
    routeKind = route.kind;
    if (!conn.online) setMachineState({ state: 'connecting', since: null, detail: '' });
    if (changed) {
      stopConn();
      conn.url = next.wsUrl;
      conn.start();
    } else if (!conn.online) {
      conn.reconnectNow();
    }
    if (prevKind && prevKind !== route.kind) {
      const name = machine.name || 'the PC';
      const how = route.kind === 'relay' ? 'through the relay' : route.kind === 'tailscale' ? 'over Tailscale' : 'at its saved address';
      notifyWb(`Connected to ${name} ${how}`, { timeout: 4000 });
    }
    updateTitle();
  }

  /** No route answered: "offline since …", and try again with backoff (5 s → 60 s). */
  async function goOffline(failed) {
    stopConn();
    let since = (cacheGet(machineId) || {}).lastSeen || null;
    const relayRoute = routes.find((x) => x.kind === 'relay');
    if (relayRoute && expectedMachine) {
      const health = await relayHealth(httpOrigin(relayRoute.wsUrl), expectedMachine);
      if (health && health.lastSeen) since = health.lastSeen;
    }
    if (mstate.state === 'rejected' || leaving) return;
    setMachineState({ state: 'offline', since, detail: failureText(failed) });
    const delay = OFFLINE_RETRY_MS[Math.min(offlineAttempt, OFFLINE_RETRY_MS.length - 1)];
    offlineAttempt++;
    scheduleProbe(delay);
  }

  /** The pairing was refused: stop, remember it (verified routes only, D20) and offer "Pair again…". */
  function setRejected(kind, remember) {
    clearTimeout(probeTimer);
    probeTimer = null;
    probeDue = 0;
    stopConn();
    rejectedAt = Date.now();
    if (remember) cachePut(machineId, { rejected: true });
    setMachineState({ state: 'rejected', since: null, detail: kind });
    const name = machine.name || 'The PC';
    notifyWb(kind === 'revoked' ? `${name} removed this computer from its devices.` : `${name} rejected the saved pairing.`, {
      severity: 'error', timeout: 120000,
      actions: [{ label: 'Pair again…', run: () => repairThis() }],
    });
  }
  function repairThis() {
    if (!wb) return;
    Promise.resolve(wb.commands.run('workbench.action.openWelcome')).catch(() => {});
    if (welcomeApi) welcomeApi.repair(machineId);
  }
  /** This PC was paired again (pcs.js, Welcome): connect with the new token. */
  function onRepaired(id) {
    if (machine.local || id !== machineId) return;
    rejectedAt = 0;
    manualBad = false;
    offlineAttempt = 0;
    setMachineState({ state: 'connecting', since: null, detail: '' });
    connect();
  }

  /** The next route race in `ms` (an earlier one already planned wins). */
  function scheduleProbe(ms) {
    if (machine.local || mstate.state === 'rejected' || leaving) return;
    const due = Date.now() + ms;
    if (probeTimer && probeDue <= due) return;
    clearTimeout(probeTimer);
    probeDue = due;
    probeTimer = setTimeout(() => {
      probeTimer = null;
      probeDue = 0;
      if (!conn.online) connect();
    }, ms);
  }
  /** Re-probe after connection trouble: debounced 5 s, at least 15 s after the last race. */
  const reprobeSoon = () => scheduleProbe(Math.max(REPROBE_DEBOUNCE_MS, lastProbeAt + REPROBE_GAP_MS - Date.now()));

  conn.on('unauthorized', async ({ reason } = {}) => {
    // A socket we stopped ourselves (route switch) while its refused auth waited for the PC's close
    // reason: `cred`/`routeKind` already describe the new route, which must not be marked rejected.
    if (stoppingOnPurpose) return;
    if (!cred || reason === 'not paired') return;
    // This PC: the token may have changed (moved install, new pairing) — read it again once.
    if (machine.local && rejectedToken !== cred.token) {
      rejectedToken = cred.token;
      cred = null;
      await connect();
      return;
    }
    if (machine.local) {
      notifyWb('TermPocket on this PC rejected the pairing token. Restart TermPocket from the tray.', { severity: 'error' });
      return;
    }
    const kind = reason === 'revoked' ? 'revoked' : 'rejected';
    if (routeKind === 'manual') {
      // The typed address may belong to another TermPocket PC now (DHCP): try the other routes once.
      manualBad = true;
      cachePut(machineId, { manualRejectedAt: Date.now() });
      if (routes.some((x) => x.kind !== 'manual')) { connect(); return; }
      setRejected(kind, false);
      return;
    }
    setRejected(kind, isVerifiedRoute({ kind: routeKind, wsUrl: cred.wsUrl }));
  });

  if (!machine.local) {
    conn.on('ready', () => {
      closesWithoutReady = 0;
      offlineAttempt = 0;
      setMachineState({ state: 'online', since: null, detail: '' });
      const seen = { lastSeen: Date.now(), route: routeKind, rejected: undefined };
      if (routeKind === 'manual') seen.manualRejectedAt = undefined; // the typed address works again
      cachePut(machineId, seen);
      learnRoutes().catch((err) => console.warn('[termpocket] routes not saved:', errText(err)));
    });
    conn.on('down', () => {
      cachePut(machineId, { lastSeen: Date.now() });
      if (mstate.state === 'online') setMachineState({ state: 'connecting', since: null, detail: '' });
    });
    conn.on('closed', (e) => {
      if (stoppingOnPurpose || mstate.state === 'rejected' || mstate.state === 'offline') return;
      const code = Number(e && e.code);
      if (code === 4401) return; // 'unauthorized' handles it
      closesWithoutReady++;
      if (code === 4503 || code === 4404 || code === 4504) { reprobeSoon(); return; }
      // Tailscale switched off on this computer: the socket fails with 1006 again and again.
      if ((closesWithoutReady >= 2 && routes.length > 1) || closesWithoutReady >= 3) reprobeSoon();
    });
    window.addEventListener('online', () => { if (mstate.state === 'offline') reprobeSoon(); });
    // Paired again from the Welcome page of another window (pcs.js writes pairedAt to the shared
    // cache; 'storage' fires in the other windows only): connect with the new token.
    window.addEventListener('storage', (e) => {
      if (mstate.state !== 'rejected' || !rejectedAt || (e && e.key !== null && e.key !== `termpocket.pcs.${machineId}`)) return;
      const c = cacheGet(machineId) || {};
      if (!c.rejected && Number(c.pairedAt) > rejectedAt) onRepaired(machineId);
    });
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible' && mstate.state === 'offline') reprobeSoon();
    });
    // On the relay with a Tailscale route: move back to Tailscale once it works again.
    setInterval(async () => {
      if (routeKind !== 'relay' || !conn.online || !cred || mstate.state !== 'online') return;
      const ts = routes.find((x) => x.kind === 'tailscale');
      if (!ts) return;
      const token = cred.token;
      const res = await tryRoute(ts.wsUrl, { token, device: bootDevice, machineId: expectedMachine, probe: true, timeoutMs: 2500 });
      if (res.ok && routeKind === 'relay' && conn.online && cred && cred.token === token) useRoute(ts, token);
    }, TAILSCALE_CHECK_MS);
  }

  /**
   * After 'ready' from another PC: remember the routes it advertises, filtered (D22), and its
   * machineId — only from an M3 PC (`routes` in the auth result) that is the saved machine.
   */
  async function learnRoutes() {
    const info = conn.info || {};
    if (!Array.isArray(info.routes)) return;
    const list = await invoke('machines_list');
    const saved = (Array.isArray(list) ? list : []).find((m) => m && m.id === machineId);
    if (!saved) return;
    const mid = validMachineId(info.machineId);
    const savedMid = validMachineId(saved.machineId);
    if (savedMid && mid !== savedMid) return;
    const savedRoutes = saved.routes && typeof saved.routes === 'object' ? saved.routes : {};
    const next = filterRoutes(info.routes, { usedOrigin: httpOrigin(conn.url), saved: savedRoutes });
    // An M2 entry whose typed address is the relay itself: with ?m= known it would only reach the
    // relay's default PC.
    if (mid && next.manual && next.relay && next.manual === next.relay) delete next.manual;
    if (!next.tailscale && !next.relay && !next.manual) return;
    if (sameRoutes(next, savedRoutes) && mid === savedMid) return;
    const input = { id: machineId, name: saved.name || machine.name || '', routes: next };
    if (mid) input.machineId = mid;
    await invoke('machine_save', { machine: input });
    if (mid) expectedMachine = mid;
  }

  /** machine_connect (as a probe) + the route race for a short socket to a saved PC. */
  async function shortCall(savedId, after) {
    const r = await invoke('machine_connect', { id: savedId, probe: true });
    if (!r || !r.token) throw new Error('No pairing is saved for that PC.');
    const res = await pickRoute(routesOf(r), { token: String(r.token), device: bootDevice, machineId: validMachineId(r.machineId), probe: true, after });
    if (!res.route) {
      const why = failureText(res.failed);
      throw new Error(`Could not reach ${r.name || 'that PC'}${why ? `: ${why}` : ''}.`);
    }
    if (res.error) throw res.error;
    return res.value;
  }
  /** relay.share {} on a saved PC (D13: the relay's address and key, for "Use the same relay"). */
  const relayShare = (savedId) => shortCall(savedId, (call) => call('relay.share', {}, 10000));

  /* ------------------------------------------------------------ Upload / Get (M4 §12.0) */
  const coded = (message, code) => Object.assign(new Error(message), { code });
  /** Tauri command errors arrive as strings: make them Errors (their text is shown verbatim). */
  const keyCall = (cmd, args) => invoke(cmd, args).catch((err) => { throw err instanceof Error ? err : new Error(errText(err)); });
  /** The host's sync-key commands (the host refuses all but status in windows of another PC, RV4). */
  const syncKey = {
    status: () => keyCall('sync_key_status'),
    create: () => keyCall('sync_key_create'),
    code: () => keyCall('sync_key_code'),
    set: (code) => keyCall('sync_key_set', { code: String(code ?? '') }),
    rotate: () => keyCall('sync_key_rotate'),
    forget: () => keyCall('sync_key_forget'),
  };

  /**
   * One socket to a saved PC that runs `after(call, info)` exactly once: the route race only
   * probes, then the winning route alone gets the work (a call that must not run twice, like an
   * enrolment that mints a secret or an export whose pages are imported here).
   */
  async function oneCall(savedId, after, { timeoutMs = 10000 } = {}) {
    const r = await invoke('machine_connect', { id: savedId, probe: true });
    const name = (r && r.name) || 'That PC';
    if (!r || !r.token) throw coded(`No pairing is saved for ${name}.`, 'E_NOROUTE');
    const opts = { token: String(r.token), device: bootDevice, machineId: validMachineId(r.machineId), probe: true };
    const pick = await pickRoute(routesOf(r), opts);
    if (!pick.route) {
      const verdict = routeVerdict(pick);
      if (verdict === 'rejected' || verdict === 'revoked') throw coded(`${name} refused this computer's pairing: pair again (Welcome › PCs).`, 'E_REJECTED');
      const why = failureText(pick.failed);
      throw coded(`Could not reach ${name}${why ? `: ${why}` : ''}.`, 'E_NOROUTE');
    }
    const res = await tryRoute(pick.route.wsUrl, { ...opts, timeoutMs, after: (call, info) => after(call, info, name) });
    if (!res.ok) throw coded(`Could not reach ${name}${res.detail ? `: ${res.detail}` : ''}.`, 'E_NOROUTE');
    if (res.error) throw res.error;
    return res.value;
  }

  /** syncnet.enroll on a saved PC: Upload/Get credentials for this computer on that PC's server. */
  async function syncEnroll(savedId) {
    const mid = hostStatus && typeof hostStatus.machineId === 'string' && hostStatus.machineId ? hostStatus.machineId : null;
    if (!mid) throw new Error('TermPocket on this computer is still starting: try again in a moment.');
    const name = (bootDevice || (hostStatus && hostStatus.hostname) || (conn.info && conn.info.hostname) || 'Computer').slice(0, 64);
    const res = await oneCall(savedId, (call, info, pcName) => {
      const feats = info && Array.isArray(info.features) ? info.features : [];
      if (!feats.includes('sync')) throw coded(`${pcName} runs an older TermPocket without Upload/Get: update it`, 'E_SYNC_OLD');
      return call('syncnet.enroll', { machineId: mid, name }, 20000);
    });
    if (!res || typeof res.url !== 'string' || typeof res.id !== 'string' || typeof res.secret !== 'string') throw new Error('That PC sent incomplete Upload/Get credentials.');
    return res;
  }

  /** Saved PCs for "Get directly from an online PC…": probed (at most 3 at a time), refused ones not. */
  async function syncPeerList() {
    const list = await invoke('machines_list');
    const saved = (Array.isArray(list) ? list : []).filter((m) => m && typeof m.id === 'string' && m.id !== 'local' && m.local !== true);
    const out = new Array(saved.length);
    const probe = async (m) => {
      const cached = cacheGet(m.id) || {};
      const base = { id: m.id, name: String(m.name || 'A PC'), online: false, route: cached.route || null, lastSeen: Number(cached.lastSeen) || null, state: 'offline' };
      if (cached.rejected) return { ...base, state: 'rejected' };
      try {
        const r = await invoke('machine_connect', { id: m.id, probe: true });
        if (!r || !r.token) return base;
        const res = await pickRoute(routesOf(r), { token: String(r.token), device: bootDevice, machineId: validMachineId(r.machineId), probe: true });
        const verdict = routeVerdict(res);
        if (verdict === 'ok') {
          const now = Date.now();
          cachePut(m.id, { lastSeen: now, route: res.route.kind });
          return { ...base, online: true, route: res.route.kind, lastSeen: now, state: 'online' };
        }
        return verdict === 'rejected' || verdict === 'revoked' ? { ...base, state: 'rejected' } : base;
      } catch {
        return base;
      }
    };
    let next = 0;
    const worker = async () => { while (next < saved.length) { const i = next++; out[i] = await probe(saved[i]); } };
    await Promise.all([worker(), worker(), worker()]);
    return out.filter(Boolean);
  }

  /**
   * sync.export page by page on a saved PC (60 s per page, following page.next), each page handed to
   * onPage before the next is asked for → the number of pages.
   */
  function syncExport(savedId, params, onPage) {
    return oneCall(savedId, async (call, info, pcName) => {
      const feats = info && Array.isArray(info.features) ? info.features : [];
      if (!feats.includes('sync')) throw coded(`${pcName} runs an older TermPocket without Upload/Get: update it`, 'E_SYNC_OLD');
      let cursor = null;
      let pages = 0;
      for (;;) {
        const p = { ...params };
        if (cursor) p.cursor = cursor;
        else delete p.cursor;
        const page = await call('sync.export', p, 60000);
        pages++;
        await onPage(page);
        const nextCursor = page && typeof page.next === 'string' && page.next ? page.next : null;
        if (!nextCursor) return pages;
        if (nextCursor === cursor || pages >= 2000) throw coded(`${pcName} sent an export that does not end`, 'E_SYNC_DAMAGED');
        cursor = nextCursor;
      }
    });
  }
  /** Before a PC is removed: take this computer off its devices (best effort, ≤ 3 s, errors ignored). */
  async function forgetRemote(savedId) {
    const work = (async () => {
      if ((cacheGet(savedId) || {}).rejected) return;
      const list = await invoke('machines_list');
      const m = (Array.isArray(list) ? list : []).find((x) => x && x.id === savedId);
      const own = m && typeof m.deviceId === 'string' && m.deviceId.startsWith('d_') ? m.deviceId : null;
      if (!own) return;
      await shortCall(savedId, (call) => call('devices.revoke', { id: own }, SHORT_CALL_MS));
    })();
    await Promise.race([work.catch(() => {}), sleep(SHORT_CALL_MS)]);
  }
  /** relay.* on this PC's own engine (only a window of this PC may change its relay). */
  function localRequest(m, p, timeout) {
    if (!machine.local) return Promise.reject(new Error('Only a window of this PC can change its relay.'));
    return conn.request(m, p, { timeout });
  }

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

  // Another PC may take a while to answer (or be offline): the window opens meanwhile.
  if (machine.local) await connect();
  else await Promise.race([connect(), sleep(READY_WAIT_MS)]);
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
  // handoff: U1 begin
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
  // handoff: U1 end

  /* ------------------------------------------------------------ app object for the workbench */
  const app = {
    conn,
    vs,
    desktop: true,
    /* H2: what this window shows */
    /** The window shows this computer. */
    local: machine.local,
    /** 'local' or the saved PC's id. */
    machineId,
    /** 'mac' | 'windows' | 'linux'. */
    os,
    /** The shown PC's engine machineId (from its auth), or null. */
    pcEngineId: () => (conn.info && typeof conn.info.machineId === 'string' && conn.info.machineId ? conn.info.machineId : null),
    /** This computer's engine machineId (host status), or null. */
    thisEngineId: () => (hostStatus && typeof hostStatus.machineId === 'string' && hostStatus.machineId ? hostStatus.machineId : null),
    /** This computer's name (what other devices see). */
    thisComputerName: () => bootDevice || (hostStatus && typeof hostStatus.hostname === 'string' && hostStatus.hostname ? hostStatus.hostname : '') || 'This computer',
    thisComputerLabel: () => (os === 'mac' ? 'This Mac' : 'This PC'),
    /** xterm `windowsPty` option derived from the PC's Windows build (better reflow with ConPTY). */
    windowsPty: null,
    setBadge() { /* no tab bar in the desktop app */ },
    noteSysInfo(sysInfo) {
      // Windows only: a Mac's sys.info.os ("Darwin Kernel …") matched the old /win/ test.
      const w = windowsPtyOf(sysInfo, conn.info && conn.info.platform);
      if (w) app.windowsPty = w;
    },
    machineName: () => machine.name || (conn.info && conn.info.hostname ? String(conn.info.hostname) : '') || 'This PC',
    openFolder: () => openFolder().catch(report),
    reveal: undefined,
    clone: () => cloneRepo().catch(report),
    newRepo: () => newRepo().catch(report),
    publishRepo: (p) => publishRepo(p).catch(report),
  };
  Object.defineProperty(app, 'deviceName', { get: deviceLabel, enumerable: true });
  /** H3: this computer's own engine, from any window. */
  app.thisComputer = createThisComputer();
  /** H4: the saved PC whose engine is `engineMachineId` ({id: 'local', name} for this computer), or null. */
  app.savedPcFor = async (engineMachineId) => {
    if (typeof engineMachineId !== 'string' || !engineMachineId) return null;
    if (engineMachineId === app.thisEngineId()) return { id: 'local', name: app.thisComputerName() };
    const list = await invoke('machines_list');
    const m = (Array.isArray(list) ? list : []).find((x) => x && typeof x.id === 'string' && x.machineId === engineMachineId);
    if (!m) return null;
    if (m.id === 'local' || m.local === true) return { id: 'local', name: app.thisComputerName() };
    return { id: m.id, name: String(m.name || '').slice(0, 64) || 'PC' };
  };
  /** Open a place: here while this window has no folder, else in a window of its own (see openPlace). */
  app.openPlace = (id, ws, hint) => openPlace(id, ws, hint);
  /** Another window shows that folder. */
  app.openElsewhere = (id, ws) => openElsewhere(id, ws);
  /** H1: switch this window to another place (see switchTo). */
  app.switchTo = (id, ws, hint) => switchTo(id, ws, hint);
  /**
   * Always-on (the section below): offlinePc() → {engineId, name, ws} of the PC whose folder this window
   * shows (or whose copy it is) while that PC is offline, else null; onChange(fn) → off when that changes.
   */
  const aoListeners = new Set();
  const aoBootAt = Math.floor(Number(globalThis.performance && performance.timeOrigin)) || Date.now(); // this page loaded
  let aoOfflineAt = 0;       // when this window saw its PC turn offline (0: it is not offline)
  let aoWasOffline = false;  // what app.alwaysOn last told
  let aoMoveTimer = 0;
  let aoMoving = false;
  let aoMoveDone = false;    // this offline period: a move was tried and told (again only after online)
  let aoPcLinks = null;      // the PC's sync.links of this folder, read while online (its top folders)
  let aoSavedEngine = null;  // the saved PC's engine machineId (machines_list): a window that never connected
  let copyPc = null;         // a copy here: {savedId, engineId, name, ws (the PC's folder), offline, seenOffline}
  let aoPollTimer = 0;
  let aoPolling = false;
  const aoPcEngine = () => app.pcEngineId() || expectedMachine || aoSavedEngine;
  // handoff: U2 begin
  app.alwaysOn = {
    offlinePc: () => aoOfflinePc(),
    onChange(fn) { aoListeners.add(fn); return () => aoListeners.delete(fn); },
    /** The switcher's "Open the copy on This Mac" on this window's own folder: the move, now. */
    openCopy: () => aoTryMove({ now: true }),
    /**
     * 2.4 (handoff): the other computer this window's folder is of, on or off — {engineId, name, ws (its
     * folder there), online, remote (this window shows it)} — or null (a folder of this computer only).
     */
    pcOfFolder: () => aoPcOfFolder(),
  };
  // handoff: U2 end

  /**
   * app.thisComputer: in a window of this computer its own connection; in a window of another PC a
   * second, lazy Conn to this computer's engine (machine_connect {id:'local'}: address and token in
   * memory only), ready within 8 s or "TermPocket on this computer is not running yet.", closed after
   * 120 s without calls or listeners and opened again on demand.
   */
  function createThisComputer() {
    const pickLocalFolder = async () => {
      const p = await pickFolderNative();
      return typeof p === 'string' && p ? p : null;
    };
    if (machine.local) {
      return {
        call: (m, p, o) => conn.request(m, p || {}, { timeout: (o && o.timeout) || 30000 }),
        features: async () => features(),
        on: (ev, fn) => conn.on(ev, fn),
        pickFolder: () => pickLocalFolder(),
      };
    }
    let lconn = null;
    let ltoken = null;
    let starting = null;
    let idleTimer = 0;
    let listeners = 0;
    let inflight = 0;
    const getConn = () => {
      if (!lconn) lconn = new Conn({ getToken: () => ltoken, url: 'ws://127.0.0.1/ws', device: bootDevice, client: 'desktop' });
      return lconn;
    };
    function touch() {
      clearTimeout(idleTimer);
      idleTimer = setTimeout(() => {
        idleTimer = 0;
        if (listeners > 0 || inflight > 0) { touch(); return; }
        if (lconn) { try { lconn.stop(); } catch { /* ignore */ } }
        ltoken = null; // the next call fetches the address and token again and starts the socket
      }, LOCAL_IDLE_MS);
    }
    function ensure() {
      const c = getConn();
      touch();
      if (c.online) return Promise.resolve(c);
      if (!starting) {
        starting = (async () => {
          const r = await invoke('machine_connect', { id: 'local' });
          const first = routesOf(r)[0];
          if (!first || !r || !r.token) throw new Error(LOCAL_NOT_RUNNING);
          const url = String(first.wsUrl);
          const fresh = ltoken !== String(r.token) || c.url !== url;
          ltoken = String(r.token);
          if (fresh || c.status === 'idle') { try { c.stop(); } catch { /* ignore */ } c.url = url; c.start(); }
          else if (!c.online) c.reconnectNow();
          const ok = await new Promise((resolve) => {
            if (c.online) { resolve(true); return; }
            const t = setTimeout(() => { off(); resolve(false); }, LOCAL_READY_MS);
            const off = c.on('ready', () => { clearTimeout(t); off(); resolve(true); });
          });
          if (!ok) throw new Error(LOCAL_NOT_RUNNING);
          return c;
        })().finally(() => { starting = null; });
      }
      return starting;
    }
    return {
      async call(m, p, o) {
        inflight++;
        try {
          const c = await ensure();
          return await c.request(m, p || {}, { timeout: (o && o.timeout) || 30000 });
        } finally {
          inflight--;
          touch();
        }
      },
      async features() {
        const c = await ensure();
        return c.info && Array.isArray(c.info.features) ? c.info.features.slice() : [];
      },
      on(ev, fn) {
        const off = getConn().on(ev, fn);
        listeners++;
        ensure().catch((err) => console.warn('[termpocket] this computer:', errText(err)));
        let done = false;
        return () => {
          if (done) return;
          done = true;
          listeners--;
          try { off(); } catch { /* ignore */ }
          touch();
        };
      },
      pickFolder: () => pickLocalFolder(),
    };
  }
  // Upload / Get (M4 §12.0): the key API in every window (the UI manages keys only in windows of this
  // computer; the host enforces it), the other PCs for "Get directly" only in windows of this computer.
  app.syncKey = syncKey;
  if (machine.local) app.syncPeers = { list: syncPeerList, export: syncExport };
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
      const p = await pickFolderNative();
      return typeof p === 'string' && p ? p : null;
    }
    return pickRemoteFolder({ conn, quickPick: (items, o) => wb.quickPick(items, o), notify: (m, o) => wb.notify(m, o) });
  }

  /** Open Folder… of the PC this window shows (openPlace: here, or in a window of its own). */
  async function openFolder() {
    if (!canOpenFolder()) { if (wb) wb.notify(NO_SERVICES, { severity: 'info' }); return; }
    if (machine.local) {
      await openLocalFolder();
      return;
    }
    const path = await pickRemoteFolder({ conn, quickPick: (items, o) => wb.quickPick(items, o), notify: (m, o) => wb.notify(m, o) });
    if (!path) return;
    const opened = await openWorkspace(conn, path);
    if (!opened || typeof opened.ws !== 'string') throw new Error('The PC did not open that folder.');
    await openPlace(machineId, opened.ws, { name: opened.name || folderName(path) });
  }
  /** Open Folder on This Mac / This PC… (from any window): the native dialog, then open it. */
  async function openLocalFolder() {
    const p = await pickFolderNative();
    if (typeof p !== 'string' || !p) return;
    const opened = await invoke('folder_open', { path: p });
    if (!opened || typeof opened.ws !== 'string') throw new Error('This computer did not open that folder.');
    await openPlace('local', opened.ws, { name: opened.name || folderName(p), pcName: app.thisComputerName() });
  }

  function cloneRepo() {
    if (!canOpenFolder()) { if (wb) wb.notify(NO_SERVICES, { severity: 'info' }); return Promise.resolve(null); }
    return cloneInTerminal(wb, { pickFolder, ws: info ? bootWs : null });
  }

  /* ------------------------------------------------------------ new repository / GitHub (newrepo.js) */
  const canGit = () => canOpenFolder() && features().includes('git');
  function noGit() {
    if (wb) wb.notify(NO_SERVICES, { severity: 'info' });
    return Promise.resolve(null);
  }
  /** gh auth login (a fixed command) in a new terminal of the PC, shown in the panel. */
  async function openRepoTerminal(cmd, { cwd } = {}) {
    await startTerminal(conn, cmd, { cwd, ws: info ? bootWs : null });
    try { wb.panel.show('terminal', { focus: true }); } catch { /* no terminal panel */ }
  }
  /** "Open on GitHub": only https://github.com/ links, in the default browser. */
  function openGitHubUrl(url) {
    if (!isGitHubUrl(url)) return Promise.resolve();
    return invoke('plugin:opener|open_url', { url });
  }
  /** The new repository's folder (openPlace: here, or in a window of its own). */
  async function openNewRepo({ ws, path }) {
    if (machine.local) {
      const opened = await invoke('folder_open', { path: String(path) });
      if (!opened || typeof opened.ws !== 'string') throw new Error('This computer did not open that folder.');
      await openPlace('local', opened.ws, { name: opened.name || folderName(String(path)) });
      return;
    }
    await openPlace(machineId, String(ws), { name: folderName(String(path || '')) });
  }
  /** New Repository…: a folder of the PC with git init, start files, a first commit, maybe GitHub. */
  function newRepo() {
    if (!canGit()) return noGit();
    return newRepository({
      conn,
      ui: desktopRepoUi(wb),
      pickParent: machine.local ? pickFolder : remoteParentPicker({ conn, quickPick: (items, o) => wb.quickPick(items, o), notify: (m, o) => wb.notify(m, o) }),
      open: openNewRepo,
      openTerminal: openRepoTerminal,
      openUrl: openGitHubUrl,
    });
  }
  /** Publish to GitHub… for a repository of this window's folder ({ws, root}). */
  function publishRepo({ ws, root = null } = {}) {
    if (!canGit()) return noGit();
    return publishRepository({ conn, ui: desktopRepoUi(wb), ws: ws || bootWs, root, openTerminal: openRepoTerminal, openUrl: openGitHubUrl });
  }

  /**
   * fn(call) against PC `id` → fn's result: this window's own socket, this computer's engine
   * (app.thisComputer), or one socket to another saved PC that stays open while fn runs (oneCall).
   * call(m, p, {timeout}?) → Promise (conn.request-like; 15 s by default).
   */
  function pcCall(id, fn) {
    const ms = (o) => (o && Number(o.timeout)) || 15000;
    if (id === machineId) return Promise.resolve().then(() => fn((m, p, o) => conn.request(m, p || {}, { timeout: ms(o) })));
    if (id === 'local') return Promise.resolve().then(() => fn((m, p, o) => app.thisComputer.call(m, p || {}, { timeout: ms(o) })));
    return oneCall(String(id || ''), (call) => fn((m, p, o) => call(m, p || {}, ms(o))));
  }

  /* ------------------------------------------------------------ bridge for welcome.js */
  const bridge = {
    machine,
    source: sourceKind,
    get canOpenFolder() { return canOpenFolder(); },
    get deviceName() { return deviceLabel(); },
    /** This device's id on the window's PC ("local", "legacy" or "d_…"; null before the first auth). */
    get deviceId() { return conn.info && typeof conn.info.deviceId === 'string' && conn.info.deviceId ? conn.info.deviceId : null; },
    /** The route this window uses: 'local' | 'tailscale' | 'relay' | 'manual' | null. */
    get routeKind() { return routeKind; },
    machineState: () => ({ ...mstate }),
    onMachineState(fn) { mstateListeners.add(fn); return () => mstateListeners.delete(fn); },
    repair: (id) => { if (welcomeApi) welcomeApi.repair(id); },
    repaired: (id) => onRepaired(id),
    relayShare,
    /** Upload/Get credentials for this computer from a saved PC (syncnet.enroll there). */
    syncEnroll,
    relaySet: (p) => localRequest('relay.set', p, 20000),
    relayMakeDefault: () => localRequest('relay.makeDefault', {}, 10000),
    forgetRemote,
    status: () => hostStatus,
    onStatus(fn) { statusListeners.add(fn); return () => statusListeners.delete(fn); },
    pairDevice,
    migrationRun: async () => { try { return await invoke('migration_run'); } finally { refreshHostStatus(); } },
    migrationDecline: async () => { try { return await invoke('migration_decline'); } finally { refreshHostStatus(); } },
    migrationRevert: async () => { try { return await invoke('migration_revert'); } finally { refreshHostStatus(); } },
    autostartGet: () => invoke('autostart_get'),
    autostartSet: (enabled) => invoke('autostart_set', { enabled: !!enabled }),
    /** "Check for updates automatically" (updater.rs; Welcome › This PC). */
    updatesAutoGet: () => invoke('update_status').then((s) => !(s && s.auto === false)),
    updatesAutoSet: (enabled) => invoke('update_auto_set', { enabled: !!enabled }),
    machinesList: () => invoke('machines_list'),
    machineSave: (m) => invoke('machine_save', { machine: m }),
    machineDelete: (id) => invoke('machine_delete', { id }),
    /** {wsUrl, routes, token, name, machineId}; `probe` leaves "recently used" alone (D20). */
    machineConnect: (id, o) => invoke('machine_connect', o && o.probe ? { id, probe: true } : { id }),
    /** Open a PC (and folder): here or in a window of its own (openPlace; hint as switchTo takes it). */
    openWindow: (id, ws, hint) => openPlace(id, typeof ws === 'string' && ws ? ws : null, hint),
    /** The open windows: [{machineId, ws, current}] ([] when the host cannot tell). */
    windows: () => openWindows(),
    openFolder,
    openLocalFolder,
    openWorkspace: (ws) => openPlace(machineId, String(ws)),
    /** This window shows a folder. */
    hasFolder: () => !!info,
    /** The place this window shows: {machineId, ws, name, path, pcName}. */
    place: () => currentPlace(),
    /** Add a PC… (Welcome › PCs). */
    addPc: () => { if (welcomeApi && welcomeApi.addPc) welcomeApi.addPc(); },
    recent: () => loadRecent(conn),
    forget: async (ws) => {
      if (await openElsewhere(machineId, ws)) throw new Error('it is open in another window. Close that window first.');
      return forgetWorkspace(conn, ws);
    },
    /** fn(call) against a PC ('local', this window's PC or another saved PC): the switcher's folder X. */
    pcCall,
    /** "Mirror folder changes from other devices" (Welcome › This PC; per device, default on). */
    mirrorFollowGet: () => mirrorOn(),
    mirrorFollowSet: (on) => {
      store.set(MIRROR_KEY, !!on);
      if (on) pullFocus(); // the folder the others work in now
    },
    pickFolder,
    clone: cloneRepo,
    newRepo,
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
        onNewRepo: () => run(newRepo()),
        onUseVscode: () => switchSource('vscode'),
      }),
    });
  wb = createWorkbench(rootEl, app, {
    source,
    defaultView: 'scm',
    onSettings: () => wb.commands.run('workbench.action.openWelcome'),
    // Side bar and panel layout per place, on this device (shell.js).
    placeKey: `${machineId}/${info ? bootWs : '-'}`,
  });
  wb.show();
  welcomeApi = installWelcome(wb, bridge);
  try { installSwitcher({ wb, app, bridge, invoke }); } catch (err) { console.warn('[termpocket] switcher', err); }
  for (const [message, opts] of early.splice(0)) wb.notify(message, opts);
  // This place opened: first in the switcher's Recent (again once the PC's name is known).
  if (!bootWs || info) {
    rememberPlace();
    if (!machine.name) conn.on('ready', () => rememberPlace());
  }

  // handoff: U1 begin
  // 2.4: Welcome opens a This Mac window for the setup (the handoff.setup flag + window_open). Without
  // a folder always a new one: a window that is open already does not read the flag.
  bridge.windowOpen = (id, ws) => {
    const folder = typeof ws === 'string' && ws ? ws : null;
    return invoke('window_open', { machineId: String(id || 'local'), ws: folder, fresh: !folder });
  };
  if (folderError && !machine.local && bootWs && sourceKind === 'workspace' && !conn.online) {
    // The PC is off (D11): "WINDOWS-PC is off, so this folder cannot open. [Open the copy on this Mac]",
    // or "… Its work was not copied to this Mac. [Set up for next time]". The folder's path on the PC
    // (for sync.handoff.map) from the cached Continue rows or the switcher's places.
    const cached = (cacheGet(machineId) || {}).recent;
    const hit = (Array.isArray(cached) ? cached : []).find((e) => e && e.ws === bootWs);
    const places = store.get(PLACES_KEY, []);
    const place = (Array.isArray(places) ? places : []).find((x) => x && x.machineId === machineId && x.ws === bootWs);
    const path = (hit && Array.isArray(hit.roots) && typeof hit.roots[0] === 'string' && hit.roots[0]) || (place && typeof place.path === 'string' && place.path) || null;
    notifyOfflineFolder({ wb, app, bridge, engineId: aoPcEngine(), ws: bootWs, path })
      .catch(() => wb.notify(`This folder could not be opened: ${folderError}`, { severity: 'error' }));
  } else if (folderError) wb.notify(`This folder could not be opened: ${folderError}`, { severity: 'error' });
  else if (info && info.missing) {
    wb.notify(`The folder ${(Array.isArray(info.roots) && info.roots[0]) || info.name || ''} no longer exists on ${app.machineName()}.`, { severity: 'warning' });
  }
  // handoff: U1 end

  // A folder window that opened without its folder because the file services were not connected
  // yet: reload once they are (the engine announces them with features.changed).
  const reloadWhenServices = () => {
    if (!missingServices || leaving || !svcReady()) return;
    leaving = true;
    // A deliberate switch whose folder could not open yet: the next page still publishes it.
    if (bootReason === 'user') {
      try { sessionStorage.setItem(SWITCHING_KEY, JSON.stringify({ label: '', reason: 'user' })); } catch { /* storage unavailable */ }
    }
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
  function focusWindow() {
    const w = currentWindow();
    if (w && typeof w.setFocus === 'function') Promise.resolve(w.setFocus()).catch(() => {});
  }

  /* ------------------------------------------------------------ places and the switch (H1) */
  /** The place this window shows: {machineId, ws, name, path, pcName}. */
  function currentPlace() {
    const path = info && Array.isArray(info.roots) && typeof info.roots[0] === 'string' ? info.roots[0] : '';
    return {
      machineId,
      ws: info ? bootWs : null,
      name: info ? String(info.name || '') || folderName(path) : '',
      path,
      pcName: machine.name || (machine.local ? app.thisComputerName() : ''),
    };
  }
  /** This place first in the per-device MRU (localStorage termpocket.places.v1, switcher.js). */
  function rememberPlace() {
    try { store.set(PLACES_KEY, addPlace(store.get(PLACES_KEY, []), currentPlace())); } catch { /* storage unavailable */ }
  }
  /** "my-repo on WINDOWS-PC" (the boot text of the page a switch loads). */
  function switchLabel(target, hint) {
    const h0 = hint && typeof hint === 'object' ? hint : {};
    const mru = store.get(PLACES_KEY, []);
    const hit = Array.isArray(mru) ? mru.find((p) => p && p.machineId === target.machineId && (p.ws || null) === target.ws) : null;
    const pc = String(h0.pcName || (hit && hit.pcName) || (target.machineId === machineId ? machine.name : '')
      || (target.machineId === 'local' ? app.thisComputerName() : '')).trim();
    const name = target.ws ? String(h0.name || (hit && hit.name) || '').trim() : '';
    if (name && pc) return `${name} on ${pc}`;
    return name || pc || 'TermPocket';
  }

  /** The open windows (window_list): [{machineId, ws, current}]; [] when the host cannot tell. */
  async function openWindows() {
    try {
      const list = await invoke('window_list');
      return (Array.isArray(list) ? list : []).filter((w) => w && typeof w.machineId === 'string');
    } catch (err) {
      console.warn('[termpocket] window_list failed', errText(err));
      return [];
    }
  }
  /** Another window shows the folder `ws` of `id`. */
  async function openElsewhere(id, ws) {
    return !!ws && (await openWindows()).some((w) => !w.current && w.machineId === id && w.ws === ws);
  }
  /**
   * Open `id` ('local' or a saved PC) and `ws` (null: that PC's Welcome): in this window while it has
   * no folder, else in a window of its own (the one that shows it already comes to the front). The copy
   * of an offline PC's folder (hint.copyOf) takes this window's place. Resolves false when it failed.
   */
  async function openPlace(id, ws, hint) {
    const target = { machineId: String(id || ''), ws: typeof ws === 'string' && WS_RE.test(ws) ? ws : null };
    if (!target.machineId) return false;
    if (!info || (hint && hint.copyOf)) return switchTo(target.machineId, target.ws, hint);
    if (target.machineId === machine.id && target.ws === bootWs) { focusWindow(); return true; }
    try {
      await invoke('window_open', target);
      return true;
    } catch (err) {
      report(err);
      return false;
    }
  }

  let switching = false;
  let queuedSwitch = null;
  let queueTimer = 0;
  /**
   * Switch this window in place to `id` ('local' or a saved PC) and `ws` (null: that PC's Welcome).
   * Unsaved editors are backed up on the PC first, else Save All / Don't Save / Cancel. Resolves false
   * when cancelled (or it failed), or when another window shows that folder already (it comes to the
   * front, unless hint.follow or hint.moved: nobody asked for it then); otherwise the page reloads. hint {name, pcName}: the boot text.
   * A switch is deliberate (the page it loads publishes its folder as the PC's focus) unless
   * hint.follow: it follows another device (hint.by) and never asks or takes the focus: unsaved
   * editors that cannot be backed up leave the window as it is and offer [Follow] [Stay]
   * (hint.confirmed: the user chose Follow there, so Save All / Don't Save / Cancel may ask).
   * Always-on: hint.moved — the unsaved editors were already put into the copy this switch opens (the
   * PC is offline), so nothing is backed up or asked; hint.copyOf {id, name, engineId, ws, note?} — the
   * target is the copy of that PC folder (the next page watches that PC and shows the note).
   */
  async function switchTo(id, ws, hint) {
    const h0 = hint && typeof hint === 'object' ? hint : {};
    const follow = h0.follow === true;
    const moved = h0.moved === true;
    const target = { machineId: String(id || ''), ws: typeof ws === 'string' && WS_RE.test(ws) ? ws : null };
    if (!target.machineId) return false;
    if (target.machineId === machine.id && target.ws === (info ? bootWs : null)) { if (!follow) focusWindow(); return true; }
    if (switching || leaving) return false;
    switching = true;
    try {
      if (wb) {
        const quiet = follow && !h0.confirmed;
        const ready = moved || (quiet ? !dirtyCount() || await backupAll(3000) : await readyToClose(3000));
        if (!ready) {
          if (quiet) offerFollow(target, h0);
          return false;
        }
        await flushState(1500);
      }
      rememberPlace();
      try {
        sessionStorage.removeItem(SOURCE_KEY); // a new place starts on the workspace source
        sessionStorage.setItem(SWITCHING_KEY, JSON.stringify({ label: switchLabel(target, hint), reason: follow ? 'follow' : 'user' }));
        if (h0.copyOf && typeof h0.copyOf === 'object' && target.ws) sessionStorage.setItem(COPY_KEY, JSON.stringify({ ...h0.copyOf, localWs: target.ws }));
        else sessionStorage.removeItem(COPY_KEY);
      } catch { /* storage unavailable */ }
      if (await invoke('window_switch', { machineId: target.machineId, ws: target.ws }) === false) {
        // A folder is never in two windows.
        try { sessionStorage.removeItem(SWITCHING_KEY); sessionStorage.removeItem(COPY_KEY); } catch { /* storage unavailable */ }
        if (!follow && !moved) await invoke('window_open', target);
        return false;
      }
      leaving = true;
      location.reload(); // terminals only detach: they keep running on their PCs
      return true;
    } catch (err) {
      try { sessionStorage.removeItem(SWITCHING_KEY); sessionStorage.removeItem(COPY_KEY); } catch { /* storage unavailable */ }
      report(err);
      return false;
    } finally {
      switching = false;
      if (!leaving) drainSwitch();
    }
  }
  /** tp-switch from the host: queued while a switch or a dialog is open (the newest wins). */
  function requestSwitch(p) {
    if (!p || typeof p !== 'object' || typeof p.machineId !== 'string' || !p.machineId) return;
    queuedSwitch = { machineId: p.machineId, ws: typeof p.ws === 'string' ? p.ws : null };
    drainSwitch();
  }
  function drainSwitch() {
    if (!queuedSwitch || switching || leaving) return;
    if (document.querySelector('.wb-dialog')) {
      if (!queueTimer) queueTimer = setTimeout(() => { queueTimer = 0; drainSwitch(); }, 500);
      return;
    }
    const p = queuedSwitch;
    queuedSwitch = null;
    switchTo(p.machineId, p.ws);
  }
  onSwitchRequest = requestSwitch;

  /* ------------------------------------------------------------ mirror: one folder focus per PC */
  // workspace.focus (PROTOCOL §10.7, feature wsFocus): the folder everyone works in on the PC this
  // window shows. A deliberate switch publishes the folder it opens (below, once workspace.info
  // worked); another device's focus is followed here: debounced, only while this device is idle and
  // nothing modal is open, never asking (unsaved editors are backed up first) and never taking the
  // window's focus. A follow never publishes. Events come over this window's own socket, so they
  // only ever move it to a folder of the PC it shows. A PC without wsFocus: nothing changes. While
  // several windows show the PC, each keeps its folder: a follow would move all of them to one.
  function mirrorOn() { return store.get(MIRROR_KEY, true) !== false; }
  const canMirror = () => conn.has('wsFocus');
  /** The newest focus rev this window applied, published or let pass (kept across reloads). */
  let mirrorRev = 0;
  try {
    const j = JSON.parse(sessionStorage.getItem(MIRROR_REV_KEY) || 'null');
    if (j && j.machineId === machineId && Number.isFinite(Number(j.rev))) mirrorRev = Number(j.rev);
  } catch { /* storage unavailable */ }
  function noteRev(rev) {
    const n = Number(rev);
    if (!Number.isFinite(n) || n <= mirrorRev) return;
    mirrorRev = n;
    try { sessionStorage.setItem(MIRROR_REV_KEY, JSON.stringify({ machineId, rev: n })); } catch { /* storage unavailable */ }
  }
  let pendingFollow = null; // {ws, rev, by}: the newest focus to follow
  let followTimer = 0;
  let followNotice = null;  // the [Follow] [Stay] notification of a follow that could not back up
  const deviceOf = (by) => (by && typeof by.device === 'string' && by.device.trim() ? by.device.trim().slice(0, 64) : 'Another device');
  /** This device is being used: input in the last 3 s, or a dialog, quick pick, menu or pairing open. */
  const usedNow = () => Date.now() - lastInputAt < FOLLOW_IDLE_MS || nativeDialogs > 0 || !!document.querySelector(FOLLOW_BUSY_SELECTOR);

  /** A Focus {ws, rev, at, by} (event or workspace.focused): follow it when it is another device's and new. */
  function takeFocus(f) {
    if (!f || typeof f !== 'object') return;
    const rev = Number(f.rev);
    if (!Number.isFinite(rev) || rev <= mirrorRev || (pendingFollow && rev <= pendingFollow.rev)) return;
    const ws = f.ws === null ? null : (typeof f.ws === 'string' && WS_RE.test(f.ws) ? f.ws : undefined);
    if (ws === undefined) return;
    const by = f.by && typeof f.by === 'object' ? f.by : {};
    // Our own (this WebView published it, maybe from the page before a reload).
    if (typeof by.origin === 'string' && by.origin && by.origin === originId()) { noteRev(rev); return; }
    // Turned off, or a VS Code window shown: let it pass for now (turning it on asks again).
    if (!mirrorOn() || sourceKind !== 'workspace') return;
    const shown = info ? bootWs : null;
    if (ws === shown || (ws === null && !shown)) { noteRev(rev); return; }
    pendingFollow = { ws, rev, by };
    if (followNotice) { followNotice.close(); followNotice = null; }
    clearTimeout(followTimer);
    followTimer = setTimeout(tryFollow, FOLLOW_DEBOUNCE_MS);
  }

  async function tryFollow() {
    followTimer = 0;
    const f = pendingFollow;
    if (!f) return;
    const drop = () => { if (pendingFollow === f) pendingFollow = null; };
    // Superseded: this window published (or let pass) a newer focus meanwhile.
    if (leaving || f.rev <= mirrorRev || !mirrorOn() || sourceKind !== 'workspace') { drop(); return; }
    // Offline: the next 'ready' asks workspace.focused again.
    if (!conn.online || !canMirror()) { drop(); return; }
    const later = () => { if (pendingFollow === f && !followTimer) followTimer = setTimeout(tryFollow, FOLLOW_RETRY_MS); };
    if (switching || usedNow()) { later(); return; }
    if (f.ws !== null) {
      const windows = await openWindows();
      if (pendingFollow !== f) return;
      if (windows.some((w) => !w.current && w.machineId === machineId)) { noteRev(f.rev); drop(); return; }
    }
    let name = '';
    try {
      const list = await loadRecent(conn, 50);
      if (pendingFollow !== f) return; // a newer focus came meanwhile (it has its own timer)
      if (f.ws === null) {
        // The focus was cleared: a folder was removed (switcher X). Leave only when it is this one.
        if (!info || list.some((e) => e.ws === bootWs)) { noteRev(f.rev); drop(); return; }
        name = currentPlace().name;
      } else {
        const e = list.find((x) => x.ws === f.ws);
        if (!e || e.missing) { noteRev(f.rev); drop(); return; } // unknown here, or its folder is gone
        name = String(e.name || '') || folderName(Array.isArray(e.roots) && typeof e.roots[0] === 'string' ? e.roots[0] : '');
      }
    } catch (err) {
      console.warn('[termpocket] mirror: workspace.recent failed:', errText(err));
      drop();
      return;
    }
    if (leaving || f.rev <= mirrorRev) { drop(); return; }
    if (switching || usedNow()) { later(); return; }
    drop();
    noteRev(f.rev);
    await switchTo(machineId, f.ws, { name, follow: true, by: f.by });
  }

  /** A follow that could not back up the unsaved editors: [Follow] (asks Save All…) or [Stay]. */
  function offerFollow(target, h0) {
    if (followNotice) followNotice.close();
    const who = deviceOf(h0.by);
    const text = target.ws ? `${who} opened ${h0.name || 'another folder'}.` : `${who} removed ${h0.name || 'this folder'}.`;
    const notice = wb.notify(`${text} Your unsaved changes here could not be backed up on the PC, so this window stays for now.`, {
      severity: 'info', timeout: 120000,
      actions: [
        { label: 'Follow', run: () => { if (followNotice === notice) followNotice = null; switchTo(target.machineId, target.ws, { ...h0, confirmed: true }); } },
        { label: 'Stay', run: () => { if (followNotice === notice) followNotice = null; } },
      ],
    });
    followNotice = notice;
  }

  /** After a deliberate switch, the first workspace.focused only counts as seen (the user's choice wins). */
  let seenOnlyPull = bootReason === 'user';
  /** workspace.focused: what this window may have missed (a reload, offline, asleep). */
  function pullFocus() {
    if (!conn.online || !canMirror()) return Promise.resolve();
    return conn.request('workspace.focused', {}, { timeout: 10000 }).then((f) => {
      const seenOnly = seenOnlyPull;
      seenOnlyPull = false;
      if (!f || typeof f !== 'object') return;
      if (seenOnly) noteRev(f.rev);
      else takeFocus(f);
    }, (err) => console.warn('[termpocket] mirror: workspace.focused failed:', errText(err)));
  }
  // A deliberate switch opened this folder: it becomes the PC's focus, so the other devices follow
  // (sent again after a lost connection). Cold launches, plain reloads, source switches and follows
  // never publish.
  let publishWs = bootReason === 'user' && info && sourceKind === 'workspace' ? bootWs : null;
  function publishFocus() {
    if (!publishWs || !conn.online || !canMirror()) return Promise.resolve();
    return conn.request('workspace.focus', { ws: publishWs, origin: originId() }, { timeout: 10000 }).then((f) => {
      publishWs = null;
      if (f && typeof f === 'object') noteRev(f.rev);
    }, (err) => {
      if (!(err && err.name === 'ConnError')) publishWs = null; // refused (not the connection): not again
      console.warn('[termpocket] mirror: workspace.focus failed:', errText(err));
    });
  }
  /** Publish (once), then ask what this window missed. */
  const syncFocus = () => publishFocus().then(() => pullFocus());
  conn.on('workspace.focus', (f) => takeFocus(f));
  // wsFocus comes with the file services (PROTOCOL §10.6): a reconnect (the engine restarted) may
  // carry it only with a later features.changed, so each auth result resets what was seen.
  let hadFocusFeature = canMirror();
  conn.on('ready', () => { hadFocusFeature = canMirror(); syncFocus(); });
  conn.on('features.changed', () => {
    const has = canMirror();
    if (has && !hadFocusFeature) syncFocus();
    hadFocusFeature = has;
  });
  syncFocus();

  /* ------------------------------------------------------------ always-on: work continues when the PC is off */
  // A window on a folder of another PC: once that PC has been offline for 30 s (machine state
  // 'offline', never a short drop: alwayson.js offlineMoveIn) and "Move to this computer when <PC> goes
  // offline" is on (Welcome › PCs, per PC, default on), it looks for the copy of the folder here (this
  // computer's sync.links: peer = that PC and that folder). Found: every unsaved editor is put into the
  // copy as a buffer (buffer.put on this computer, the path mapped from the PC's top folder of its
  // repository to the copy's, this WebView's origin, so the copy restores it without asking), then the
  // window switches without a prompt and says "<PC> is offline. You are on the copy on this Mac
  // (updated 5 min ago)." An unsaved file that has no place in a copy (or could not be put) stops the
  // move: the window stays and offers "Open the copy on This Mac" (which asks Save All… as usual).
  // In a copy here linked to a saved PC: the PC is checked (its relay's /healthz, else a probe socket;
  // every 30 s while it is offline, every 60 s while online, only while this window is shown), and
  // "<PC> is back." [Open on <PC>] once it answers again. app.alwaysOn tells the TERMINAL panel
  // (wbterminal.js) which PC is offline, for its shelf terminals. Nothing here opens a dialog.
  // handoff: U2 begin
  function aoOfflinePc() {
    if (!machine.local) {
      const engineId = aoPcEngine();
      if (mstate.state !== 'offline' || !bootWs || !engineId) return null;
      return { engineId, name: machine.name || 'The PC', ws: bootWs };
    }
    return copyPc && copyPc.offline ? { engineId: copyPc.engineId, name: copyPc.name, ws: copyPc.ws } : null;
  }
  function aoPcOfFolder() {
    if (!machine.local) {
      const engineId = aoPcEngine();
      if (!bootWs || !engineId) return null;
      return { engineId, name: machine.name || 'The PC', ws: bootWs, online: mstate.state !== 'offline', remote: true };
    }
    return copyPc ? { engineId: copyPc.engineId, name: copyPc.name, ws: copyPc.ws, online: !copyPc.offline, remote: false } : null;
  }
  /** The terminals this window continued that still run here (sessionStorage CONTINUED_KEY, pty.list {ws}). */
  async function aoContinuedLive() {
    let list = [];
    try { list = readContinued(sessionStorage.getItem(CONTINUED_KEY)); } catch { list = []; }
    if (!list.length || !bootWs) return 0;
    try {
      const sessions = await conn.request('pty.list', { ws: bootWs }, { timeout: 10000 });
      return continuedLive(list, sessions);
    } catch { return 0; }
  }
  /**
   * The move's map (2.4, aoPcLinks empty: a reload with the PC off): this computer's sync.handoff.map of
   * each root → {root: answer}; null without the feature `handoff` or when nothing maps.
   */
  async function aoMapRoots(engineId, roots) {
    let feats = [];
    try { feats = await app.thisComputer.features(); } catch { feats = []; }
    if (!hasHandoff(feats)) return null;
    const maps = {};
    for (const root of roots.filter((r) => typeof r === 'string' && r).slice(0, 16)) {
      try {
        const ans = await app.thisComputer.call('sync.handoff.map', { machineId: engineId, path: root }, { timeout: 15000 });
        if (mapOk(ans)) maps[root] = ans;
      } catch (err) { console.warn('[termpocket] always-on: sync.handoff.map', errText(err)); }
    }
    return Object.keys(maps).length ? maps : null;
  }
  /**
   * The copy is still catching up from the server (sync.handoff.map caughtUp false): wait ≤ 60 s, asking
   * again every 3 s, with "Catching up from your server (2 of 5 projects)…" (sync.handoff.get catchUp).
   * → the newest answers; the move goes on after the wait either way.
   */
  async function aoWaitCaughtUp(engineId, maps, { now = false } = {}) {
    const end = Date.now() + CATCHUP_WAIT_MS;
    let toast = null;
    let shown = '';
    const behind = () => Object.values(maps).some((a) => a && a.caughtUp === false);
    try {
      while (behind() && Date.now() < end && !leaving && mstate.state === 'offline') {
        let cu = null;
        try {
          const g = await app.thisComputer.call('sync.handoff.get', {}, { timeout: 10000 });
          cu = g && g.catchUp && typeof g.catchUp === 'object' ? g.catchUp : null;
        } catch { cu = null; }
        const text = continueText('catchup', cu || {});
        if (text !== shown) {
          if (toast) { try { toast.close(); } catch { /* ignore */ } }
          toast = wb.notify(text, { severity: 'info', timeout: CATCHUP_WAIT_MS + 5000 });
          shown = text;
        }
        await new Promise((resolve) => { setTimeout(resolve, 3000); });
        for (const root of Object.keys(maps)) {
          if (maps[root].caughtUp !== false) continue;
          try {
            const ans = await app.thisComputer.call('sync.handoff.map', { machineId: engineId, path: root }, { timeout: 15000 });
            if (mapOk(ans) && ans.ws === maps[root].ws) maps[root] = ans;
          } catch { /* asked again */ }
        }
      }
    } finally {
      if (toast) { try { toast.close(); } catch { /* ignore */ } }
    }
    if (behind() && now) wb.notify(continueText('stale'), { severity: 'info', timeout: 15000 });
    return maps;
  }
  // handoff: U2 end
  function aoChanged() {
    for (const fn of [...aoListeners]) {
      try { fn(); } catch (err) { console.warn('[termpocket] always-on listener failed', err); }
    }
  }

  if (!machine.local) {
    invoke('machines_list').then((list) => {
      const m = (Array.isArray(list) ? list : []).find((x) => x && x.id === machineId);
      aoSavedEngine = validMachineId(m && m.machineId);
      if (!aoWasOffline && aoOfflinePc()) { aoWasOffline = true; aoChanged(); }
    }, () => {});
    mstateListeners.add((st) => aoOnState(st));
    // The PC's top folder of each repository of this folder (the unsaved files' paths are mapped from it).
    if (bootWs && info) {
      const readPcLinks = () => {
        if (!conn.online || !conn.has('syncAuto')) return;
        conn.request('sync.links', { ws: bootWs }, { timeout: 15000 })
          .then((r) => { aoPcLinks = r && Array.isArray(r.links) ? r.links : []; }, () => {});
      };
      conn.on('ready', readPcLinks);
      conn.on('sync.mirror.changed', readPcLinks);
      conn.on('sync.changed', readPcLinks);
      readPcLinks();
    }
    aoOnState(mstate);
  }

  /**
   * The machine state as the 30 s rule reads it: a last-seen time from before this page loaded only
   * says when this computer last looked (app start, a switch), not that the PC has been gone since —
   * a first route race that fails while the network comes up must not move the window at once — so
   * the wait then counts from when this page saw the PC offline.
   */
  function aoMoveState(st) {
    return Number(st && st.since) >= aoBootAt ? st : { ...st, since: null };
  }

  /** The machine state changed: tell the TERMINAL panel, and plan the move (30 s rule). */
  function aoOnState(st) {
    if (st.state === 'offline') { if (!aoOfflineAt) aoOfflineAt = Date.now(); }
    else if (st.state === 'online') { aoOfflineAt = 0; aoMoveDone = false; }
    const off = !!aoOfflinePc();
    if (off !== aoWasOffline) { aoWasOffline = off; aoChanged(); }
    clearTimeout(aoMoveTimer);
    aoMoveTimer = 0;
    if (st.state !== 'offline' || !bootWs || aoMoveDone || leaving || sourceKind !== 'workspace') return;
    const due = offlineMoveIn(aoMoveState(st), { offlineAt: aoOfflineAt });
    if (due === null) return;
    aoMoveTimer = setTimeout(() => { aoMoveTimer = 0; aoTryMove(); }, due + 50);
  }

  /** The PC has been offline for 30 s: move to the copy here (see above). now: the user asked (switcher). */
  async function aoTryMove({ now = false } = {}) {
    if (aoMoving || (aoMoveDone && !now) || leaving || switching || mstate.state !== 'offline' || !bootWs || sourceKind !== 'workspace') return;
    if (!now && offlineMoveIn(aoMoveState(mstate), { offlineAt: aoOfflineAt }) !== 0) { aoOnState(mstate); return; }
    const engineId = aoPcEngine();
    if ((!now && store.get(moveKey(machineId), true) === false) || !engineId) return; // turned off (or not known): stay
    aoMoving = true;
    const retry = () => { if (!aoMoveTimer && !aoMoveDone) aoMoveTimer = setTimeout(() => { aoMoveTimer = 0; aoTryMove(); }, COPY_POLL_ONLINE_MS); };
    const pcName = machine.name || 'The PC';
    const here = app.thisComputerLabel();
    try {
      // handoff: U2 begin
      let links;
      try {
        const r = await app.thisComputer.call('sync.links', {}, { timeout: 15000 });
        links = r && Array.isArray(r.links) ? r.links : [];
      } catch (err) {
        console.warn('[termpocket] always-on: the links of this computer:', errText(err));
        if (now) wb.notify(`The copies on ${inSentence(here)} could not be read: ${errText(err)}`, { severity: 'error' });
        else retry();
        return;
      }
      if (mstate.state !== 'offline' || leaving) return;
      const roots = info && Array.isArray(info.roots) ? info.roots : [];
      // 2.4: the PC's links are not known (a reload with the PC off): this computer maps the roots
      // (sync.handoff.map, also a worktree or another clone of the repository), and the move waits ≤ 60 s
      // while that copy is still catching up from the server.
      let maps = null;
      if (!Array.isArray(aoPcLinks) || !aoPcLinks.length) {
        maps = await aoMapRoots(engineId, roots);
        if (maps) maps = await aoWaitCaughtUp(engineId, maps, { now });
        if (mstate.state !== 'offline' || leaving) return;
      }
      // The unsaved editors (an editor without dirtyPaths: unsaved, but not known where — never moved silently),
      // read after the wait.
      const eds = wb && wb.editors;
      let paths = [];
      let unknown = false;
      try {
        if (eds && typeof eds.dirtyPaths === 'function') paths = eds.dirtyPaths().filter((x) => typeof x === 'string' && x);
        else unknown = dirtyCount() > 0;
      } catch { unknown = dirtyCount() > 0; }
      const plan = planMove({ paths, pcLinks: aoPcLinks, localLinks: links, pcEngineId: engineId, thisEngineId: app.thisEngineId(), pcWs: bootWs, roots, maps });
      if (!plan.target) { // no copy of this folder here (yet): look again in a minute
        if (now) wb.notify(`There is no copy of this folder on ${inSentence(here)} yet.`, { severity: 'info' });
        else retry();
        return;
      }
      // handoff: U2 end
      // Another window shows the copy: it keeps its own unsaved editors, so nothing is put over them, and
      // this window stays with its own.
      let shownWs = null;
      for (const ws of new Set([plan.target.ws, ...plan.puts.map((put) => put.ws)])) {
        if (await openElsewhere('local', ws)) { shownWs = ws; break; }
      }
      if (mstate.state !== 'offline' || leaving) return;
      if (shownWs) {
        aoMoveDone = true;
        const show = () => { invoke('window_open', { machineId: 'local', ws: shownWs }).catch(report); };
        wb.notify(`${pcName} is offline. The copy on ${inSentence(here)} is open in another window.${unknown || paths.length ? ' Your unsaved changes stay in this window.' : ''}`, {
          severity: 'info', timeout: 120000, actions: [{ label: 'Show That Window', run: show }],
        });
        if (now) show();
        return;
      }
      const failed = unknown ? [...plan.left, ''] : [...plan.left];
      const sent = new Map(); // path → the text put into the copy
      const putOne = async (put) => {
        const content = aoDirtyText(put.path);
        if (!(await aoPutBuffer(put, content))) return false;
        sent.set(put.path, content);
        return true;
      };
      for (const put of plan.puts) {
        if (!(await putOne(put))) failed.push(put.path);
        if (mstate.state !== 'offline' || leaving) return; // back meanwhile: stay (the copy keeps what was put)
      }
      // Typed while the copies were written: put again (no keystroke is left behind by the switch); a
      // file that became unsaved meanwhile has no place yet, so the window stays.
      if (!failed.length) {
        for (const put of plan.puts) {
          const text = aoDirtyText(put.path);
          if (typeof text === 'string' && text !== sent.get(put.path) && !(await putOne(put))) failed.push(put.path);
        }
        try {
          if (eds && typeof eds.dirtyPaths === 'function') for (const p of eds.dirtyPaths()) if (typeof p === 'string' && p && !sent.has(p)) failed.push(p);
        } catch { /* as listed before */ }
        if (mstate.state !== 'offline' || leaving) return;
      }
      const target = plan.target;
      const copyOf = { id: machineId, name: pcName, engineId, ws: bootWs };
      const name = folderName(target.root) || currentPlace().name;
      const hint = { name, pcName: app.thisComputerName(), copyOf };
      aoMoveDone = true;
      if (failed.length) {
        const n = failed.length;
        wb.notify(`${pcName} is offline. ${n === 1 ? 'An unsaved file' : `${n} unsaved files`} could not be copied to the copy on ${inSentence(here)}, so this window stays on ${pcName}.`, {
          severity: 'warning', timeout: 120000,
          actions: [{ label: openCopyText(here), run: () => switchTo('local', target.ws, hint) }],
        });
        return;
      }
      const ago = agoText(updatedAt(target));
      await switchTo('local', target.ws, { ...hint, moved: true, copyOf: { ...copyOf, note: movedText(pcName, here, ago) } });
    } finally {
      aoMoving = false;
    }
  }

  /** The unsaved text of `path` in this window (its Monaco model), or null. */
  function aoDirtyText(path) {
    const m = window.monaco;
    if (!m || !m.editor || !m.Uri || typeof path !== 'string' || !path) return null;
    const uriPath = `/${path.replace(/\\/g, '/').replace(/^\/+/, '')}`;
    const authority = modelAuthority(wb.windowKey || 'none');
    try {
      const model = m.editor.getModel(m.Uri.from({ scheme: 'termpocket', authority, path: uriPath }));
      if (model && !model.isDisposed()) return model.getValue();
    } catch { /* look through the models */ }
    const win = /^[A-Za-z]:/.test(path);
    const same = (a) => (win ? String(a).toLowerCase() === uriPath.toLowerCase() : String(a) === uriPath);
    for (const model of m.editor.getModels()) {
      const u = model && model.uri;
      if (u && u.scheme === 'termpocket' && u.authority === authority && same(u.path) && !model.isDisposed()) return model.getValue();
    }
    return null;
  }

  /** One unsaved file (`content`) into the copy here: buffer.put on this computer, based on the copy's file. */
  async function aoPutBuffer(put, content) {
    if (typeof content !== 'string' || content.length > BUFFER_MAX_BYTES) return false;
    let baseHash = null; // a file the copy does not have yet: created when saved
    try {
      const r = await app.thisComputer.call('fs.read', { ws: put.ws, path: put.to }, { timeout: 15000 });
      if (r && typeof r.hash === 'string') baseHash = r.hash;
    } catch { /* not there (or not readable): no base */ }
    try {
      await app.thisComputer.call('buffer.put', { ws: put.ws, path: put.to, baseHash, content, origin: originId() }, { timeout: 15000 });
      return true;
    } catch (err) {
      console.warn('[termpocket] always-on: buffer.put failed', put.to, errText(err));
      return false;
    }
  }

  // A copy on this computer: whose copy (the switch that opened it, else this computer's link of this
  // folder), then watch that PC.
  if (machine.local && info && bootWs && sourceKind === 'workspace') aoWatchCopy().catch((err) => console.warn('[termpocket] always-on: copy', errText(err)));

  async function aoWatchCopy() {
    let opened = null;
    try {
      opened = JSON.parse(sessionStorage.getItem(COPY_KEY) || 'null');
      sessionStorage.removeItem(COPY_KEY);
    } catch { opened = null; }
    if (!opened || typeof opened !== 'object' || opened.localWs !== bootWs) opened = null;
    if (opened && typeof opened.note === 'string' && opened.note) wb.notify(opened.note.slice(0, 300), { severity: 'info', timeout: 15000 });
    let link = null;
    if (conn.has('syncAuto')) {
      try {
        const r = await conn.request('sync.links', { ws: bootWs }, { timeout: 15000 });
        const links = (r && Array.isArray(r.links) ? r.links : []).filter((l) => l && l.peer && validMachineId(l.peer.machineId) && typeof l.peer.ws === 'string' && l.peer.ws);
        link = (opened && links.find((l) => l.peer.machineId === opened.engineId)) || links[0] || null;
      } catch { link = null; }
    }
    const engineId = link ? link.peer.machineId : validMachineId(opened && opened.engineId);
    const pcWs = link ? link.peer.ws : (opened && typeof opened.ws === 'string' ? opened.ws : null);
    if (!engineId || !pcWs || leaving) return;
    // Only a copy of another PC (the copy's own computer does not count), and without the always-on
    // features only when the user came here because that PC was offline.
    if (!opened && !conn.has('syncMirror') && !conn.has('syncShelf')) return;
    const saved = await app.savedPcFor(engineId).catch(() => null);
    if (!saved || saved.id === 'local' || leaving) return;
    const name = saved.name || (link && link.peer && link.peer.name) || (opened && opened.name) || 'The PC';
    copyPc = { savedId: saved.id, engineId, name, ws: pcWs, offline: !!opened, seenOffline: !!opened };
    if (copyPc.offline) aoChanged();
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'visible' && copyPc && !aoPollTimer && !aoPolling) aoPoll();
    });
    aoPoll();
  }

  /** Is the copy's PC online? Then (after it was seen offline) "<PC> is back." [Open on <PC>]. */
  async function aoPoll() {
    clearTimeout(aoPollTimer);
    aoPollTimer = 0;
    if (!copyPc || leaving || aoPolling || document.visibilityState === 'hidden') return; // shown again: visibilitychange
    aoPolling = true;
    let online = null;
    try { online = await aoPcOnline(copyPc); } finally { aoPolling = false; }
    if (!copyPc || leaving) return;
    if (online === false && !copyPc.offline) {
      copyPc.offline = true;
      copyPc.seenOffline = true;
      aoChanged();
    } else if (online === true && copyPc.offline) {
      // handoff: U2 begin
      copyPc.offline = false;
      aoChanged();
      if (copyPc.seenOffline) {
        const pc = copyPc;
        // 2.4: terminals continued here (sync.handoff.continue) keep running on this computer: the offer
        // never switches this window by itself, and says so ([Stay here] [Open WINDOWS-PC in a new window]).
        let n = 0;
        aoPolling = true; // no second poll while pty.list is asked
        try { n = await aoContinuedLive(); } finally { aoPolling = false; }
        if (n > 0) {
          wb.notify(backOfferText(pc.name, n, app.thisComputerLabel()), {
            severity: 'info', timeout: 120000,
            actions: [
              { label: STAY_HERE_TEXT, run: () => {} },
              { label: openInNewWindowText(pc.name), run: () => { invoke('window_open', { machineId: pc.savedId, ws: pc.ws }).catch(report); } },
            ],
          });
        } else {
          wb.notify(backText(pc.name), {
            severity: 'info', timeout: 120000,
            actions: [{ label: `Open on ${pc.name}`, run: () => switchTo(pc.savedId, pc.ws, { pcName: pc.name, name: currentPlace().name }) }],
          });
        }
      }
      // handoff: U2 end
    }
    aoPollTimer = setTimeout(aoPoll, copyPc.offline ? COPY_POLL_OFFLINE_MS : COPY_POLL_ONLINE_MS);
  }

  /** true / false: the saved PC answers (its relay's /healthz, else a probe socket); null: cannot tell. */
  async function aoPcOnline(pc) {
    let m = null;
    try {
      const list = await invoke('machines_list');
      m = (Array.isArray(list) ? list : []).find((x) => x && x.id === pc.savedId) || null;
    } catch { return null; }
    if (!m) return null;
    const relay = m.routes && typeof m.routes === 'object' && typeof m.routes.relay === 'string' ? m.routes.relay : '';
    if (relay) {
      const health = await relayHealth(httpOrigin(relay), validMachineId(m.machineId) || pc.engineId);
      if (health) return health.online === true;
    }
    try {
      await shortCall(pc.savedId, () => true);
      return true;
    } catch { return false; }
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
  reg('workbench.action.newWindow', 'New Window', () => run(invoke('window_open', { machineId: 'local', ws: null, fresh: true })), { category: 'File', keybinding: 'ctrl+shift+n', terminal: true });
  reg('workbench.action.files.openFolder', 'Open Folder...', () => run(openFolder()), { category: 'File' });
  installOpenFolderChord();
  reg('termpocket.cloneRepository', 'Clone Repository...', () => run(cloneRepo()), { category: 'Git' });
  reg('termpocket.newRepository', 'New Repository...', () => run(newRepo()), { category: 'Git' });
  if (info && sourceKind === 'workspace') {
    // Source Control's own command knows the active repository; without it, the folder's.
    reg('termpocket.publishToGitHub', 'Publish to GitHub...', () => run(wb.commands.get('termpocket.scm.publish')
      ? wb.commands.run('termpocket.scm.publish')
      : publishRepo({ ws: bootWs })), { category: 'Git' });
  }
  reg('termpocket.github.addToken', 'Add GitHub Token...', () => run(canGit() ? addGitHubToken({ conn, ui: desktopRepoUi(wb) }) : noGit()), { category: 'Git' });
  reg('termpocket.github.removeToken', 'Remove GitHub Token', () => run(canGit() ? removeGitHubToken({ conn, ui: desktopRepoUi(wb) }) : noGit()), { category: 'Git' });
  if (sourceKind === 'workspace') reg('termpocket.openThroughVscode', 'Open through a VS Code Window...', () => switchSource('vscode'), { category: 'File' });
  else reg('termpocket.useWorkspaceSource', 'Back to This PC (Folders and Terminals)', () => switchSource('workspace'), { category: 'File' });
  if (info) {
    // This PC's Welcome in this window (switchTo backs up unsaved editors first).
    reg('workbench.action.closeFolder', 'Close Folder', () => switchTo(machine.id, null), { category: 'File' });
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
  // In-app updates (updates.js): status bar item, notice, Check for Updates... / Update TermPocket....
  // "Update by itself" asks first: it installs only when no unsaved editor would be lost.
  const backupForUpdate = async () => !dirtyCount() || backupAll(3000);
  try { installUpdates({ wb, invoke, listen, backup: backupForUpdate }); } catch (err) { console.warn('[termpocket] updates', err); }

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
  // handoff: U1 begin
  function updateTitle() {
    if (!wb) return;
    const ws = wb.workspace;
    // "<folder> — <PC> · relay — TermPocket" (· Tailscale; nothing for This PC or a typed address)
    const via = machine.local ? '' : routeLabel(routeKind);
    const name = `${machine.name || 'TermPocket'}${via ? ` · ${via}` : ''}`;
    const t = ws && ws.name ? `${ws.name} — ${name} — TermPocket` : `${name} — TermPocket`;
    if (document.title === t) return;
    document.title = t;
    const w = currentWindow();
    if (w && typeof w.setTitle === 'function') w.setTitle(t).catch(() => {});
  }
  // handoff: U1 end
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
 * ⌘ counts as Ctrl here (macOS); Ctrl+R / ⌘R never reloads (it is Open Recent, switcher.js).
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
  // The browser's own context menu (Reload, Print, …) only where text can be edited or is selected, and
  // in a terminal for the right-clicks it leaves (Shift held: termkeys.js installRightClick).
  window.addEventListener('contextmenu', (e) => {
    if (e.defaultPrevented) return;
    const t = e.target instanceof Element ? e.target : null;
    const editable = t && ((t.closest('input, textarea, [contenteditable="true"]') || (t.closest('.xterm') && !t.closest('.term-readonly'))));
    const sel = window.getSelection && String(window.getSelection() || '');
    if (!editable && !sel) e.preventDefault();
  });
}
