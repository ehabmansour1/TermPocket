// TermPocket PWA — entry point.
// Boots the shell (status pill, tab bar, menu), the connection, the four tabs,
// pairing flow, service worker and viewport handling.
// app.machines (js/machines.js): the computers this browser is paired with, their health and the
// switch to another one (Menu › Computers, the offline bar's "Use <Mac>"). The Code tab may set
// app.codeFolder = (machineId, targetId?) => path|null: the folder "Use <Mac>" carries along (that
// computer's own path; the computer switched to finds its copy), and app.beforeSwitch() (back up
// its editors). Every switch goes through switchComputer (also app.switchComputer for the Code tab):
// unsaved edits that are not backed up ask first.
// The server copy (always-on step 3): app.srvCopy() loads the browser's key, credential and copy
// (js/wb/vault*.js, syncfmt-web.js, srvcopy.js) on first use, and only once this browser is set up
// (localStorage termpocket.vault = "1"); app.srvKeys() is for the Server copy panel (vaultkey-ui.js,
// Menu › Computers). app.srvMode: the Code tab is on the server copy (the offline bar says so).

import { Conn, STATUS } from './js/conn.js';
import { deviceName } from './js/device.js';
import {
  captureFromHash, getToken, forgetToken, forgetDevice, currentMachine, phoneSocketUrl, maybeRememberMachine,
  fallbackWithoutMachine, usingFallback, endFallback, deviceKind, showPairScreen, isPairScreenOpen,
} from './js/pair.js';
import { createMachines, httpHealth, offlineBarText, machineStatusText } from './js/machines.js';
import { createVsState } from './js/vsstate.js';
import { createTerminalsTab } from './js/terminals.js';
import { createCodeTab } from './js/code.js';
import { anyEditorDirty } from './js/editor.js';
import { createScreenTab } from './js/screen.js';
import { createSystemTab } from './js/system.js';
import { h, btn, toast, sheet, confirmDialog, store, setChildren, pill, segmented, toggleSwitch } from './js/ui.js';
import { icon } from './js/icons.js';
import { isDesktop, onLayoutChange, layoutPref, setLayoutPref } from './js/layout.js';
import { getMirrorDefault, setMirrorDefault, MIRROR_PROFILE } from './js/vsterm.js';
import { windowsPtyOf } from './js/rtlview.js';
import {
  SRV_FLAG_KEY, SRV_OFFER_KEY, SRV_HINT_KEY, SRV_SETUP_ITEM, SRV_MENU_ITEM, SRV_HINT_TEXT, SRV_STATUS_SUFFIX,
} from './js/wb/alwayson.js';

const TABS = [
  { id: 'terminals', label: 'Terminals', iconName: 'terminal', create: createTerminalsTab },
  { id: 'code', label: 'Code', iconName: 'code', create: createCodeTab },
  { id: 'screen', label: 'Screen', iconName: 'monitor', create: createScreenTab },
  { id: 'system', label: 'System', iconName: 'cpu', create: createSystemTab },
];

/* -------------------------------------------------------------- viewport */

// Keep a CSS variable with the *visible* height so full-screen views shrink
// (instead of being covered) when the on-screen keyboard opens.
let maxViewportH = 0;
let lastOrientation = '';
function syncViewport() {
  const vv = window.visualViewport;
  const height = vv ? vv.height : window.innerHeight;
  const orientation = window.innerWidth > window.innerHeight ? 'land' : 'port';
  if (orientation !== lastOrientation) { lastOrientation = orientation; maxViewportH = 0; }
  maxViewportH = Math.max(maxViewportH, height, window.innerHeight);
  const root = document.documentElement;
  root.style.setProperty('--vvh', `${Math.round(height)}px`);
  root.style.setProperty('--vvtop', `${Math.round(vv ? vv.offsetTop : 0)}px`);
  // A desktop window that gets shorter is not an on-screen keyboard.
  const desk = document.documentElement.classList.contains('desk');
  document.body.classList.toggle('kbd-open', !desk && height < maxViewportH * 0.78);
}
if (window.visualViewport) {
  window.visualViewport.addEventListener('resize', syncViewport);
  window.visualViewport.addEventListener('scroll', syncViewport);
}
window.addEventListener('resize', syncViewport);
syncViewport();

/* ----------------------------------------------------------------- boot */

// #token= (old pairing link: stored at once) or #pair= (pairing code: exchanged before connecting).
const fromLink = captureFromHash();
const tokenFromLink = !!(fromLink && fromLink.token);
// `device` is this device's display name for other devices ("Unsaved changes from Phone"). The socket
// goes to /ws?m=<machine id> once this origin knows which PC it talks to (pair.js).
const conn = new Conn({ getToken, url: phoneSocketUrl(), device: deviceName() });
const vs = createVsState(conn);

const app = {
  conn,
  vs,
  /** xterm `windowsPty` option derived from the PC's Windows build (better reflow with ConPTY). */
  windowsPty: null,
  setBadge,
  noteSysInfo(info) {
    // Windows only: a Mac's sys.info.os ("Darwin Kernel …") matched the old /win/ test.
    const w = windowsPtyOf(info, conn.info && conn.info.platform);
    if (w) app.windowsPty = w;
  },
};

