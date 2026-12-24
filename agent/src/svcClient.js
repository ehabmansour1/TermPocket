// Services forwarder (PROTOCOL.md §10.5–10.12, §10.17): the engine's client of the desktop host's services
// pipe. The host (TermPocket.exe, crates/tp-services) runs workspaces, files, git, state and unsaved buffers
// (and Upload/Get), and since M5 the terminals (`pty.*`, kept in its terminal host termpocket-ptyd); the engine
// forwards `workspace.* fs.* git.* state.* buffer.* sync.* pty.*` to it and routes the events it sends back
// (`to:[clientId]` → only those sockets; `vs:<windowId>` pseudo clients → the VS Code mirror plumbing of
// ptyFacade.js). `pty.list` stays in the engine: ptyFacade.js answers it from its cache.
//
// The host hands the pipe name and a per-start secret to the engine as one JSON line on stdin (index.js);
// they are never in the environment or on disk. Wire format: JSON lines.
//
//   engine → host  {"op":"hello","nonce":cn}
//   host → engine  {"t":"hello","nonce":sn,"proof":HMAC(secret,"termpocket-svc\n"+cn+"\n"+sn),"protocol":1,"pid"}
//   engine → host  {"op":"auth","proof":HMAC(secret,"termpocket-svcclient\n"+sn+"\n"+cn)}
//   host → engine  {"t":"ready","protocol":1,"version","features"}
//   engine → host  {"id","op":"call","m","p","client":{id,via,name,device,local,deviceId}}
//                  {"op":"engine"|"client.closed"|"pty.mirror",…}
//   host → engine  {"t":"res","id","ok","r"|"e","code"?,"data"?} · {"t":"evt","ev","p","to"?:[clientId]}
//                  {"t":"features","features":[…]}  (the host's features changed, e.g. `pty2`)
//
// Ordering (D21): after a `res` line, the lines read after it are handled in a later macrotask (one queue of
// lines per connection), so the promise continuations of that reply (the server writing it to the phone, the
// facade sending mirror.open) run before any later event, e.g. `pty.data`, is routed.
//
// Upload/Get (M4, feature `sync`, PROTOCOL.md §10.15): the host may send `{"t":"net","id","req"}`, an HTTPS request
// to the relay's /sync/v1 API that the engine makes for it (syncNet.js: allowlist, credential, queue); the engine
// answers `{"op":"net.res","id","status","json"|"b64"|"e"}`. When the host advertises `sync` in its features the
// engine reports `{"op":"sync.net",state,dev,epoch,limits,push}` after every ready and on every change, and
// passes the relay's pushes on as `{"op":"sync.push",seq,tags,epoch?}` / `{"op":"sync.push","reset":true,epoch}`.
//
// The engine checks the host's proof first (an impostor on the pipe learns nothing); a wrong proof stops
// the forwarder for good. Otherwise it reconnects with a 1 s → 10 s backoff.
//
// The door (desktop app M6, PROTOCOL.md §10.19): the host may be the door, which runs parts of the engine in
// Rust. Its `ready` line carries `"door":["relay",…]` (the parts it offers); the engine delegates what it
// may (`delegable` minus config.json `nodeFallback`) once, at the first ready, and says so in its `engine` op
// (`delegate`, plus `port`, `host`, `pid` once it listens). While `relay` is delegated the engine never
// sends `sync.net` / `sync.push` (the door's transport owns tp-services' sync state), forwards `relay.*` and
// `syncnet.*` with callDoor() (no per-client cap, its own timeouts), sends `{"op":"relay.tags"}` after every
// `engine` op and on every change, and gets `{"t":"relay"}`, `{"t":"door"}` and `{"t":"log"}` lines back.
// While `helper` is delegated (M6b) index.js forwards `sys.* proc.* power clip.* screen.* input.*` and
// `door.clipFormats` with callDoor(); the door's screen frames arrive as `{"t":"bin","to":[id],"b64"}` lines
// (each after its `screen.meta` event) and go to those sockets as binary messages, uncompressed; when a
// socket's `bufferedAmount` then crosses 4 MiB the engine reports the edges as
// `{"op":"client.buffered","client":{"id"},"high":true|false}` (polling every 50 ms while it is high).

import crypto from 'node:crypto';
import net from 'node:net';
import { handshakeProof } from './server.js';
import { DEFAULT_LIMITS } from './syncNet.js';

/** Namespaces forwarded to the services (`pty.list` excepted: ptyFacade.js answers it). */
export const SVC_NS = new Set(['workspace', 'fs', 'git', 'state', 'buffer', 'sync', 'pty']);
/** Methods of a forwarded namespace that the engine answers itself. */
const SVC_LOCAL = new Set(['pty.list']);
/**
 * Features the auth result adds while the services pipe is connected. `sync` (M4), `syncAuto` (auto-sync:
 * sync.link / links / auto / hold), `gitClone` (git.clone), `pty2` (M5: the app's terminal host is
 * termpocket-ptyd) and `ptyTitle` (the terminal host sends program titles and takes `pty.rename {reset}`,
 * §10.17) are added on top only while the connected host advertises them, in its `ready.features` or a
 * later `{"t":"features"}` line (an older host never does).
 */
export const SVC_FEATURES = ['fs', 'git', 'workspace', 'state', 'buffer'];
/** Host features passed on to the clients. */
const SVC_DYNAMIC = ['sync', 'syncAuto', 'gitClone', 'pty2', 'ptyTitle'];

/** Proof the HOST returns for the engine's hello: label "termpocket-svc", engine nonce then host nonce. */
export const svcProof = (s, cn, sn) => handshakeProof(s, 'termpocket-svc', cn, sn);
/** Proof the ENGINE sends in `auth`: label "termpocket-svcclient", host nonce then engine nonce. */
export const svcClientProof = (s, cn, sn) => handshakeProof(s, 'termpocket-svcclient', sn, cn);

