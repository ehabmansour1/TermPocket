// WebSocket client for the agent's phone socket (/ws) — PROTOCOL §3 / §4.
//
//  * First frame is always {"t":"req","id":1,"m":"auth","p":{token, client, device?}} (client "pwa", or
//    "desktop" from the desktop app).
//  * Request/response correlation with per-request timeouts (ids restart at 1 per socket).
//  * Failed responses become RpcError with the frame's `code`/`data` (PROTOCOL §10.5, E_CONFLICT …).
//  * Server events are re-emitted under their own name (e.g. 'pty.data'); `features.changed` also
//    updates `info.features` (the file services come and go, PROTOCOL §10.6).
//  * Binary frames are emitted as 'binary' (ArrayBuffer).
//  * Automatic reconnect with exponential backoff + jitter; liveness probing.
//  * A relay's close 4503 ('PC offline' / 'unknown PC') with an `onOffline` hook set (the website
//    sets it, app.js → machines.js): no retry loop; the connection is `parked` (status offline) and
//    the hook watches the PC (/healthz) and calls reconnect() when it is back. reconnectNow(), a
//    visible page and the browser's 'online' event still try at once. Without the hook (the desktop
//    app: its doors never send 4503) a 4503 is retried with the backoff like any other drop.
//  * vsc(windowId, …) relays to a VS Code window, or — for a pseudo window id 'ws:<ws>' (a folder
//    opened in TermPocket, no VS Code) — maps the extension's methods onto the native fs.* calls,
//    and editor.tabs / editor.active onto the folder's shared state (its tabs in TermPocket).
//
// Local events:  'status' (status, detail) · 'ready' ({info, reconnect}) · 'down' ·
//                'closed' ({code, reason}: every socket close, after 'down'; also kept as conn.lastClose) ·
//                'unauthorized' ({reason: 'not paired'|'bad token'|'revoked'|'legacy off'}) ·
//                'binary' (ArrayBuffer) · 'evt' (name, payload)
// has(feature) reads info.features (e.g. 'pty2'). The liveness probe stays pty.list: the engine
// answers it from its own cache, even while the terminal host reconnects.

export class Emitter {
  #handlers = new Map();

  on(ev, fn) {
    let set = this.#handlers.get(ev);
    if (!set) this.#handlers.set(ev, (set = new Set()));
    set.add(fn);
    return () => set.delete(fn);
  }

  once(ev, fn) {
    const off = this.on(ev, (...args) => { off(); fn(...args); });
    return off;
  }

  emit(ev, ...args) {
    const set = this.#handlers.get(ev);
    if (!set) return;
    for (const fn of [...set]) {
      try { fn(...args); } catch (err) { console.error(`[termpocket] "${ev}" handler failed`, err); }
    }
  }
}

/**
 * Error returned by the agent ({ok:false, e, code?, data?}). `code` is a machine-readable
 * E_[A-Z_]+ code when the agent sent one (E_CONFLICT, E_NOWS …); `data` its details.
 */
export class RpcError extends Error {
  constructor(message, method, code, data) {
    super(message);
    this.name = 'RpcError';
    this.method = method;
    if (typeof code === 'string' && code) {
      this.code = code;
      if (data !== undefined) this.data = data;
    }
  }
}

/** Connection-level failure (offline, timeout, socket closed). */
export class ConnError extends Error {
  constructor(message) {
    super(message);
    this.name = 'ConnError';
  }
}

export const STATUS = Object.freeze({
  IDLE: 'idle',
  CONNECTING: 'connecting',
  AUTH: 'auth',
  ONLINE: 'online',
  OFFLINE: 'offline',
  UNAUTHORIZED: 'unauthorized',
});

const BACKOFF_MIN = 500;
const BACKOFF_MAX = 15000;
const RATE_LIMIT_DELAY = 60000;
const CONNECT_TIMEOUT = 15000;
const IDLE_PROBE_AFTER = 40000;
// After a refused auth the PC closes the socket with 4401 and a reason ("revoked", "legacy pairing
// turned off", "bad token"): wait this long for that close before giving up on it.
const AUTH_CLOSE_GRACE = 2000;