// The computers (built before the tabs: the Code tab reads app.machines when it starts).
const machines = createMachines({
  fetchHealth: httpHealth(),
  current: currentMachine,
  visible: () => document.visibilityState !== 'hidden',
  openAdd: () => new Promise((resolve) => {
    if (isPairScreenOpen()) { resolve(null); return; }
    showPairScreen({ mode: 'add', onPaired: (r) => resolve(r || null), onCancel: () => resolve(null) });
  }),
  notify: (text, opts = {}) => toast(text, { type: 'ok', ...(opts.action ? { action: opts.action, timeout: 10000 } : {}) }),
  switchComputer: (id, hint) => switchComputer(id, hint),
});
app.machines = machines;
// The relay closed the socket with 4503 (the computer is off): watch /healthz instead of retrying.
conn.onOffline = () => machines.watchOffline(currentMachine(), () => conn.reconnectNow());
document.addEventListener('visibilitychange', () => machines.visibilityChanged());
window.addEventListener('focus', () => machines.refresh());
window.addEventListener('online', () => machines.refresh());

/* ------------------------------------------------- the server copy (step 3) */

const lsGet = (k) => { try { return localStorage.getItem(k); } catch { return null; } };
const lsSet = (k, v) => { try { localStorage.setItem(k, v); } catch { /* private mode */ } };
let srvKeysP = null;
let srvCopyP = null;
let srvCopyNow = null; // the copy once loaded (beforeunload and visibilitychange cannot wait for srvCopyP)
let srvWebOn = null; // the connected computer answers sync.web.get().on (null: not asked yet)
const srvChannels = new WeakMap(); // copy → the BroadcastChannel made for it (closed with it)

/** The page's globals without IndexedDB: vaultkey.js's probe then says 'unsupported' (it cannot keep data). */
function noStoreEnv() {
  const w = window;
  let localStorage = null;
  try { localStorage = w.localStorage; } catch { localStorage = null; }
  return {
    isSecureContext: w.isSecureContext, crypto: w.crypto, DecompressionStream: w.DecompressionStream,
    location: w.location, navigator: w.navigator, localStorage, indexedDB: null,
  };
}

/** The browser's key and credential (vaultkey.js on vaultdb.js): opened on first use only. */
function loadSrvKeys() {
  if (!srvKeysP) {
    srvKeysP = (async () => {
      const [dbm, keym, netm] = await Promise.all([import('./js/wb/vaultdb.js'), import('./js/wb/vaultkey.js'), import('./js/wb/vaultnet.js')]);
      // vaultkey.js calls makeNet(cred, opts): (null, {}) for the bare /healthz client, (cred, {onAuthFailed}) after.
      const makeNet = (cred, opts) => netm.createVaultNet({ cred, ...opts });
      let db = null;
      try {
        db = await dbm.openVaultDb({ indexedDB: window.indexedDB });
      } catch (err) {
        console.warn('[termpocket] server copy: this browser could not open its store', err && err.message);
      }
      if (!db) {
        // IndexedDB refused (some private modes): the panel still opens and says why (C10 Unsupported).
        // Not kept: the next open tries the store again.
        srvKeysP = null;
        return { db: null, keys: keym.createVaultKeys({ db: async () => null, makeNet, channel: null, env: noStoreEnv() }) };
      }
      const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('termpocket-vault') : null;
      const keys = keym.createVaultKeys({ db, makeNet, channel });
      if (typeof keys.onChange === 'function') {
        keys.onChange((st) => {
          // Forgotten (or set up again): the next app.srvCopy() starts from the new state.
          if (st && st.state !== 'none') return;
          const p = srvCopyP;
          srvCopyP = null;
          if (p) p.then((c) => { if (c) disposeSrvCopy(c); }, () => {});
        });
      }
      return { db, keys };
    })();
    srvKeysP.catch(() => { srvKeysP = null; });
  }
  return srvKeysP;
}
function disposeSrvCopy(c) {
  if (srvCopyNow === c) srvCopyNow = null;
  try { c.dispose(); } catch { /* ignore */ }
  const ch = srvChannels.get(c);
  srvChannels.delete(c);
  if (ch) { try { ch.close(); } catch { /* closed */ } }
}
app.srvKeys = async () => (await loadSrvKeys()).keys;
/** The server copy (srvcopy.js) once this browser is set up; null when it is not. */
app.srvCopy = () => {
  if (lsGet(SRV_FLAG_KEY) !== '1') return Promise.resolve(null);
  if (!srvCopyP) {
    srvCopyP = (async () => {
      const [{ db, keys }, fmt, sc] = await Promise.all([loadSrvKeys(), import('./js/wb/syncfmt-web.js'), import('./js/wb/srvcopy.js')]);
      // vaultkey.js reads IndexedDB on first use: `await keys.state()` waits for that load (the plain
      // snapshot says 'none' until then).
      const st = typeof keys.state === 'function' ? await keys.state() : null;
      if (!db || !st || st.state === 'none' || st.state === 'unsupported') return null;
      const channel = typeof BroadcastChannel === 'function' ? new BroadcastChannel('termpocket-vault') : null;
      let copy;
      try {
        copy = sc.openSrvCopy({ keys, db, fmt, machines, channel });
      } catch (err) {
        if (channel) { try { channel.close(); } catch { /* closed */ } }
        throw err;
      }
      if (channel) srvChannels.set(copy, channel);
      srvCopyNow = copy;
      return copy;
    })();
    const p = srvCopyP;
    p.then((c) => { if (!c && srvCopyP === p) srvCopyP = null; }, () => { if (srvCopyP === p) srvCopyP = null; });
  }
  return srvCopyP;
};
app.srvMode = false;
// Changes made on the server copy that did not reach the server yet (the tab was closed or went to
// a computer first): sent once this page runs, whichever computer it is on. Only a browser that is
// set up (termpocket.vault = "1"), and only when it has such changes (srvcopy.js resume()).
setTimeout(() => {
  if (lsGet(SRV_FLAG_KEY) !== '1') return;
  app.srvCopy().then((c) => (c && typeof c.resume === 'function' ? c.resume() : null))
    .catch((err) => console.warn('[termpocket] server copy: unsent changes', err && err.message));
}, 5000);