/** Before auth: a line may not exceed this (the host enforces the same). */
export const SVC_PREAUTH_MAX_LINE = 4096;
/** After auth (a 12 MiB file in JSON can grow past 16 MiB with escapes). */
export const SVC_MAX_LINE = 24 * 1024 * 1024;
/** In-flight forwarded calls per phone socket. */
export const SVC_MAX_INFLIGHT = 16;
/**
 * Keystroke-like terminal calls (D22): never refused by the cap above (typing fast, or a paste split into
 * chunks, would hit it), only by this separate, larger cap per socket.
 */
export const SVC_EXEMPT = new Set(['pty.input', 'pty.resize', 'pty.claimSize', 'pty.setVisible', 'pty.detach']);
export const SVC_MAX_EXEMPT_INFLIGHT = 256;
export const SVC_CALL_TIMEOUT_MS = 30_000;
/** pty.create / pty.restore: the services may first have to (re)start the terminal host. */
export const SVC_PTY_START_TIMEOUT_MS = 25_000;
/** git.* calls: the clients wait up to 65 s for stage/unstage/discard, so the engine waits longer. */
export const SVC_GIT_TIMEOUT_MS = 70_000;
/** git.clone: the host lets a clone run up to 30 minutes. */
export const SVC_CLONE_TIMEOUT_MS = 31 * 60_000;
/** sync.upload / apply / undo / export / import / auto (they move files through the relay). */
export const SVC_SYNC_LONG_TIMEOUT_MS = 150_000;
/** sync.status / sync.preview (they may fetch from the relay or run a merge first). */
export const SVC_SYNC_STATUS_TIMEOUT_MS = 60_000;

const SYNC_LONG = new Set([
  'sync.upload', 'sync.apply', 'sync.undo', 'sync.export', 'sync.import', 'sync.auto',
]);

/**
 * Parts of the engine a door may run: `relay` (M6a: the relay client and the Upload/Get transport) and
 * `helper` (M6b: the Windows helper with sys.* proc.* power clip.* screen.* input.*).
 */
export const DOOR_PARTS = ['relay', 'helper'];
/** A socket whose `bufferedAmount` is above this is backed up (§5.5; screen.js MAX_BUFFERED_BYTES). */
export const DOOR_BUFFERED_HIGH = 4 * 1024 * 1024;
/** While a socket is backed up, its `bufferedAmount` is checked this often until it drains. */
export const DOOR_BUFFERED_POLL_MS = 50;
/** Namespaces of the door's own methods (forwarded with callDoor(), never with call()). */
const DOOR_HELPER_NS = new Set(['sys', 'proc', 'clip', 'screen', 'input']);
/** relay.* (except relay.set) and the default for door calls. */
export const DOOR_RELAY_TIMEOUT_MS = 30_000;
/** syncnet.* and the helper-backed methods (helper cold start 45 s + the longest operation, 20 s). */
export const DOOR_LONG_TIMEOUT_MS = 70_000;
/** input.text: 60 s + 5 ms per character. */
export const DOOR_TEXT_TIMEOUT_MS = 60_000;

/** How long the engine waits for the door to answer `m` (PROTOCOL.md §10.19; m67 §4.8). */
export function doorTimeoutFor(m, p) {
  if (typeof m !== 'string') return DOOR_RELAY_TIMEOUT_MS;
  if (m === 'input.text') {
    const n = typeof p?.text === 'string' ? p.text.length : 0;
    return DOOR_TEXT_TIMEOUT_MS + 5 * n;
  }
  if (m.startsWith('syncnet.')) return DOOR_LONG_TIMEOUT_MS;
  if (m === 'power' || m === 'door.clipFormats') return DOOR_LONG_TIMEOUT_MS;
  const dot = m.indexOf('.');
  if (dot > 0 && DOOR_HELPER_NS.has(m.slice(0, dot))) return DOOR_LONG_TIMEOUT_MS;
  return DOOR_RELAY_TIMEOUT_MS;
}

/** The methods of the door part `helper` (system.js and screen.js in this engine; PROTOCOL.md §8, §10.19). */
export const DOOR_HELPER_METHODS = Object.freeze([
  'sys.info', 'proc.list', 'proc.kill', 'power', 'clip.get', 'clip.set', 'sys.open',
  'screen.monitors', 'screen.start', 'screen.ack', 'screen.stop', 'screen.snapshot',
  'input.mouse', 'input.key', 'input.keyraw', 'input.releaseAll', 'input.text',
]);

/**
 * The `helper` part as one handler set (index.js, managed mode): every method of DOOR_HELPER_METHODS waits
 * until the delegation is settled, then goes to the door with `svc.callDoor()` while `helper` is delegated,
 * else to this engine's own sets (system.js / screen.js on the lazily created winhelper). The methods are
 * always listed, so the auth features keep `sys screen input` on every OS (D14); a method neither the door
 * nor a local set has answers `unknown method: <m>` as before.
 *
 * `proc.kill` (D15), while this engine runs the helper: besides system.js's own refusals (pid ≤ 4, this
 * engine, the helper), the services host's pid (`svc.hostPid()`) is refused as `refusing to kill the
 * TermPocket agent` and the terminal host's pid (`svc.ptyInfo().pid`) as `refusing to kill the TermPocket
 * terminal host`. The door applies the same rules itself.
 *
 * @param {object} opts
 * @param {object} opts.svc                     the forwarder (callDoor, doorStatus, hostPid, ptyInfo)
 * @param {Array<object|null>} [opts.sets]      this engine's helper sets (system, screen), null entries skipped
 * @param {() => Promise<unknown>} [opts.decided]  settles once the delegation is decided
 * @param {() => boolean} opts.delegated        is `helper` delegated now?
 */