/**
 * The reason of an 'unauthorized' event from the close reason of a 4401 (PROTOCOL §10.13): the PC
 * revoked this device, or turned legacy pairing off; anything else is a rejected token.
 */
export function unauthorizedReason(closeReason) {
  const r = String(closeReason || '').trim().toLowerCase();
  if (r === 'revoked') return 'revoked';
  if (r === 'legacy pairing turned off') return 'legacy off';
  return 'bad token';
}

const UNAUTHORIZED_DETAIL = {
  revoked: 'This device was removed from the PC',
  'legacy off': 'Legacy pairing was turned off on the PC',
  'bad token': 'Pairing token rejected',
};

export function defaultSocketUrl() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  return `${proto}//${location.host}/ws`;
}

/* ------------------------------------------------------------------ origin id (hot exit) */

const ORIGIN_KEY = 'termpocket.origin';
const ORIGIN_RE = /^[A-Za-z0-9_-]{16}$/;
const ORIGIN_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
let memoryOrigin = null; // when localStorage is not available (private mode)

/** A new random id of 16 characters from [A-Za-z0-9_-]. */
export function newOriginId() {
  const bytes = new Uint8Array(16);
  const c = globalThis.crypto;
  if (c && typeof c.getRandomValues === 'function') c.getRandomValues(bytes);
  else for (let i = 0; i < bytes.length; i++) bytes[i] = Math.floor(Math.random() * 256);
  let out = '';
  for (const b of bytes) out += ORIGIN_ALPHABET[b & 63];
  return out;
}

/**
 * This client's origin id, kept in localStorage['termpocket.origin'] (one per browser profile or
 * desktop WebView). Sent as buffer.put {origin}: unsaved buffers are restored without asking only
 * by the client that made them (PROTOCOL §10.10).
 */
export function originId() {
  let stored = null;
  try { stored = globalThis.localStorage ? globalThis.localStorage.getItem(ORIGIN_KEY) : null; } catch { stored = null; }
  if (typeof stored === 'string' && ORIGIN_RE.test(stored)) return stored;
  if (memoryOrigin) return memoryOrigin;
  const id = newOriginId();
  memoryOrigin = id;
  try { if (globalThis.localStorage) globalThis.localStorage.setItem(ORIGIN_KEY, id); } catch { /* memory only */ }
  return id;
}

/* ------------------------------------------------------------------ ws: pseudo windows */

const WS_WINDOW_PREFIX = 'ws:';
const FOLDER_UNSUPPORTED = 'Not available for folders opened in TermPocket';
/** Extension methods that map 1:1 onto the native fs.* methods (same params plus ws, same results). */
const WS_FORWARD = new Set(['fs.list', 'fs.read', 'fs.blob', 'fs.write', 'fs.stat', 'fs.search', 'fs.mkdir', 'fs.rename', 'fs.delete']);
/**
 * Answered locally for a folder: there is no VS Code window behind it. editor.tabs / editor.active
 * come from the folder's shared state when the PC has it (feature `state`), else these.
 */
const WS_LOCAL = { 'editor.tabs': () => [], 'editor.active': () => null, 'diagnostics.list': () => [], 'commands.list': () => [] };
/** The tabs of a folder's shared state document (STATE_TABS_MAX of editor-monaco.js). */
const WS_TABS_MAX = 40;
const RANGE_REF_RE = /^range:([0-9a-f]{40}(?:[0-9a-f]{24})?\^?)\.\.([0-9a-f]{40}(?:[0-9a-f]{24})?)(?:\|[\s\S]+)?$/;

/** A path's key in a folder's shared state (wb/base.js pathKey). */
const statePathKey = (p) => String(p || '').replace(/[\\/]+$/, '').toLowerCase();
/** A range ref side for a label: '1a2b3c4^', '1a2b3c4' (wb/gitgraph.js shortRev). */
function shortRevOf(rev) {
  const t = String(rev || '');
  const caret = t.endsWith('^');
  return (caret ? t.slice(0, -1) : t).slice(0, 7) + (caret ? '^' : '');
}