const statusPill = document.getElementById('statusPill');
const statusText = statusPill.querySelector('.status-text');
const offlineBar = document.getElementById('offlineBar');
const menuBtn = document.getElementById('menuBtn');
menuBtn.append(icon('sliders', { size: 20 }));
menuBtn.addEventListener('click', () => showMenu());
const onStatusClick = () => {
  if (conn.status === STATUS.OFFLINE || conn.status === STATUS.IDLE) conn.reconnectNow();
  else if (conn.status === STATUS.UNAUTHORIZED) openPairing();
  else showMenu();
};
statusPill.addEventListener('click', onStatusClick);

// Desktop sidebar footer: host + connection status + settings (§8.3).
const sideFoot = document.getElementById('sideFoot');
const sideHost = h('span', { class: 'side-host ellipsis' }, 'TermPocket');
const sideState = h('span', { class: 'side-state ellipsis' }, 'Starting…');
const sideDot = h('span', { class: 'status-dot', 'aria-hidden': 'true' });
const sideConn = h('button', { type: 'button', class: 'side-conn', title: 'Connection', onClick: onStatusClick },
  sideDot, h('span', { class: 'side-conn-text' }, sideHost, sideState));
setChildren(sideFoot, sideConn,
  h('button', { type: 'button', class: 'icon-btn side-menu', 'aria-label': 'Settings and connection', title: 'Settings', onClick: () => showMenu() }, icon('gear', { size: 18 })));

/* ------------------------------------------------------------------ tabs */

const tabState = new Map(); // id → { button, panel, api }
let activeTab = null;

for (const t of TABS) {
  const button = document.getElementById(`tab-${t.id}`);
  const panel = document.getElementById(`panel-${t.id}`);
  button.prepend(icon(t.iconName, { size: 22 }));
  button.addEventListener('click', () => {
    if (activeTab === t.id) panel.scrollTo({ top: 0, behavior: 'smooth' });
    else showTab(t.id);
  });
  let api = null;
  try {
    api = t.create(panel, app) || {};
  } catch (err) {
    console.error(`[termpocket] failed to init ${t.id} tab`, err);
    panel.append(h('div', { class: 'empty err' }, `This tab failed to load: ${err.message}`));
    api = {};
  }
  tabState.set(t.id, { button, panel, api });
}

/** Open a PTY session in the Terminals tab (desktop: as a tab of its split view). */
app.openTerminalSession = (s) => {
  showTab('terminals');
  const api = tabState.get('terminals').api;
  if (api && api.openSession) api.openSession(s);
};

document.documentElement.classList.toggle('is-touch', !window.matchMedia('(any-pointer: fine)').matches);
onLayoutChange(() => {
  // Panels re-measure (xterm fit, canvas) after the shell switched between sidebar and tab bar.
  const st = activeTab && tabState.get(activeTab);
  requestAnimationFrame(() => { try { st && st.api.onShow && st.api.onShow(); } catch (err) { console.error(err); } });
});

function showTab(id) {
  if (!tabState.has(id)) id = 'terminals';
  if (activeTab === id) return;
  const prev = activeTab && tabState.get(activeTab);
  if (prev) {
    prev.panel.classList.remove('active');
    prev.button.classList.remove('active');
    prev.button.setAttribute('aria-selected', 'false');
    try { prev.api.onHide && prev.api.onHide(); } catch (err) { console.error(err); }
  }
  activeTab = id;
  const next = tabState.get(id);
  next.panel.classList.add('active');
  next.button.classList.add('active');
  next.button.setAttribute('aria-selected', 'true');
  document.body.dataset.tab = id;
  store.set('tab', id);
  try { next.api.onShow && next.api.onShow(); } catch (err) { console.error(err); }
}