export function createDoorHelperPart({ svc, sets = [], decided = () => Promise.resolve(), delegated }) {
  const local = sets.filter(Boolean);
  const isDelegated = () => {
    try {
      return !!delegated?.();
    } catch {
      return false;
    }
  };
  const localMethod = (m) => {
    for (const s of local) {
      const fn = s.methods?.[m];
      if (typeof fn === 'function') return fn;
    }
    return null;
  };
  /** D15 refusals this engine adds while it runs the helper itself (only for a valid request, as system.js orders them). */
  const guardKill = (p) => {
    const pid = p && typeof p === 'object' ? p.pid : undefined;
    if (!Number.isInteger(pid) || pid <= 4) return;
    if (p.force !== undefined && p.force !== null && typeof p.force !== 'boolean') return;
    const hostPid = typeof svc?.hostPid === 'function' ? svc.hostPid() : null;
    if (hostPid && pid === hostPid) throw new Error('refusing to kill the TermPocket agent');
    const pty = typeof svc?.ptyInfo === 'function' ? svc.ptyInfo() : null;
    if (pty && pty.mode === 'ptyd' && Number.isInteger(pty.pid) && pid === pty.pid) {
      throw new Error('refusing to kill the TermPocket terminal host');
    }
  };
  const methods = {};
  for (const m of DOOR_HELPER_METHODS) {
    methods[m] = async (p, client) => {
      await decided();
      if (isDelegated()) return svc.callDoor(m, p, client);
      const fn = localMethod(m);
      if (!fn) throw new Error(`unknown method: ${m}`);
      if (m === 'proc.kill') guardKill(p);
      return fn(p, client);
    };
  }
  const door = () => (typeof svc?.doorStatus === 'function' ? svc.doorStatus() : null);
  return {
    methods,
    /** The door hears of a closed socket from `client.closed` (svc's own onClientClose). */
    onClientClose(client) {
      if (isDelegated()) return undefined;
      const out = [];
      for (const s of local) {
        if (typeof s.onClientClose === 'function') out.push(s.onClientClose(client));
      }
      return Promise.all(out).then(() => undefined);
    },
    /** /status.screen: the door's `t:"door"` line while delegated, else screen.js. */
    monitorStatus() {
      if (isDelegated()) {
        const sc = door()?.screen;
        return { screen: { streams: Number(sc?.streams) || 0 } };
      }
      for (const s of local) {
        if (typeof s.monitorStatus !== 'function') continue;
        const part = s.monitorStatus();
        if (part && part.screen !== undefined) return { screen: part.screen };
      }
      return {};
    },
    /** /status.phones[].streaming: the ids in the door's `streaming` while delegated, else screen.js. */
    describeClient(client) {
      if (isDelegated()) {
        const ids = door()?.streaming;
        return { streaming: Array.isArray(ids) && !!client && ids.includes(client.id) };
      }
      let streaming = false;
      for (const s of local) {
        if (typeof s.describeClient !== 'function') continue;
        const d = s.describeClient(client);
        if (d && d.streaming) streaming = true;
      }
      return { streaming };
    },
    async dispose() {
      for (const s of local) await s.dispose?.();
    },
  };
}

/** A device kind as the door expects it in `client.kind`: computer | phone | browser | "". */
const KINDS = new Set(['computer', 'phone', 'browser']);

/** How long the engine waits for the services to answer method `m` (the workbench waits 10 s longer). */
export function timeoutFor(m) {
  if (typeof m !== 'string') return SVC_CALL_TIMEOUT_MS;
  if (m === 'git.clone') return SVC_CLONE_TIMEOUT_MS;
  if (m.startsWith('git.')) return SVC_GIT_TIMEOUT_MS;
  if (m === 'pty.create' || m === 'pty.restore') return SVC_PTY_START_TIMEOUT_MS;
  if (SYNC_LONG.has(m)) return SVC_SYNC_LONG_TIMEOUT_MS;
  if (m === 'sync.status' || m === 'sync.preview') return SVC_SYNC_STATUS_TIMEOUT_MS;
  return SVC_CALL_TIMEOUT_MS;
}

const HANDSHAKE_TIMEOUT_MS = 10_000;
const RECONNECT_MIN_MS = 1000;
const RECONNECT_MAX_MS = 10_000;
const NONCE_RE = /^[A-Za-z0-9_-]{22,128}$/;
/** Pseudo clients of the engine itself: VS Code windows showing mirrored terminals (ptyFacade.js). */
const PSEUDO_PREFIX = 'vs:';
const quiet = { info() {}, warn() {}, error() {}, debug() {} };

/** An Error that rpc.js sends with its code (and data): `{t:'res', ok:false, e, code, data?}`. */
export function svcError(message, code, data) {
  const err = new Error(message);
  if (typeof code === 'string' && code) err.code = code;
  if (code && data !== undefined) err.data = data;
  return err;
}

const noSvc = () => svcError('file services are starting; try again in a moment', 'E_NOSVC');

/** Constant-time comparison of two proofs (base64url strings). */
function proofEquals(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string') return false;
  const x = Buffer.from(a);
  const y = Buffer.from(b);
  return x.length === y.length && crypto.timingSafeEqual(x, y);
}

/**
 * JSON text with every lone-surrogate escape (`\ud800`, which JSON.stringify emits for a lone UTF-16
 * surrogate in a client's params) replaced by U+FFFD. The host's JSON parser refuses lone surrogates, and
 * a line it cannot parse closes the whole pipe (every pending call of every client fails). Paired
 * surrogates are never escaped by JSON.stringify, so an escaped one is always lone; `\\ud800` (an escaped
 * backslash followed by "ud800") is text and stays.
 */
export function wellFormedJson(text) {
  if (!/\\u[dD]/.test(text)) return text;
  return text.replace(/(\\+)u[dD][89a-fA-F][0-9a-fA-F]{2}/g, (m, bs) => (bs.length % 2 === 1 ? `${bs}ufffd` : m));
}

/**
 * The identity sent with every call (`client` of PROTOCOL.md §10.12); `client` may be absent (tests).
 * `via` is relay | tailscale | direct; `deviceId` is "local", "legacy", "d_…" or "".
 */
function clientInfo(client) {
  return {
    id: typeof client?.id === 'string' ? client.id : '',
    via: client?.via === 'relay' || client?.via === 'tailscale' ? client.via : 'direct',
    name: typeof client?.clientName === 'string' ? client.clientName : '',
    device: typeof client?.device === 'string' ? client.device : '',
    local: !!client?.local,
    deviceId: typeof client?.deviceId === 'string' ? client.deviceId : '',
    // The paired device's kind (M6, the door's relay.share / syncnet.enroll guards); "" for others.
    kind: KINDS.has(client?.deviceKind) ? client.deviceKind : '',
  };
}