/** A diff tab's label, as the workbench shows it (editor-monaco.js tabInfo). */
function diffTabLabel(name, ref) {
  if (ref === 'disk') return `${name} (On Disk ↔ Unsaved)`;
  if (ref.startsWith('sync:')) {
    return ref.endsWith(':merged') ? `${name} (merge preview ↔ Working Tree)` : `${name} (Upload ↔ Working Tree)`;
  }
  const m = RANGE_REF_RE.exec(ref);
  if (m) return `${name} (${shortRevOf(m[1])} ↔ ${shortRevOf(m[2])})`;
  return `${name} (Working Tree)`;
}

/** The {line, column} a folder's view state keeps for `path` (1-based), or {}. */
function viewPos(viewState, path) {
  const v = viewState && typeof viewState === 'object' && !Array.isArray(viewState) ? viewState[statePathKey(path)] : null;
  if (!v || typeof v !== 'object') return {};
  const line = Number(v.line) | 0;
  const column = Number(v.column) | 0;
  return line > 0 ? { line, column: column > 0 ? column : 1 } : {};
}

/**
 * A folder's shared state document (state.get {ws} → {rev, doc}; doc.editors = {v:1, tabs:[{path,
 * ref?, preview?}], active: 'file:<pathKey>' | 'diff:<ref>:<pathKey>'}, doc.viewState = {<pathKey>:
 * {line, column, …}}) → the extension's editor.tabs: [{path, label, isActive, isPreview, ref?,
 * line?, column?, group: 0}] (at most 40, no repeats; a diff tab is labelled like the workbench's).
 */
export function wsEditorTabs(doc) {
  const d = doc && typeof doc === 'object' ? doc : {};
  const ed = d.editors && typeof d.editors === 'object' ? d.editors : {};
  const list = Array.isArray(ed.tabs) ? ed.tabs : [];
  const activeKey = typeof ed.active === 'string' ? ed.active : '';
  const seen = new Set();
  const out = [];
  for (const t of list) {
    if (out.length >= WS_TABS_MAX) break;
    if (!t || typeof t !== 'object' || typeof t.path !== 'string' || !t.path) continue;
    const ref = typeof t.ref === 'string' && t.ref ? t.ref : '';
    const key = ref ? `diff:${ref}:${statePathKey(t.path)}` : `file:${statePathKey(t.path)}`;
    if (seen.has(key)) continue;
    seen.add(key);
    const name = baseName(t.path);
    const tab = {
      path: t.path,
      label: ref ? diffTabLabel(name, ref) : name,
      isActive: key === activeKey,
      isPreview: t.preview === true,
      group: 0,
      ...viewPos(d.viewState, t.path),
    };
    if (ref) tab.ref = ref;
    out.push(tab);
  }
  return out;
}

/** The same document → the extension's editor.active: {path, line, column} of the active tab, or null. */
export function wsEditorActive(doc) {
  const tab = wsEditorTabs(doc).find((t) => t.isActive);
  if (!tab) return null;
  return { path: tab.path, line: tab.line || 1, column: tab.column || 1 };
}

/** True for a pseudo window id 'ws:<ws>' (a folder opened in TermPocket). */
export function isWsWindow(windowId) {
  return typeof windowId === 'string' && windowId.startsWith(WS_WINDOW_PREFIX);
}

function baseName(p) {
  const t = String(p || '').replace(/[\\/]+$/, '');
  const i = Math.max(t.lastIndexOf('/'), t.lastIndexOf('\\'));
  return (i >= 0 ? t.slice(i + 1) : t) || t;
}