function setBadge(tabId, value) {
  const st = tabState.get(tabId);
  if (!st) return;
  const b = st.button.querySelector('.badge');
  if (!b) return;
  const text = value === 0 || value == null ? '' : String(value);
  b.hidden = !text;
  b.textContent = text.length > 3 ? '99+' : text;
}

showTab(store.get('tab', 'terminals'));

/* ---------------------------------------------------------------- status */

let offlineTick = 0;
const offlineText = h('span', { class: 'offline-text' });
const offlineUse = h('button', { type: 'button', class: 'offline-use', hidden: true, onClick: () => useOtherComputer() }, '');
setChildren(offlineBar,
  icon('wifiOff', { size: 16 }),
  offlineText,
  offlineUse,
  h('button', { type: 'button', class: 'offline-retry', onClick: () => conn.reconnectNow() }, 'Retry now'));

/** The name of a saved computer for texts (the page's own one falls back to the auth result). */
function computerName(id) {
  return machines.name(id) || (id === currentMachine() && conn.info && conn.info.hostname) || 'Your PC';
}

/** Another saved computer that is online now, or null. */
function otherOnline() {
  return machines.list().find((m) => !m.current && m.online === true) || null;
}

/** The offline bar's "Use <Mac>": the whole page moves there, with the Code tab's folder if it has one. */
function useOtherComputer() {
  const other = otherOnline();
  if (!other) return;
  const from = currentMachine();
  let path = null;
  try { path = typeof app.codeFolder === 'function' ? app.codeFolder(from, other.id) : null; } catch { path = null; }
  switchComputer(other.id, { reason: 'offline', from, ...(typeof path === 'string' && path ? { path } : {}) });
}

/**
 * Switch the page to another computer (reload). The Code tab backs up its editors first
 * (app.beforeSwitch, at most 2.5 s; settled: it did already); unsaved edits that are still not
 * backed up (the phone editor, an offline PC) ask first. → true when the page is going.
 */
let switching = false;
async function switchComputer(id, hint, { settled = false } = {}) {
  if (switching) return false;
  switching = true;
  try {
    return await switchComputerNow(id, hint, settled);
  } finally {
    switching = false;
  }
}
// The Code tab's [Open] and its move by itself (code.js) back up first, then come here.
app.switchComputer = (id, hint) => switchComputer(id, hint, { settled: true });

async function switchComputerNow(id, hint, settled) {
  if (!settled && typeof app.beforeSwitch === 'function') {
    try {
      await Promise.race([Promise.resolve(app.beforeSwitch()), new Promise((resolve) => { setTimeout(resolve, 2500); })]);
    } catch { /* best effort */ }
  }
  if (anyEditorDirty()) {
    const ok = await confirmDialog({
      title: 'Switch and lose unsaved edits?',
      message: 'Some open files have changes that are not saved yet. Save them first, or switch anyway.',
      confirmText: 'Switch anyway', cancelText: 'Cancel', danger: true,
    });
    if (!ok) return false;
    reloadingAnyway = true; // beforeunload must not ask a second time
  }
  if (machines.switchTo(id, hint)) return true;
  reloadingAnyway = false;
  toast('This browser is not paired with that computer.', { type: 'err' });
  return false;
}

function renderStatus() {
  const s = conn.status;
  statusPill.dataset.status = s;
  document.body.dataset.conn = s;
  clearInterval(offlineTick);
  let text;
  switch (s) {
    case STATUS.ONLINE: text = (conn.info && conn.info.hostname) || 'Connected'; break;
    case STATUS.CONNECTING: text = 'Connecting…'; break;
    case STATUS.AUTH: text = 'Authenticating…'; break;
    case STATUS.UNAUTHORIZED: text = 'Not paired'; break;
    case STATUS.OFFLINE: text = 'Offline'; break;
    default: text = 'Disconnected';
  }
  statusText.textContent = text;
  statusPill.title = s === STATUS.ONLINE ? `Connected to ${text}` : text;
  sideFoot.dataset.status = s;
  sideHost.textContent = (conn.info && conn.info.hostname) || machines.name(currentMachine()) || 'Your PC';
  sideHost.title = sideHost.textContent;
  sideState.textContent = s === STATUS.ONLINE
    ? `Online${conn.info && conn.info.version ? ` · v${conn.info.version}` : ''}`
    : s === STATUS.OFFLINE ? 'Offline · click to retry' : text;
  sideConn.title = s === STATUS.ONLINE ? `Connected to ${text} (${location.host})` : text;

  const showBar = s === STATUS.OFFLINE;
  const parked = showBar && conn.parked;
  offlineBar.hidden = !showBar;
  offlineBar.classList.toggle('parked', parked);
  if (parked) {
    // The relay said the computer is off (4503): no countdown, machines.js watches it.
    const cur = currentMachine();
    const hl = machines.health(cur);
    offlineText.textContent = offlineBarText(computerName(cur), hl && hl.online === false ? hl.lastSeen : null)
      + (app.srvMode ? SRV_STATUS_SUFFIX : '');
    const other = otherOnline();
    offlineUse.hidden = !other;
    offlineUse.textContent = other ? `Use ${other.name}` : '';
    offlineUse.title = other ? `Open this page on ${other.name}` : '';
  } else {
    offlineUse.hidden = true;
  }
  if (showBar && !parked) {
    // Only the countdown text changes every second: rebuilding the Retry button each tick
    // would swallow a tap that lands between pointerdown and click.
    const renderBar = () => {
      const left = Math.max(0, Math.ceil((conn.retryAt - Date.now()) / 1000));
      offlineText.textContent = `${conn.detail ? `${conn.detail} · ` : 'Connection lost · '}${left ? `retrying in ${left}s` : 'retrying…'}`
        + (app.srvMode ? SRV_STATUS_SUFFIX : '');
    };
    renderBar();
    offlineTick = setInterval(renderBar, 1000);
  }
}
// Health arrives later than the 4503: "since 12:40" and "Use <Mac>" update the bar.
machines.onChange(() => { if (conn.status === STATUS.OFFLINE) renderStatus(); });
app.renderStatus = renderStatus; // the Code tab entered or left the server copy