/** The door parts a `ready` line offers (`door` array), or [] (a host without a door). */
function doorOfferOf(msg) {
  return Array.isArray(msg?.door) ? msg.door.filter((x) => typeof x === 'string') : [];
}

/** The dynamic features a host advertises (its `features` array) that the engine passes on. */
function dynamicFeatures(list) {
  const out = new Set();
  if (Array.isArray(list)) for (const f of list) if (SVC_DYNAMIC.includes(f)) out.add(f);
  return out;
}

/** What the host says about its terminal host (an optional `pty` object of `ready` / `features`), or null. */
function ptyInfoOf(x) {
  if (!x || typeof x !== 'object' || Array.isArray(x)) return null;
  return {
    mode: x.mode === 'ptyd' || x.mode === 'node' || x.mode === 'none' ? x.mode : null,
    pid: Number.isInteger(x.pid) && x.pid > 0 ? x.pid : null,
    version: typeof x.version === 'string' && x.version ? x.version.slice(0, 64) : null,
    startedAt: Number.isFinite(x.startedAt) ? x.startedAt : null,
  };
}

/** `{timeoutMs, exempt}` from call()'s 4th argument (a number is a timeout, as before M5). */
function callOptions(m, opts) {
  if (typeof opts === 'number') return { timeoutMs: opts, exempt: false };
  const o = opts && typeof opts === 'object' ? opts : {};
  return {
    timeoutMs: Number.isFinite(o.timeoutMs) && o.timeoutMs > 0 ? o.timeoutMs : timeoutFor(m),
    exempt: o.exempt === undefined ? SVC_EXEMPT.has(m) : !!o.exempt,
  };
}

/**
 * @param {object} opts
 * @param {object} [opts.log]
 * @param {object} opts.registry   phone registry (events go to its clients)
 * @param {string} [opts.hostname] this PC's name (the device name of local clients)
 * @param {string|null} [opts.machineId]
 * @param {string} [opts.version]
 * @param {object|null} [opts.syncNet]  the relay transport for Upload/Get (syncNet.js); null: every `net`
 *                                      request is answered "sync is not available in this engine"
 * @param {object} [opts.ptyTap]   see setPtyTap()
 * @param {string[]} [opts.delegable]  door parts this engine may delegate (DOOR_PARTS)
 * @param {string[]} [opts.fallback]   config.json `nodeFallback`: parts this engine keeps (never delegated)
 * @param {(parts: string[]) => void} [opts.onDelegate]  the delegated parts, once decided and on every change
 *                                      (they can only shrink: a later host that no longer offers a part)
 * @param {{relay?, door?, log?}} [opts.doorTap]  `{"t":"relay"|"door"|"log"}` lines of the door
 */