export class Conn extends Emitter {
  /**
   * @param {{ getToken: () => string|null, url?: string, device?: string, client?: string,
   *           onOffline?: (ctl: {code: number, reason: string, reconnect: () => void}) => (() => void)|void }} opts
   *   device: this device's display name, sent with auth ("Unsaved changes from <device>").
   *   client: the client kind sent with auth ('pwa', or 'desktop' from the desktop app).
   *   onOffline: called after a close 4503 instead of the retry loop; it returns stop(), called when
   *   the connection leaves the parked state (any new attempt, or stop()). Also settable later.
   */
  constructor({ getToken, url = defaultSocketUrl(), device = '', client = 'pwa', onOffline = null }) {
    super();
    this.url = url;
    this.getToken = getToken;
    /** The 4503 hook (see the file header), or null. */
    this.onOffline = typeof onOffline === 'function' ? onOffline : null;
    /** True after a 4503 while onOffline watches the PC: no retry timer runs. */
    this.parked = false;
    this._parkStop = null;
    this.device = typeof device === 'string' ? device.trim().slice(0, 64) : '';
    this.client = typeof client === 'string' && client.trim() ? client.trim().slice(0, 40) : 'pwa';
    /** {code, reason, at} of the last socket close, or null. */
    this.lastClose = null;
    this.status = STATUS.IDLE;
    this.detail = '';
    /** Result of the last successful auth (hostname, version, features…). */
    this.info = null;
    this.retryAt = 0;

    this._ws = null;
    this._nextId = 1;
    this._pending = new Map();
    this._attempt = 0;
    this._readyCount = 0;
    this._stopped = true;
    this._retryTimer = null;
    this._connectTimer = null;
    this._lastRx = 0;
    this._probing = false;
    this._authRejected = false;
    /** ms to wait for the PC's 4401 close (and its reason) after a refused auth. */
    this.authCloseGrace = AUTH_CLOSE_GRACE;

    this._livenessTimer = setInterval(() => this._checkLiveness(), 10000);
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState !== 'visible') return;
      if (this.status === STATUS.OFFLINE) this.reconnectNow();
      else if (this.status === STATUS.ONLINE && Date.now() - this._lastRx > 15000) this._probe();
    });
    window.addEventListener('online', () => { if (this.status === STATUS.OFFLINE) this.reconnectNow(); });
  }

  get online() { return this.status === STATUS.ONLINE; }

  /**
   * True when the PC advertises `feature` (auth result `features`, kept current by
   * features.changed): e.g. has('pty2') while the app's terminal host speaks terminals v2.
   */
  has(feature) {
    const f = this.info && Array.isArray(this.info.features) ? this.info.features : null;
    return !!f && typeof feature === 'string' && f.includes(feature);
  }

  /** Start connecting (no-op if already running). */
  start() {
    this._stopped = false;
    if (this._ws) return;
    this._authRejected = false;
    this._attempt = 0;
    this._open();
  }

  /** Close and stop reconnecting. */
  stop() {
    this._stopped = true;
    clearTimeout(this._retryTimer);
    this._unpark();
    const ws = this._ws;
    if (ws) this._drop(ws, 'stopped', 1000);
    this._setStatus(STATUS.IDLE);
  }

  /** Skip the backoff wait and try again right away. */
  reconnectNow() {
    if (this._stopped) { this.start(); return; }
    if (this._ws) return; // connecting or connected already
    clearTimeout(this._retryTimer);
    this._attempt = 0;
    this._open();
  }

  /**
   * Send a request and await its result.
   * @param {string} m       method
   * @param {object} [p]     params
   * @param {{timeout?: number}} [opts]
   */
  request(m, p, { timeout = 20000 } = {}) {
    const ws = this._ws;
    if (!ws || this.status !== STATUS.ONLINE || ws.readyState !== WebSocket.OPEN) {
      return Promise.reject(new ConnError('Not connected to the PC'));
    }
    return this._rawRequest(ws, m, p, timeout);
  }

  /**
   * Relay a call to a VS Code window (§4.2). The agent itself times out at 30 s.
   * A pseudo window id 'ws:<ws>' is a folder opened in TermPocket: the call goes to the native
   * methods instead (see vscWs).
   */
  vsc(windowId, m, p, { timeout = 35000 } = {}) {
    if (isWsWindow(windowId)) return this.vscWs(windowId.slice(WS_WINDOW_PREFIX.length), m, p, { timeout });
    return this.request('vsc.call', { windowId, m, p: p ?? {} }, { timeout });
  }

  /**
   * The extension's methods for a folder opened in TermPocket (`ws`), with the extension's
   * result shapes: workspace.info → {name, folders, activeFile}; fs.* → the native fs.* with `ws`;
   * editor.tabs / editor.active → the folder's tabs in TermPocket (state.get {ws}: wsEditorTabs,
   * wsEditorActive; one state.get for both while it runs), or [] / null when the PC has no shared
   * state; diagnostics.list/commands.list answered locally; anything else (editor.open/close/save,
   * commands.run …) → RpcError E_UNSUPPORTED.
   */
  vscWs(ws, m, p, { timeout = 35000 } = {}) {
    const params = p && typeof p === 'object' ? p : {};
    if (m === 'workspace.info') {
      return this.request('workspace.info', { ws }, { timeout }).then((info) => {
        const roots = info && Array.isArray(info.roots) ? info.roots : [];
        return {
          name: (info && info.name) || baseName(roots[0]),
          folders: roots.map((path) => ({ name: baseName(path), path })),
          activeFile: null,
        };
      });
    }
    if (WS_FORWARD.has(m)) return this.request(m, { ...params, ws }, { timeout });
    if ((m === 'editor.tabs' || m === 'editor.active') && this.has('state')) {
      return this._wsState(ws, timeout).then((r) => {
        const doc = r && typeof r === 'object' ? r.doc : null;
        return m === 'editor.tabs' ? wsEditorTabs(doc) : wsEditorActive(doc);
      });
    }
    if (Object.prototype.hasOwnProperty.call(WS_LOCAL, m)) return Promise.resolve(WS_LOCAL[m]());
    return Promise.reject(new RpcError(FOLDER_UNSUPPORTED, m, 'E_UNSUPPORTED'));
  }

  /** state.get {ws}, shared by the calls made while it runs (editor.tabs and editor.active together). */
  _wsState(ws, timeout) {
    if (!this._wsStateLoads) this._wsStateLoads = new Map();
    let p = this._wsStateLoads.get(ws);
    if (!p) {
      p = this.request('state.get', { ws }, { timeout: Math.min(timeout, 30000) })
        .finally(() => { if (this._wsStateLoads.get(ws) === p) this._wsStateLoads.delete(ws); });
      this._wsStateLoads.set(ws, p);
    }
    return p;
  }

  /** Fire-and-forget event to the agent (symmetric envelope). */
  notify(ev, p) {
    const ws = this._ws;
    if (!ws || ws.readyState !== WebSocket.OPEN || this.status !== STATUS.ONLINE) return false;
    try { ws.send(JSON.stringify({ t: 'evt', ev, p: p ?? {} })); return true; } catch { return false; }
  }

  /** Bytes queued on the socket (useful for input throttling). */
  get bufferedAmount() { return this._ws ? this._ws.bufferedAmount : 0; }

  /* -------------------------------------------------------------- internals */

  _setStatus(status, detail = '') {
    if (this.status === status && this.detail === detail) return;
    this.status = status;
    this.detail = detail;
    this.emit('status', status, detail);
  }

  _open() {
    clearTimeout(this._retryTimer);
    this._unpark();
    const token = this.getToken();
    if (!token) {
      this._setStatus(STATUS.UNAUTHORIZED, 'Not paired');
      this.emit('unauthorized', { reason: 'not paired' });
      return;
    }
    this._setStatus(STATUS.CONNECTING);
    let ws;
    try {
      ws = new WebSocket(this.url);
    } catch (err) {
      console.warn('[termpocket] WebSocket construction failed', err);
      this._scheduleRetry();
      return;
    }
    ws.binaryType = 'arraybuffer';
    this._ws = ws;
    this._nextId = 1;
    this._lastRx = Date.now();

    this._connectTimer = setTimeout(() => {
      if (this._ws === ws && this.status !== STATUS.ONLINE) this._drop(ws, 'connect timeout');
    }, CONNECT_TIMEOUT);

    ws.onopen = () => {
      if (this._ws !== ws) return;
      this._setStatus(STATUS.AUTH);
      const auth = this.device ? { token, client: this.client, device: this.device } : { token, client: this.client };
      this._rawRequest(ws, 'auth', auth, 12000).then((info) => {
        if (this._ws !== ws) return;
        clearTimeout(this._connectTimer);
        this.info = info || {};
        this._attempt = 0;
        this._setStatus(STATUS.ONLINE);
        const reconnect = this._readyCount++ > 0;
        this.emit('ready', { info: this.info, reconnect });
      }).catch((err) => {
        if (this._ws !== ws) return;
        if (err instanceof RpcError) {
          // "bad token" — the agent closes with 4401 right after; don't retry. Wait briefly for that
          // close: its reason says why ("legacy pairing turned off" while the answer says "bad token").
          this._authRejected = true;
          clearTimeout(this._connectTimer);
          this._connectTimer = setTimeout(() => {
            if (this._ws === ws) this._drop(ws, err.message, 1000);
          }, this.authCloseGrace);
        } else {
          this._drop(ws, err.message);
        }
      });
    };
    ws.onmessage = (e) => this._onMessage(ws, e.data);
    ws.onclose = (e) => this._onClose(ws, e.code, e.reason);
    ws.onerror = () => { /* a close event always follows */ };
  }

  _rawRequest(ws, m, p, timeout) {
    return new Promise((resolve, reject) => {
      const id = this._nextId++;
      const timer = setTimeout(() => {
        if (this._pending.delete(id)) reject(new ConnError(`Timed out waiting for the PC (${m})`));
      }, timeout);
      this._pending.set(id, { resolve, reject, timer, m });
      try {
        ws.send(JSON.stringify({ t: 'req', id, m, p: p ?? {} }));
      } catch (err) {
        clearTimeout(timer);
        this._pending.delete(id);
        reject(new ConnError(err.message || 'send failed'));
      }
    });
  }

  _onMessage(ws, data) {
    if (ws !== this._ws) return;
    this._lastRx = Date.now();
    if (typeof data !== 'string') {
      if (data instanceof ArrayBuffer) this.emit('binary', data);
      else if (data && typeof data.arrayBuffer === 'function') data.arrayBuffer().then((b) => this.emit('binary', b));
      return;
    }
    let msg;
    try { msg = JSON.parse(data); } catch {
      console.warn('[termpocket] dropped non-JSON frame');
      return;
    }
    if (!msg || typeof msg !== 'object') return;
    if (msg.t === 'res') {
      const pend = this._pending.get(msg.id);
      if (!pend) return;
      this._pending.delete(msg.id);
      clearTimeout(pend.timer);
      if (msg.ok) pend.resolve(msg.r);
      else {
        const code = typeof msg.code === 'string' ? msg.code : undefined;
        pend.reject(new RpcError(msg.e || 'request failed', pend.m, code, code ? msg.data : undefined));
      }
    } else if (msg.t === 'evt') {
      const p = msg.p ?? {};
      // The file services connect after the engine (PROTOCOL §10.6): keep info.features current.
      if (msg.ev === 'features.changed' && this.info && p && Array.isArray(p.features)) {
        this.info.features = p.features.filter((f) => typeof f === 'string');
      }
      this.emit('evt', msg.ev, p);
      if (typeof msg.ev === 'string') this.emit(msg.ev, p);
    } else if (msg.t === 'req') {
      // The phone exposes no methods; answer politely per §3.
      try {
        ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: `unknown method: ${msg.m}` }));
      } catch { /* ignore */ }
    }
  }

  /**
   * Forcefully abandon a socket and run the close logic immediately. The close is reported as 4401
   * after a refused auth, 1000 for stop(), else 1006 (no answer / timeout).
   */
  _drop(ws, reason, code = 4000) {
    if (ws !== this._ws) return;
    ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
    try { ws.close(code, String(reason).slice(0, 100)); } catch { /* ignore */ }
    const reported = this._authRejected ? 4401 : reason === 'stopped' ? 1000 : 1006;
    this._onClose(ws, reported, reason);
  }

  _onClose(ws, code, reason) {
    if (ws !== this._ws) return;
    this._ws = null;
    clearTimeout(this._connectTimer);
    const wasOnline = this.status === STATUS.ONLINE;
    for (const [, pend] of this._pending) {
      clearTimeout(pend.timer);
      pend.reject(new ConnError('Connection to the PC was lost'));
    }
    this._pending.clear();
    if (wasOnline) this.emit('down');
    const closed = {
      code: Number.isFinite(code) ? code : 1006,
      reason: typeof reason === 'string' ? reason : String(reason ?? ''),
    };
    this.lastClose = { ...closed, at: Date.now() };
    this.emit('closed', closed);

    if (code === 4401 || this._authRejected) {
      this._stopped = true;
      const why = unauthorizedReason(closed.reason);
      this._setStatus(STATUS.UNAUTHORIZED, UNAUTHORIZED_DETAIL[why]);
      this.emit('unauthorized', { reason: why });
      return;
    }
    if (this._stopped) return;
    if (code === 4429) {
      this._scheduleRetry(RATE_LIMIT_DELAY, 'Too many failed attempts — waiting');
      return;
    }
    if (code === 4503 && typeof this.onOffline === 'function' && this._park(closed)) return;
    this._scheduleRetry(undefined, reason && reason !== 'stopped' ? String(reason) : '');
  }

  /**
   * After a relay's 4503: no retry timer; status offline (detail = the close reason) and the
   * onOffline hook watches the PC. → false when the hook failed (then the backoff runs as before).
   */
  _park(closed) {
    clearTimeout(this._retryTimer);
    this._retryTimer = null;
    this.retryAt = 0;
    this._attempt = 0;
    this.parked = true;
    const detail = closed.reason || 'PC offline';
    // The UI reads `parked` when it renders: report the status even when it did not change.
    if (this.status === STATUS.OFFLINE && this.detail === detail) this.emit('status', this.status, this.detail);
    else this._setStatus(STATUS.OFFLINE, detail);
    let stop;
    try {
      stop = this.onOffline({ code: closed.code, reason: closed.reason, reconnect: () => this.reconnectNow() });
    } catch (err) {
      console.error('[termpocket] onOffline failed', err);
      this.parked = false;
      return false;
    }
    if (!this.parked) {
      // The hook reconnected at once (or stop() ran): it no longer watches.
      if (typeof stop === 'function') { try { stop(); } catch { /* ignore */ } }
      return true;
    }
    this._parkStop = typeof stop === 'function' ? stop : null;
    return true;
  }

  /** Leave the parked state: the hook stops watching. */
  _unpark() {
    if (!this.parked) return;
    this.parked = false;
    const stop = this._parkStop;
    this._parkStop = null;
    if (stop) {
      try { stop(); } catch (err) { console.error('[termpocket] onOffline stop failed', err); }
    }
  }

  _scheduleRetry(delay, why = '') {
    clearTimeout(this._retryTimer);
    if (delay == null) {
      const base = Math.min(BACKOFF_MAX, BACKOFF_MIN * 2 ** this._attempt);
      delay = Math.round(base * (0.8 + Math.random() * 0.4));
      this._attempt = Math.min(this._attempt + 1, 10);
    }
    this.retryAt = Date.now() + delay;
    this._setStatus(STATUS.OFFLINE, why);
    this._retryTimer = setTimeout(() => {
      if (!this._stopped && !this._ws) this._open();
    }, delay);
  }

  _checkLiveness() {
    if (this.status !== STATUS.ONLINE || document.visibilityState !== 'visible') return;
    if (Date.now() - this._lastRx > IDLE_PROBE_AFTER) this._probe();
  }

  /** Cheap round-trip to detect half-open sockets (e.g. after a network switch). */
  async _probe() {
    if (this._probing || !this._ws) return;
    const ws = this._ws;
    this._probing = true;
    try {
      await this._rawRequest(ws, 'pty.list', {}, 8000);
    } catch (err) {
      if (err instanceof ConnError && this._ws === ws) this._drop(ws, 'no response');
    } finally {
      this._probing = false;
    }
  }
}