/**
 * The connected computer's Server copy switch (sync.web.get, feature syncWeb): remembered for the
 * Code tab's note when both computers are off (termpocket.vault.offer), and a one-time hint while
 * this browser is not set up. The gate is sync.web.get().on, never the feature alone.
 */
async function checkSrvWeb() {
  if (!conn.online || !conn.has('syncWeb')) { srvWebOn = null; return; }
  let on = false;
  try {
    const r = await conn.request('sync.web.get', {}, { timeout: 8000 });
    on = !!(r && r.on === true);
  } catch { return; }
  srvWebOn = on;
  if (!on) return;
  lsSet(SRV_OFFER_KEY, '1');
  if (lsGet(SRV_FLAG_KEY) === '1' || lsGet(SRV_HINT_KEY) === '1') return;
  lsSet(SRV_HINT_KEY, '1');
  // [Set up], or a tap on the toast: Not now.
  toast(SRV_HINT_TEXT, { type: 'info', timeout: 12000, action: { label: 'Set up', onClick: () => openServerCopy() } });
}
conn.on('sync.web.changed', () => { checkSrvWeb(); });

/** The Server copy panel (vaultkey-ui.js): setup, status, or the new sync code after a rotation. */
async function openServerCopy(mode = null) {
  try {
    const [keys, ui] = await Promise.all([app.srvKeys(), import('./js/wb/vaultkey-ui.js')]);
    let st = null;
    try { st = typeof keys.state === 'function' ? await keys.state() : null; } catch { st = null; }
    const s = st && st.state;
    const m = mode || (s === 'rotated' ? 'rekey' : s === 'ready' || s === 'revoked' ? 'status' : 'setup');
    await ui.showServerCopy({ app, conn, keys, mode: m });
  } catch (err) {
    toast(`Could not open the server copy settings: ${err && err.message ? err.message : String(err)}`, { type: 'err' });
  }
}
app.openServerCopy = openServerCopy;


conn.on('status', renderStatus);
let announcePairing = tokenFromLink; // a fresh pairing link: confirm once the PC accepted it
conn.on('ready', ({ info, reconnect }) => {
  renderStatus();
  if (usingFallback() && info.machineId && info.machineId !== currentMachine()) {
    // The 4503 fallback (/ws without m) reached another PC: go back to this PC's own address.
    endFallback();
    conn.stop();
    conn.url = phoneSocketUrl();
    conn.start();
    return;
  }
  // The first auth without a known machine: an M3 PC gives its id; from now on /ws?m=<id>.
  if (maybeRememberMachine(info)) conn.url = phoneSocketUrl();
  // Computers: its name and platform, and it is online.
  machines.noteAuth(info);
  if (announcePairing) {
    announcePairing = false;
    toast(`Paired with ${info.hostname || 'your PC'}`, { type: 'ok' });
  } else if (reconnect) toast(`Reconnected to ${info.hostname || 'PC'}`, { type: 'ok', timeout: 1600 });
  // Learn the Windows build once for xterm's ConPTY reflow heuristics.
  if (!app.windowsPty && (info.platform === 'win32' || !info.platform)) {
    conn.request('sys.info').then((si) => app.noteSysInfo(si)).catch(() => {});
  }
  checkSrvWeb();
});
conn.on('features.changed', () => { if (srvWebOn === null) checkSrvWeb(); });
conn.on('down', () => machines.noteDown());
// The PC still runs an older engine (relay legacy slot): /ws?m= gets 4503, so try /ws once (pair.js).
conn.on('closed', (close) => {
  if (!fallbackWithoutMachine(close)) return;
  conn.url = phoneSocketUrl();
  setTimeout(() => conn.reconnectNow(), 0);
});

function unauthorizedText(reason) {
  const self = deviceKind() === 'phone' ? 'This phone' : 'This browser';
  if (reason === 'revoked') return `${self} was removed from the PC’s devices. Pair again.`;
  if (reason === 'legacy off') return 'Legacy pairing was turned off on the PC. Pair again with a code.';
  if (reason === 'bad token') return 'The PC rejected this pairing. Pair again with a code from your PC (TermPocket tray › Pair a device…).';
  return undefined;
}