export function createSvcForwarder({
  log,
  registry,
  hostname = '',
  machineId = null,
  version = '',
  syncNet: syncNetOpt = null,
  ptyTap = null,
  delegable = [],
  fallback = [],
  onDelegate = null,
  doorTap = null,
} = {}) {
  const logger = log ?? quiet;
  /** The relay transport (syncNet.js) once this engine runs it (setSyncNet), or null. */
  let syncNet = syncNetOpt;
  /** Door parts delegated to the host (decided at the first ready, or locked by lockDelegate). */
  let delegate = [];
  let decided = false;
  let decidedNotified = false;
  const decidedWaiters = [];
  /** {port, host, pid} once the engine listens (setEngineInfo), sent in the `engine` op. */
  let engineInfo = null;
  /** The relay rendezvous tags of the live pairing codes (relay.tags, while `relay` is delegated). */
  let pairTags = [];
  /** The door's last `{"t":"door"}` line (its relay / helper status for /status), or null. */
  let doorStatus = null;
  const doorHandlers = doorTap && typeof doorTap === 'object' ? doorTap : {};
  const relayDelegated = () => delegate.includes('relay');
  /** The dynamic features (`sync`, `pty2`) the connected host advertises. */
  let hostFeatures = new Set();
  /** The host's terminal host as it describes it (optional), or null. */
  let hostPty = null;
  /** The pid the host's hello names (proc.kill refuses it), or null. */
  let hostPid = null;
  /** client → poll timer of the sockets reported `client.buffered {high:true}` (§5.5). */
  const backedUp = new Map();
  /** Bumped on every ready and every close: a `net.res` for an older connection is dropped. */
  let connGen = 0;
  let netSendWarned = false;
  let endpoint = null; // {pipe, secret}, set once by start()
  let disposed = false;
  let stopped = false; // the host failed its proof: never reconnect
  let sock = null; // the socket of the current attempt (handshake or connected)
  let connected = false;
  let since = null;
  let reconnectTimer = null;
  let reconnectDelay = RECONNECT_MIN_MS;
  let failuresLogged = 0;
  let onChange = null;
  let nextId = 1;
  /** {event(ev, p), pseudo(clientId, ev, p), connected(), disconnected()}: the terminals facade. */
  let tap = ptyTap && typeof ptyTap === 'object' ? ptyTap : null;
  /** id → {done} of forwarded calls on the current connection */
  const pending = new Map();
  /** Inflight counter for calls made without a phone client. */
  const internalClient = { id: '', via: 'direct', clientName: 'engine', device: '', local: true };

  const hostSync = () => hostFeatures.has('sync');

  const changed = () => {
    try {
      onChange?.();
    } catch (err) {
      logger.warn(`services: change handler failed: ${err.message}`);
    }
  };

  /** Call one of the facade's taps; it must never break the pipe. */
  function tapCall(name, ...args) {
    const fn = tap && tap[name];
    if (typeof fn !== 'function') return;
    try {
      fn(...args);
    } catch (err) {
      logger.warn(`services: terminal ${name} handler failed: ${err.message}`);
    }
  }

  /** Write one line to the connected host (dropped while disconnected). */
  function send(obj) {
    if (!connected || !sock || sock.destroyed) return false;
    let line;
    try {
      line = `${wellFormedJson(JSON.stringify(obj))}\n`;
    } catch (err) {
      logger.debug(`services: cannot serialise ${obj?.op}: ${err.message}`);
      return false;
    }
    sock.write(line);
    return true;
  }

  // ---- connection -------------------------------------------------------------------------------

  function scheduleReconnect() {
    if (reconnectTimer || disposed || stopped || !endpoint) return;
    const delay = reconnectDelay;
    reconnectDelay = Math.min(RECONNECT_MAX_MS, reconnectDelay * 2);
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      connect();
    }, delay);
    reconnectTimer.unref?.();
  }

  function connect() {
    if (disposed || stopped || !endpoint || sock) return;
    const { pipe, secret } = endpoint;
    const s = net.connect(pipe);
    sock = s;
    const cn = crypto.randomBytes(32).toString('base64url');
    let sn = null;
    let stage = 'hello'; // 'hello' → 'ready' → 'open'
    let chunks = [];
    let size = 0;
    /** Complete lines not handled yet (D21: they wait behind a `res`). */
    const queue = [];
    let drainScheduled = null;

    const fail = (why) => {
      if (stage !== 'open') {
        failuresLogged += 1;
        // The host may still be starting: say it once, then quietly retry.
        if (failuresLogged === 1) logger.info(`services: not connected yet (${why}); retrying`);
        else logger.debug(`services: connect failed (${why})`);
      }
      s.destroy();
    };
    const handshakeTimer = setTimeout(() => fail('no answer to the handshake'), HANDSHAKE_TIMEOUT_MS);
    handshakeTimer.unref?.();

    s.on('error', (err) => {
      if (stage !== 'open') fail(err.code || err.message);
      else logger.debug(`services: pipe error ${err.message}`);
    });
    s.on('close', () => {
      clearTimeout(handshakeTimer);
      if (drainScheduled) {
        clearImmediate(drainScheduled);
        drainScheduled = null;
      }
      if (sock === s) sock = null;
      const wasOpen = stage === 'open';
      if (wasOpen) {
        // Replies that arrived before the close still settle their calls (in order, with their events).
        while (queue.length) handleLine(queue.shift());
      }
      queue.length = 0;
      stage = 'closed';
      if (wasOpen) {
        connected = false;
        since = null;
        hostFeatures = new Set();
        hostPty = null;
        doorStatus = null;
        stopBufferedWatches();
        connGen += 1;
        for (const [, entry] of [...pending]) entry.done(noSvc());
        pending.clear();
        tapCall('disconnected');
        // dispose() already reported the change (and nothing reconnects after it).
        if (!disposed) {
          logger.warn('services: the services pipe closed; reconnecting');
          changed();
        }
      }
      scheduleReconnect();
    });
    s.on('connect', () => {
      s.write(`${JSON.stringify({ op: 'hello', nonce: cn })}\n`);
    });
    s.on('data', (chunk) => {
      let start = 0;
      while (start <= chunk.length && !s.destroyed) {
        const nl = chunk.indexOf(0x0a, start);
        const cap = stage === 'open' ? SVC_MAX_LINE : SVC_PREAUTH_MAX_LINE;
        const part = chunk.subarray(start, nl === -1 ? chunk.length : nl);
        size += part.length;
        if (size > cap) {
          logger.warn(`services: a line from the host exceeded ${cap} bytes; reconnecting`);
          s.destroy();
          return;
        }
        if (nl === -1) {
          if (part.length) chunks.push(part);
          break;
        }
        const line = chunks.length ? Buffer.concat([...chunks, part]).toString('utf8') : part.toString('utf8');
        chunks = [];
        size = 0;
        start = nl + 1;
        if (!line.trim()) continue;
        if (stage === 'open') queue.push(line);
        else {
          // The handshake is strictly one line at a time; the cap of the next line depends on it.
          handleLine(line);
        }
      }
      // While a drain is scheduled, only the drain handles lines: a later chunk must not overtake.
      if (!drainScheduled) drain();
    });

    /** Handle queued lines in order; after a `res`, continue in a later macrotask (D21). */
    function drain() {
      drainScheduled = null;
      while (queue.length && !s.destroyed) {
        const wasRes = handleLine(queue.shift());
        if (wasRes && queue.length) {
          drainScheduled = setImmediate(drain);
          return;
        }
      }
    }

    /** One line from the host; true when it was a `res` (the caller defers what follows). */
    function handleLine(line) {
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        if (stage === 'open') logger.warn('services: invalid JSON from the host; reconnecting');
        fail('invalid JSON');
        return false;
      }
      if (!msg || typeof msg !== 'object') {
        fail('not an object');
        return false;
      }
      if (stage === 'hello') {
        if (msg.t !== 'hello' || typeof msg.nonce !== 'string' || !NONCE_RE.test(msg.nonce)) {
          fail('bad hello');
          return false;
        }
        if (!proofEquals(svcProof(secret, cn, msg.nonce), msg.proof)) {
          // Whatever owns this pipe does not know the secret the host gave us: not our host.
          stopped = true;
          clearTimeout(handshakeTimer);
          logger.error('services: wrong proof (not retried)');
          s.destroy();
          return false;
        }
        sn = msg.nonce;
        hostPid = Number.isSafeInteger(msg.pid) && msg.pid > 0 ? msg.pid : null;
        stage = 'ready';
        s.write(`${JSON.stringify({ op: 'auth', proof: svcClientProof(secret, cn, sn) })}\n`);
        return false;
      }
      if (stage === 'ready') {
        if (msg.t !== 'ready') {
          fail('refused');
          return false;
        }
        clearTimeout(handshakeTimer);
        stage = 'open';
        onReady(msg);
        return false;
      }
      if (stage === 'open') return onMessage(msg);
      return false;
    }

    function onReady(msg) {
      connected = true;
      since = Date.now();
      reconnectDelay = RECONNECT_MIN_MS;
      failuresLogged = 0;
      connGen += 1;
      netSendWarned = false;
      hostFeatures = dynamicFeatures(msg.features);
      hostPty = ptyInfoOf(msg.pty);
      logger.info(`services: connected (protocol ${msg.protocol ?? '?'}${hostFeatures.size ? `, ${[...hostFeatures].join(', ')}` : ''})`);
      // The door (M6): decide what to delegate before anything else is sent (a `sync.net` of an engine that
      // delegates the relay would overwrite the door's sync state in the services).
      const offer = doorOfferOf(msg);
      if (offer.length) logger.info(`services: the host is the door (offers ${offer.join(', ')})`);
      decideDelegate(offer);
      sendEngine();
      // Upload/Get: what the engine knows about the relay's sync API, after every ready (not while delegated).
      if (hostSync() && !relayDelegated()) sendSyncNet(syncNet ? syncNet.state() : null);
      changed();
      tapCall('connected');
    }
  }

  // ---- the door (M6, PROTOCOL.md §10.19) -----------------------------------------------------------

  /** Settle the delegation: at the first ready from the offer, later only shrinking to what is offered. */
  function decideDelegate(offer) {
    const before = delegate.join(',');
    if (!decided) {
      delegate = delegable.filter((p) => offer.includes(p) && !fallback.includes(p));
      decided = true;
      for (const w of decidedWaiters.splice(0)) w(delegate.slice());
    } else {
      delegate = delegate.filter((p) => offer.includes(p));
    }
    notifyDelegate(before);
  }

  /** onDelegate() after a decision (always the first time) or a change. */
  function notifyDelegate(before) {
    const after = delegate.join(',');
    if (before !== after || !decidedNotified) {
      decidedNotified = true;
      if (after) logger.info(`services: the host runs ${after} for this engine`);
      else if (before) logger.warn(`services: the host no longer runs ${before}; this engine takes it over`);
      try {
        onDelegate?.(delegate.slice());
      } catch (err) {
        logger.warn(`services: delegation handler failed: ${err.message}`);
      }
    }
  }

  /** The `engine` op: identity, and (M6) where the engine listens and what it delegates. */
  function sendEngine() {
    const out = { op: 'engine', machineId: machineId ?? null, hostname: String(hostname || ''), version: String(version || '') };
    if (engineInfo) Object.assign(out, engineInfo);
    out.delegate = delegate.slice();
    send(out);
    if (relayDelegated()) send({ op: 'relay.tags', tags: pairTags.slice() });
  }

  /** `{t:"relay"|"door"|"log"}` from the door. */
  function onDoorLine(msg) {
    if (msg.t === 'door') doorStatus = msg;
    const fn = doorHandlers[msg.t];
    if (typeof fn !== 'function') return;
    try {
      fn(msg);
    } catch (err) {
      logger.warn(`services: door ${msg.t} handler failed: ${err.message}`);
    }
  }

  /** A door call (relay.*, syncnet.*, helper namespaces): no per-client cap, the door's own timeouts. */
  function callDoor(m, p, client) {
    if (!connected) return Promise.reject(noSvc());
    const timeoutMs = doorTimeoutFor(m, p);
    const id = nextId++;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        pending.delete(id);
        done(svcError(`services timeout: ${m}`, 'E_TIMEOUT'));
      }, timeoutMs);
      timer.unref?.();
      function done(err, r) {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        if (err) reject(err);
        else resolve(r);
      }
      pending.set(id, { done });
      const params = p !== null && typeof p === 'object' && !Array.isArray(p) ? p : {};
      if (!send({ id, op: 'call', m, p: params, client: clientInfo(client) })) {
        pending.delete(id);
        done(noSvc());
      }
    });
  }

  /** `bufferedAmount` of a socket (0 when it cannot say). */
  function bufferedOf(client) {
    try {
      return Number(client.bufferedAmount) || 0;
    } catch {
      return 0;
    }
  }

  function clientOpen(client) {
    try {
      return typeof client.isOpen !== 'function' || client.isOpen();
    } catch {
      return false;
    }
  }

  /** Stop watching `client` (its `{high:false}` is sent only when `report` and it is still open). */
  function stopBufferedWatch(client, report) {
    const timer = backedUp.get(client);
    if (timer === undefined) return;
    clearInterval(timer);
    backedUp.delete(client);
    if (report) send({ op: 'client.buffered', client: { id: client.id }, high: false });
  }

  function stopBufferedWatches() {
    for (const c of [...backedUp.keys()]) stopBufferedWatch(c, false);
  }

  /**
   * §5.5: after a frame went to `client`, report the edge when its socket buffer crossed 4 MiB, then poll
   * every 50 ms until it drains and report that edge. The door treats a client without reports as not backed up.
   */
  function checkBuffered(client) {
    if (backedUp.has(client) || bufferedOf(client) <= DOOR_BUFFERED_HIGH) return;
    if (!send({ op: 'client.buffered', client: { id: client.id }, high: true })) return;
    const timer = setInterval(() => {
      if (!clientOpen(client)) {
        // The socket closed: the host learns that from client.closed, no low edge needed.
        stopBufferedWatch(client, false);
        return;
      }
      if (bufferedOf(client) <= DOOR_BUFFERED_HIGH) stopBufferedWatch(client, true);
    }, DOOR_BUFFERED_POLL_MS);
    timer.unref?.();
    backedUp.set(client, timer);
  }

  /** `{t:"bin", to, b64}`: one binary frame (screen) for those sockets, sent uncompressed (§5.5, §10.19). */
  function onBin(msg) {
    if (!Array.isArray(msg.to) || typeof msg.b64 !== 'string' || !msg.b64) return;
    const to = new Set(msg.to.filter((x) => typeof x === 'string' && x));
    if (!to.size) return;
    let buf = null;
    for (const c of registry.clients()) {
      if (!to.has(c.id) || typeof c.sendBinary !== 'function') continue;
      buf ??= Buffer.from(msg.b64, 'base64');
      try {
        c.sendBinary(buf);
      } catch (err) {
        logger.debug(`services: a frame for ${c.id} was not sent: ${err.message}`);
        continue;
      }
      checkBuffered(c);
    }
  }

  // ---- Upload/Get transport (feature sync) ---------------------------------------------------------

  /** `{op:"sync.net"}` from syncNet.state() (null: no transport in this engine). Never the secret or the url. */
  function sendSyncNet(s) {
    const lim = s && s.limits && typeof s.limits === 'object' ? s.limits : DEFAULT_LIMITS;
    return send({
      op: 'sync.net',
      state: typeof s?.state === 'string' ? s.state : 'none',
      dev: typeof s?.dev === 'string' ? s.dev : '',
      epoch: typeof s?.epoch === 'string' ? s.epoch : '',
      limits: { obj: lim.obj, log: lim.log, have: lim.have, records: lim.records, objs: lim.objs },
      push: !!s?.push,
    });
  }

  /** `{t:"net", id, req}`: an HTTPS request to the relay for the host; answered `{op:"net.res", id, …}`. */
  function onNet(msg) {
    if (!Number.isSafeInteger(msg.id)) return;
    const id = msg.id;
    const gen = connGen;
    const answer = (r) => {
      // The link this request came on is gone: its waiter in the host already failed.
      if (gen !== connGen) return;
      if (!send({ op: 'net.res', id, ...r }) && !netSendWarned) {
        netSendWarned = true;
        logger.warn('services: could not send a relay answer to the host');
      }
    };
    if (!syncNet) {
      answer({ status: 0, e: 'sync is not available in this engine' });
      return;
    }
    Promise.resolve()
      .then(() => syncNet.request(msg.req))
      .then(
        (r) => answer(r && typeof r === 'object' && Number.isInteger(r.status) ? r : { status: 0, e: 'no answer' }),
        (err) => answer({ status: 0, e: String(err?.message || err || 'failed').slice(0, 300) }),
      );
  }

  /** `{t:"features"}`: the host's features changed (e.g. its terminal host became termpocket-ptyd). */
  function onFeatures(msg) {
    const next = dynamicFeatures(msg.features);
    const hadSync = hostSync();
    const same = next.size === hostFeatures.size && [...next].every((f) => hostFeatures.has(f));
    hostFeatures = next;
    if (msg.pty !== undefined) hostPty = ptyInfoOf(msg.pty);
    if (same) return;
    logger.info(`services: features now ${[...SVC_FEATURES, ...next].join(', ')}`);
    if (!hadSync && hostSync() && !relayDelegated()) sendSyncNet(syncNet ? syncNet.state() : null);
    changed();
  }

  /** A message on an open connection; true for a `res`. */
  function onMessage(msg) {
    if (msg.t === 'relay' || msg.t === 'door' || msg.t === 'log') {
      onDoorLine(msg);
      return false;
    }
    if (msg.t === 'bin') {
      onBin(msg);
      return false;
    }
    if (msg.t === 'net') {
      onNet(msg);
      return false;
    }
    if (msg.t === 'res') {
      const entry = pending.get(msg.id);
      if (!entry) return true;
      pending.delete(msg.id);
      if (msg.ok) entry.done(null, msg.r === undefined ? null : msg.r);
      else entry.done(svcError(typeof msg.e === 'string' && msg.e ? msg.e : 'services request failed', msg.code, msg.data));
      return true;
    }
    if (msg.t === 'features') {
      onFeatures(msg);
      return false;
    }
    if (msg.t === 'evt' && typeof msg.ev === 'string' && msg.ev) {
      const p = msg.p === undefined ? {} : msg.p;
      if (Array.isArray(msg.to)) {
        const to = new Set(msg.to.filter((x) => typeof x === 'string'));
        if (!to.size) return false;
        let text = null;
        for (const c of registry.clients()) {
          if (!to.has(c.id)) continue;
          text ??= JSON.stringify({ t: 'evt', ev: msg.ev, p });
          c.sendText(text);
        }
        for (const id of to) if (id.startsWith(PSEUDO_PREFIX)) tapCall('pseudo', id, msg.ev, p);
      } else {
        // The facade first (its cache answers the next pty.list), then every phone.
        tapCall('event', msg.ev, p);
        registry.broadcast(msg.ev, p);
      }
    }
    return false;
  }

  // ---- calls ------------------------------------------------------------------------------------

  /**
   * Forward `m` to the services for `client`; resolves `r`, rejects Error(e) with code/data.
   * `opts`: a timeout in ms, or `{timeoutMs?, exempt?}` (`exempt` defaults to SVC_EXEMPT.has(m)).
   */
  function call(m, p, client, opts) {
    if (!connected) return Promise.reject(noSvc());
    const { timeoutMs, exempt } = callOptions(m, opts);
    const owner = client ?? internalClient;
    const key = exempt ? 'svcExemptInflight' : 'svcInflight';
    const cap = exempt ? SVC_MAX_EXEMPT_INFLIGHT : SVC_MAX_INFLIGHT;
    const inflight = owner[key] ?? 0;
    if (inflight >= cap) return Promise.reject(svcError('too many requests', 'E_BUSY'));
    owner[key] = inflight + 1;
    const id = nextId++;
    return new Promise((resolve, reject) => {
      let settled = false;
      const timer = setTimeout(() => {
        pending.delete(id);
        done(svcError(`services timeout: ${m}`, 'E_TIMEOUT'));
      }, timeoutMs);
      timer.unref?.();
      function done(err, r) {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        owner[key] = Math.max(0, (owner[key] ?? 1) - 1);
        if (err) reject(err);
        else resolve(r);
      }
      pending.set(id, { done });
      const params = p !== null && typeof p === 'object' && !Array.isArray(p) ? p : {};
      if (!send({ id, op: 'call', m, p: params, client: clientInfo(client) })) {
        pending.delete(id);
        done(noSvc());
      }
    });
  }

  return {
    /** Nothing is listed: every forwarded method goes through forward() (the terminals facade lists its own). */
    methods: {},

    features() {
      if (!connected) return [];
      return [...SVC_FEATURES, ...SVC_DYNAMIC.filter((f) => hostFeatures.has(f))];
    },

    /** What the host said about its terminal host (`{mode, pid, version, startedAt}`), or null. */
    ptyInfo() {
      return connected && hostPty ? { ...hostPty } : null;
    },

    call,

    /** Send one notification line (`{op:…}`) to the host; false while disconnected. */
    send(obj) {
      if (!obj || typeof obj !== 'object' || typeof obj.op !== 'string' || obj.op === 'call') return false;
      return send(obj);
    },

    /**
     * The terminals facade's taps: `event(ev, p)` for every broadcast event (before the phones get it),
     * `pseudo(clientId, ev, p)` for events addressed to a `vs:<windowId>` pseudo client, and `connected()` /
     * `disconnected()` after every ready / close.
     */
    setPtyTap(t) {
      tap = t && typeof t === 'object' ? t : null;
      if (tap && connected) tapCall('connected');
    },

    /** syncNet's state changed (index.js wires syncNet.onState here): tell a host that has `sync`. */
    syncState(s) {
      if (!connected || !hostSync() || relayDelegated()) return false;
      return sendSyncNet(s && typeof s === 'object' ? s : syncNet ? syncNet.state() : null);
    },

    /**
     * The relay pushed `{t:"sync"}` (or its hello carried `sync`): the host fetches. `msg` as relayClient's
     * onSync passes it: `{seq, tags, epoch?}` or `{reset:true, epoch}`.
     */
    pushSync(msg) {
      if (!connected || !hostSync() || relayDelegated() || !msg || typeof msg !== 'object') return false;
      if (msg.reset === true) return send({ op: 'sync.push', reset: true, epoch: msg.epoch });
      const out = { op: 'sync.push', seq: msg.seq, tags: Array.isArray(msg.tags) ? msg.tags : null };
      if (typeof msg.epoch === 'string') out.epoch = msg.epoch;
      return send(out);
    },

    // ---- the door (M6) -------------------------------------------------------------------------

    /** The relay transport this engine runs itself (not while `relay` is delegated); reported at once. */
    setSyncNet(sn) {
      syncNet = sn && typeof sn === 'object' ? sn : null;
      if (connected && hostSync() && !relayDelegated()) sendSyncNet(syncNet ? syncNet.state() : null);
    },

    /** Where the engine listens: `{port, host, pid}` (sent in the `engine` op, now and after every ready). */
    setEngineInfo(info) {
      engineInfo = {
        port: Number.isInteger(info?.port) ? info.port : null,
        host: typeof info?.host === 'string' ? info.host : null,
        pid: Number.isInteger(info?.pid) ? info.pid : process.pid,
      };
      if (connected) sendEngine();
    },

    /** The relay rendezvous tags of the live pairing codes (≤ 3); sent to the door while `relay` is delegated. */
    setPairTags(tags) {
      pairTags = Array.isArray(tags) ? tags.filter((t) => typeof t === 'string').slice(0, 3) : [];
      if (connected && relayDelegated()) send({ op: 'relay.tags', tags: pairTags.slice() });
    },

    /** Settle the delegation now (no host answered in time, or no services pipe): `parts` (usually []). */
    lockDelegate(parts = []) {
      if (decided) return delegate.slice();
      const before = delegate.join(',');
      delegate = delegable.filter((p) => Array.isArray(parts) && parts.includes(p) && !fallback.includes(p));
      decided = true;
      for (const w of decidedWaiters.splice(0)) w(delegate.slice());
      notifyDelegate(before);
      return delegate.slice();
    },

    /** Resolves with the delegated parts once decided (the first ready), or null after `timeoutMs`. */
    whenDecided(timeoutMs = 10_000) {
      if (decided) return Promise.resolve(delegate.slice());
      return new Promise((resolve) => {
        const t = setTimeout(() => {
          const i = decidedWaiters.indexOf(waiter);
          if (i !== -1) decidedWaiters.splice(i, 1);
          resolve(null);
        }, timeoutMs);
        t.unref?.();
        const waiter = (parts) => {
          clearTimeout(t);
          resolve(parts);
        };
        decidedWaiters.push(waiter);
      });
    },

    /** The door parts delegated to the host. */
    delegated() {
      return delegate.slice();
    },

    /** The door's last `{"t":"door"}` line (`relay`, `helper`, `screen`, `streaming`), or null. */
    doorStatus() {
      return doorStatus;
    },

    /** Has start() been given an endpoint? */
    isStarted() {
      return !!endpoint;
    },

    callDoor,

    /** The handler for a forwarded method (`fn(p, client)`), or null. */
    forward(m) {
      if (typeof m !== 'string' || SVC_LOCAL.has(m)) return null;
      const dot = m.indexOf('.');
      if (dot <= 0 || dot === m.length - 1 || !SVC_NS.has(m.slice(0, dot))) return null;
      return (p, client) => call(m, p, client);
    },

    /** Connect to the host's services pipe. The first call wins; later ones are ignored. */
    start({ pipe, secret } = {}) {
      if (endpoint || disposed) return false;
      if (typeof pipe !== 'string' || !pipe || typeof secret !== 'string' || !secret) return false;
      endpoint = { pipe, secret };
      connect();
      return true;
    },

    /** fn() runs on every connect / disconnect / features change (index.js broadcasts features.changed). */
    setOnChange(fn) {
      onChange = typeof fn === 'function' ? fn : null;
    },

    /** A phone socket (or a VS Code pseudo client) went away: the host drops its rooms and attachments. */
    onClientClose(client) {
      if (client) stopBufferedWatch(client, false);
      if (client && typeof client.id === 'string' && client.id) send({ op: 'client.closed', client: { id: client.id } });
    },

    /** The pid the host's hello named (the desktop app, or tp-svc / tp-door in tests), or null. */
    hostPid() {
      return hostPid;
    },

    /** Local monitor (/status). */
    monitorStatus() {
      return { svc: { connected, pending: pending.size, since } };
    },

    /** Connected to the services right now? */
    get connected() {
      return connected;
    },

    dispose() {
      disposed = true;
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
      const wasConnected = connected;
      connected = false;
      hostFeatures = new Set();
      hostPty = null;
      stopBufferedWatches();
      connGen += 1;
      since = null;
      for (const [, entry] of [...pending]) entry.done(noSvc());
      pending.clear();
      sock?.destroy();
      sock = null;
      if (wasConnected) changed();
    },
  };
}