let forgetting = false; // Menu › Forget this device is revoking this device on the PC
conn.on('unauthorized', ({ reason }) => {
  if (forgetting) { renderStatus(); return; }
  if (usingFallback()) {
    // The 4503 fallback reached a PC that does not know this token: one failure, no more. Keep the
    // token (this PC never rejected it) and wait for it on its own address again.
    endFallback();
    conn.url = phoneSocketUrl();
    setTimeout(() => conn.start(), 0);
    return;
  }
  renderStatus();
  if (reason !== 'not paired') forgetToken(currentMachine());
  openPairing(unauthorizedText(reason));
});

function openPairing(error, pair = null) {
  if (isPairScreenOpen()) return;
  // Other saved computers: "Not now" opens the menu, where Computers can switch to one of them.
  const others = machines.list().some((m) => !m.current);
  showPairScreen({
    error,
    pair,
    // A #pair= link opened on a device that is already paired: it can go back to that pairing.
    onCancel: pair && getToken() ? () => { conn.url = phoneSocketUrl(); conn.start(); }
      : others ? () => showMenu() : null,
    onPaired: (r) => {
      machines.notePairing(r);
      announcePairing = true;
      conn.stop();
      conn.url = phoneSocketUrl();
      conn.start();
    },
  });
}

renderStatus();
if (fromLink && 'pair' in fromLink) {
  // A #pair= link: exchange the code first (the PC asks its user), then connect with the new token.
  openPairing(undefined, fromLink);
} else if (getToken()) {
  conn.start();
} else {
  openPairing();
}

/* ------------------------------------------------------------------ menu */

let installPrompt = null;
window.addEventListener('beforeinstallprompt', (e) => {
  e.preventDefault();
  installPrompt = e;
});
window.addEventListener('appinstalled', () => { installPrompt = null; toast('TermPocket installed', { type: 'ok' }); });

function showMenu() {
  const info = conn.info || {};
  const online = conn.online;
  const rows = [
    ['PC', online ? info.hostname : '—'],
    ['User', online ? info.user : '—'],
    ['Agent', info.version ? `v${info.version} · ${info.platform || ''}` : '—'],
    ['Address', location.host],
    ['Pairing', online ? pairingLabel(info.deviceId) : '—'],
  ];
  machines.refresh();
  const computers = computersCard(() => s.close());
  const s = sheet({
    title: 'TermPocket',
    subtitle: online ? 'Connected' : conn.status === STATUS.UNAUTHORIZED ? 'Not paired' : 'Not connected',
    onClose: () => computers.dispose(),
    content: () => h('div', { class: 'menu' },
      h('div', { class: 'menu-card' },
        h('div', { class: 'menu-status' },
          h('span', { class: 'status-dot', 'data-status': conn.status }),
          h('span', { class: 'menu-host' }, online ? (info.hostname || 'PC') : 'Offline')),
        h('dl', { class: 'kv-list' }, rows.map(([k, v]) => [h('dt', null, k), h('dd', { class: 'mono' }, v || '—')])),
        Array.isArray(info.features) && info.features.length
          ? h('div', { class: 'chips' }, info.features.map((f) => pill(f, 'muted')))
          : null),
      computers.el,
      settingsCard(),
      h('div', { class: 'menu-actions' },
        btn(online ? 'Reconnect' : 'Connect now', {
          iconName: 'refresh',
          onClick: () => { s.close(); if (conn.status === STATUS.UNAUTHORIZED) openPairing(); else { conn.stop(); conn.start(); } },
        }),
        installPrompt ? btn('Install app', {
          iconName: 'download', variant: 'primary',
          onClick: async () => {
            s.close();
            try { await installPrompt.prompt(); } catch { /* ignore */ }
            installPrompt = null;
          },
        }) : null,
        btn('Check for app update', {
          iconName: 'upload', variant: 'ghost',
          onClick: async () => {
            s.close();
            try {
              const reg = navigator.serviceWorker && await navigator.serviceWorker.getRegistration();
              if (reg) { await reg.update(); toast('Checked for updates'); }
              else location.reload();
            } catch { location.reload(); }
          },
        }),
        btn('Forget this device', {
          iconName: 'unlink', variant: 'danger',
          onClick: async () => {
            const ok = await confirmDialog({
              title: 'Forget this device?',
              message: 'The pairing is removed from this device (and from the PC’s devices when it is online). You’ll need a new pairing code to connect again.',
              confirmText: 'Forget', danger: true, iconName: 'unlink',
            });
            if (!ok) return;
            s.close();
            // A device paired by code removes itself from the PC's devices (best effort).
            const own = conn.online && conn.info && typeof conn.info.deviceId === 'string' && conn.info.deviceId.startsWith('d_')
              ? conn.info.deviceId : null;
            forgetting = true; // the PC closes this socket with 4401 "revoked": not an error here
            try {
              if (own) await conn.request('devices.revoke', { id: own }, { timeout: 3000 }).catch(() => {});
              conn.stop();
              const cur = currentMachine();
              forgetDevice(cur);
              if (cur) machines.forget(cur);
            } finally {
              forgetting = false;
            }
            renderStatus();
            openPairing();
          },
        })),
      h('p', { class: 'menu-foot' }, 'Your PC is reached over Tailscale or your own relay; nothing passes through third-party servers.')),
  });
}

/**
 * Menu › Computers: every computer this browser is paired with (a dot: online / offline / not
 * known), the one in use marked; a click moves the page there; "Forget" per other computer; "Add a
 * computer…". Live while the menu is open. → {el, dispose()}
 */
function computersCard(closeMenu) {
  const list = h('div', { class: 'comp-list', role: 'list' });
  const render = () => {
    const items = machines.list();
    setChildren(list, items.length
      ? items.map((m) => computerRow(m, closeMenu))
      : h('div', { class: 'field-hint' }, 'No computers saved yet.'));
  };
  render();
  const off = machines.onChange(render);
  // The server copy (step 3): "Set up this browser…" while the connected computer has it on and this
  // browser is not set up, else "Server copy…" (set up, or a computer said it has it on before).
  // Nothing for someone who never turned it on.
  const setUp = lsGet(SRV_FLAG_KEY) === '1';
  const srvItem = setUp || srvWebOn === true || lsGet(SRV_OFFER_KEY) === '1'
    ? btn(!setUp && srvWebOn === true ? SRV_SETUP_ITEM : SRV_MENU_ITEM, {
      iconName: 'globe', variant: 'ghost', small: true, cls: 'comp-add comp-srv',
      onClick: () => { closeMenu(); openServerCopy(); },
    })
    : null;
  const el = h('div', { class: 'menu-card comp-card' },
    h('span', { class: 'field-label' }, 'Computers'),
    list,
    btn('Add a computer…', {
      iconName: 'plus', variant: 'ghost', small: true, cls: 'comp-add',
      onClick: () => { closeMenu(); addComputer(); },
    }),
    srvItem);
  return { el, dispose: off };
}

function computerRow(m, closeMenu) {
  const dot = h('span', {
    class: 'status-dot', 'aria-hidden': 'true',
    'data-status': m.online === true ? 'online' : m.online === false ? 'offline' : 'unknown',
  });
  const text = h('span', { class: 'comp-text' },
    h('span', { class: 'comp-name' }, m.name),
    h('span', { class: 'comp-sub' }, machineStatusText(m)));
  if (m.current) {
    return h('div', { class: 'comp-row current', role: 'listitem', 'aria-current': 'true' },
      h('div', { class: 'comp-main' }, dot, text, icon('check', { size: 16 })));
  }
  return h('div', { class: 'comp-row', role: 'listitem' },
    h('button', {
      type: 'button', class: 'comp-main', title: `Switch to ${m.name}`,
      onClick: () => { closeMenu(); switchComputer(m.id, { reason: 'user' }); },
    }, dot, text),
    h('button', { type: 'button', class: 'comp-forget', title: `Forget ${m.name}`, onClick: () => forgetComputer(m) }, 'Forget'));
}

async function forgetComputer(m) {
  const self = deviceKind() === 'phone' ? 'This phone' : 'This browser';
  const ok = await confirmDialog({
    title: `Forget ${m.name}?`,
    message: `${self} forgets its pairing with ${m.name}. To use it again, pair again.`,
    confirmText: 'Forget', danger: true, iconName: 'unlink',
  });
  if (!ok) return;
  machines.forget(m.id);
  toast(`Forgot ${m.name}`, { type: 'ok', timeout: 1800 });
}

/** Computers › Add a computer…: the pairing screen in "add" mode (the page stays where it is). */
async function addComputer() {
  await machines.addComputer();
  // A refused token while the add screen was open: its pairing screen was not shown.
  if (conn.status === STATUS.UNAUTHORIZED && !isPairScreenOpen()) openPairing();
}

/** The menu's "Pairing" row from the auth result's deviceId. */
function pairingLabel(deviceId) {
  if (typeof deviceId !== 'string') return 'pairing link';
  if (deviceId.startsWith('d_')) return 'paired by code';
  if (deviceId === 'legacy') return 'legacy pairing link';
  if (deviceId === 'local') return 'this PC';
  return deviceId;
}

/**
 * "New VS Code terminals are phone-visible": the user-level default terminal profile of VS Code
 * (settings.get / settings.mirrorDefault, §5.2). Asked from a connected window when the menu opens.
 */
function mirrorDefaultField() {
  const hint = h('span', { class: 'field-hint' });
  let busy = false;
  const sw = toggleSwitch(false, async (v) => {
    if (busy) { sw.set(!v); return; }
    busy = true;
    sw.el.disabled = true;
    const r = await setMirrorDefault(conn, vs, v);
    busy = false;
    sw.el.disabled = false;
    sw.set(r == null ? !v : r);
  }, { label: 'New VS Code terminals are phone-visible' });
  const setHint = (text) => { hint.textContent = text; };
  if (!vs.windows.length || !conn.online) {
    sw.el.disabled = true;
    setHint('Needs a VS Code window with the TermPocket extension.');
  } else {
    sw.el.disabled = true;
    setHint('Checking VS Code…');
    getMirrorDefault(conn, vs).then((on) => {
      if (on == null) { setHint('Not available — update the TermPocket extension on the PC.'); return; }
      sw.set(on);
      sw.el.disabled = false;
      setHint(`New terminals open with the “${MIRROR_PROFILE}” profile: full live output and history here. Terminals already open stay ordinary.`);
    });
  }
  return h('div', { class: 'field row-field' },
    h('span', { class: 'setting-text' }, h('span', { class: 'setting-title' }, 'Phone-visible VS Code terminals'), hint),
    sw.el);
}

/** Settings block of the menu: layout override, VS Code terminal default and Remote Desktop options. */
function settingsCard() {
  const layoutSeg = segmented([
    { value: 'auto', label: 'Auto' }, { value: 'desktop', label: 'Desktop' }, { value: 'phone', label: 'Phone' },
  ], layoutPref(), (v) => {
    setLayoutPref(v);
    toast(v === 'auto' ? `Layout follows the window (${isDesktop() ? 'desktop' : 'phone'} now)` : `${v === 'desktop' ? 'Desktop' : 'Phone'} layout`, { timeout: 1800 });
  }, { cls: 'seg-sm' });
  const clip = toggleSwitch(store.get('rdpClipSync', true) !== false, (v) => store.set('rdpClipSync', v), { label: 'Clipboard sync in Remote Desktop' });
  const cursor = toggleSwitch(store.get('rdpHideCursor', false) === true, (v) => store.set('rdpHideCursor', v), { label: 'Hide local cursor in Remote Desktop' });
  return h('div', { class: 'menu-card settings-card' },
    h('div', { class: 'field' }, h('span', { class: 'field-label' }, 'Layout'), layoutSeg.el,
      h('div', { class: 'field-hint' }, 'Auto: sidebar & split views on a wide window with a mouse, tab bar on phones.')),
    mirrorDefaultField(),
    h('div', { class: 'field row-field' },
      h('span', { class: 'setting-text' }, h('span', { class: 'setting-title' }, 'Remote Desktop clipboard sync'),
        h('span', { class: 'field-hint' }, 'Local → PC when the view gets focus, PC → local after Ctrl+C / Ctrl+X')),
      clip.el),
    h('div', { class: 'field row-field' },
      h('span', { class: 'setting-text' }, h('span', { class: 'setting-title' }, 'Hide local cursor'),
        h('span', { class: 'field-hint' }, 'Remote Desktop shows only the PC’s pointer over the picture')),
      cursor.el));
}

/* ------------------------------------------------- unsaved-edit guard */

// Desktop keeps several editor tabs alive: Ctrl+W (VS Code habit), F5 or closing the window must not
// drop their unsaved edits silently.
window.addEventListener('beforeunload', (e) => {
  if (reloadingAnyway || (!anyEditorDirty() && !srvUnsent())) return;
  e.preventDefault();
  e.returnValue = '';
});

// The server copy: a save goes up 2 s later (at least 10 s after the one before). Closing the page before
// that asks first (it would stay in this browser until the website is opened here again), and a hidden page
// (another tab, the window closed, the screen locked) sends it at once.
function srvUnsent() {
  if (!srvCopyNow || lsGet(SRV_FLAG_KEY) !== '1') return false;
  try { return srvCopyNow.edits.unsent() === true; } catch { return false; }
}
document.addEventListener('visibilitychange', () => {
  if (document.visibilityState !== 'hidden' || !srvCopyNow) return;
  try { srvCopyNow.edits.hurry(); } catch { /* sent when its time comes */ }
});

async function reloadForUpdate() {
  if (anyEditorDirty()) {
    const ok = await confirmDialog({
      title: 'Reload and lose unsaved edits?',
      message: 'Some open files have changes that are not saved to the PC yet. Save them first, or reload anyway.',
      confirmText: 'Reload anyway', cancelText: 'Cancel', danger: true,
    });
    if (!ok) return;
    reloadingAnyway = true; // the user chose to discard: beforeunload must not ask a second time
  }
  location.reload();
}
let reloadingAnyway = false;

/* --------------------------------------------------------- service worker */

if ('serviceWorker' in navigator && window.isSecureContext) {
  // Only announce updates when an older worker was already controlling this page.
  const hadController = !!navigator.serviceWorker.controller;
  window.addEventListener('load', () => {
    navigator.serviceWorker.register('./sw.js').then((reg) => {
      reg.addEventListener('updatefound', () => {
        const nw = reg.installing;
        if (!nw) return;
        nw.addEventListener('statechange', () => {
          if (nw.state === 'activated' && hadController) {
            toast('A new version is ready', { action: { label: 'Reload', onClick: reloadForUpdate }, timeout: 10000 });
          }
        });
      });
    }).catch((err) => console.warn('[termpocket] service worker registration failed', err));
  });
}
