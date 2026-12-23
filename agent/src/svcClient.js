// File services forwarder (PROTOCOL.md §10.5–10.12): the engine's client of the desktop host's services
// pipe. The host (TermPocket.exe, crates/tp-services) runs workspaces, files, git, state and unsaved
// buffers; the engine only forwards `workspace.* fs.* git.* state.* buffer.*` from phone sockets to it,
// routes the events it sends back (`to:[clientId]` → only those sockets), and adds `ws` to `pty.*`.
//
// The host hands the pipe name and a per-start secret to the engine as one JSON line on stdin (index.js);
// they are never in the environment or on disk. Wire format: JSON lines.
//
//   engine → host  {"op":"hello","nonce":cn}
//   host → engine  {"t":"hello","nonce":sn,"proof":HMAC(secret,"termpocket-svc\n"+cn+"\n"+sn),"protocol":1,"pid"}
//   engine → host  {"op":"auth","proof":HMAC(secret,"termpocket-svcclient\n"+sn+"\n"+cn)}
//   host → engine  {"t":"ready","protocol":1,"version","features","ptyWs":{"p3":{"ws","createdAt"}}}
//   engine → host  {"id","op":"call","m","p","client":{id,via,name,device,local,deviceId}}
//                  {"op":"engine"|"client.closed"|"pty.link"|"pty.unlink"|"pty.live"|"pty.attention",…}
//   host → engine  {"t":"res","id","ok","r"|"e","code"?,"data"?} · {"t":"evt","ev","p","to"?:[clientId]}
//
// The engine checks the host's proof first (an impostor on the pipe learns nothing); a wrong proof stops
// the forwarder for good. Otherwise it reconnects with a 1 s → 10 s backoff.

import crypto from 'node:crypto';
import net from 'node:net';
import path from 'node:path';
import { handshakeProof } from './server.js';
import { proofEquals } from './ptyhost.js';

/** Namespaces forwarded to the services. */
export const SVC_NS = new Set(['workspace', 'fs', 'git', 'state', 'buffer']);
/** Features the auth result adds while the services pipe is connected. */
export const SVC_FEATURES = ['fs', 'git', 'workspace', 'state', 'buffer'];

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
export const SVC_CALL_TIMEOUT_MS = 30_000;
/** git.* calls: the clients wait up to 65 s for stage/unstage/discard, so the engine waits longer. */
export const SVC_GIT_TIMEOUT_MS = 70_000;

const HANDSHAKE_TIMEOUT_MS = 10_000;
const RECONNECT_MIN_MS = 1000;
const RECONNECT_MAX_MS = 10_000;
const NONCE_RE = /^[A-Za-z0-9_-]{22,128}$/;
const quiet = { info() {}, warn() {}, error() {}, debug() {} };

/** An Error that rpc.js sends with its code (and data): `{t:'res', ok:false, e, code, data?}`. */
export function svcError(message, code, data) {
  const err = new Error(message);
  if (typeof code === 'string' && code) err.code = code;
  if (code && data !== undefined) err.data = data;
  return err;
}

const noSvc = () => svcError('file services are starting; try again in a moment', 'E_NOSVC');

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

/** At most this many ids in one `pty.attention` notification. */
const MAX_ATTENTION_IDS = 1000;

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
  };
}

/** Sorted ids of the sessions whose `attention` flag is set (≤ 1000). */
function attentionIds(sessions) {
  const ids = [];
  for (const s of Array.isArray(sessions) ? sessions : []) {
    if (s && s.attention === true && typeof s.id === 'string') ids.push(s.id);
  }
  return ids.sort().slice(0, MAX_ATTENTION_IDS);
}

/**
 * @param {object} opts
 * @param {object} [opts.log]
 * @param {object} opts.registry   phone registry (events; its `broadcast` is wrapped for `pty.changed`/`pty.exit`)
 * @param {object} [opts.pty]      pty manager (createPtyManager): `pty.*` gains `ws`, `pty.assign` is added
 * @param {string} [opts.hostname] this PC's name (the device name of local clients)
 * @param {string|null} [opts.machineId]
 * @param {string} [opts.version]
 */
export function createSvcForwarder({ log, registry, pty, hostname = '', machineId = null, version = '' } = {}) {
  const logger = log ?? quiet;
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
  /** id → {resolve, reject, timer, done} of forwarded calls on the current connection */
  const pending = new Map();
  /** pty session id → {ws, createdAt}: which workspace a terminal belongs to (persisted by the host) */
  const ptyWs = new Map();
  /** Inflight counter for calls made without a phone client. */
  const internalClient = { id: '', via: 'direct', clientName: 'engine', device: '', local: true };
  /** The last `pty.attention` set the host was told (joined ids), null = not sent on this connection. */
  let attentionSent = null;

  /** Tell the host which terminals rang the bell (the complete set) when it changed, or always (`force`). */
  function sendAttention(sessions, force = false) {
    const ids = attentionIds(sessions);
    const key = ids.join('\n');
    if (!force && key === attentionSent) return;
    if (send({ op: 'pty.attention', ids })) attentionSent = key;
  }

  const changed = () => {
    try {
      onChange?.();
    } catch (err) {
      logger.warn(`services: change handler failed: ${err.message}`);
    }
  };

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
      if (sock === s) sock = null;
      const wasOpen = stage === 'open';
      stage = 'closed';
      if (wasOpen) {
        connected = false;
        since = null;
        attentionSent = null;
        for (const [, entry] of [...pending]) entry.done(noSvc());
        pending.clear();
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
          return;
        }
        const line = chunks.length ? Buffer.concat([...chunks, part]).toString('utf8') : part.toString('utf8');
        chunks = [];
        size = 0;
        start = nl + 1;
        if (line.trim()) onLine(line);
      }
    });

    function onLine(line) {
      let msg;
      try {
        msg = JSON.parse(line);
      } catch {
        if (stage === 'open') logger.warn('services: invalid JSON from the host; reconnecting');
        fail('invalid JSON');
        return;
      }
      if (!msg || typeof msg !== 'object') return fail('not an object');
      if (stage === 'hello') {
        if (msg.t !== 'hello' || typeof msg.nonce !== 'string' || !NONCE_RE.test(msg.nonce)) return fail('bad hello');
        if (!proofEquals(svcProof(secret, cn, msg.nonce), msg.proof)) {
          // Whatever owns this pipe does not know the secret the host gave us: not our host.
          stopped = true;
          clearTimeout(handshakeTimer);
          logger.error('services: wrong proof (not retried)');
          s.destroy();
          return;
        }
        sn = msg.nonce;
        stage = 'ready';
        s.write(`${JSON.stringify({ op: 'auth', proof: svcClientProof(secret, cn, sn) })}\n`);
        return;
      }
      if (stage === 'ready') {
        if (msg.t !== 'ready') return fail('refused');
        clearTimeout(handshakeTimer);
        stage = 'open';
        onReady(msg);
        return;
      }
      if (stage === 'open') onMessage(msg);
    }

    function onReady(msg) {
      connected = true;
      since = Date.now();
      reconnectDelay = RECONNECT_MIN_MS;
      failuresLogged = 0;
      ptyWs.clear();
      const links = msg.ptyWs && typeof msg.ptyWs === 'object' && !Array.isArray(msg.ptyWs) ? msg.ptyWs : {};
      for (const [id, e] of Object.entries(links)) {
        if (e && typeof e.ws === 'string' && e.ws && Number.isFinite(e.createdAt)) ptyWs.set(id, { ws: e.ws, createdAt: e.createdAt });
      }
      logger.info(`services: connected (protocol ${msg.protocol ?? '?'}, ${ptyWs.size} linked terminal(s))`);
      send({ op: 'engine', machineId: machineId ?? null, hostname: String(hostname || ''), version: String(version || '') });
      changed();
      // Once the terminal list is known: which links are still live (terminals that ended while no
      // engine was connected, or before a reboot, are dropped by the host).
      Promise.resolve(pty?.ready)
        .catch(() => {})
        .then(() => {
          if (sock !== s || !connected || !pty || typeof pty.list !== 'function') return;
          const sessions = pty.list();
          send({ op: 'pty.live', sessions: sessions.filter((x) => !x.exited).map(({ id, createdAt }) => ({ id, createdAt })) });
          // After every ready: the host keeps the attention set in memory only.
          sendAttention(sessions, true);
          const byId = new Map(sessions.map((x) => [x.id, x]));
          for (const [id, e] of [...ptyWs]) {
            const x = byId.get(id);
            if (!x || x.createdAt !== e.createdAt) ptyWs.delete(id);
          }
        });
    }
  }

  function onMessage(msg) {
    if (msg.t === 'res') {
      const entry = pending.get(msg.id);
      if (!entry) return;
      pending.delete(msg.id);
      if (msg.ok) entry.done(null, msg.r === undefined ? null : msg.r);
      else entry.done(svcError(typeof msg.e === 'string' && msg.e ? msg.e : 'services request failed', msg.code, msg.data));
      return;
    }
    if (msg.t === 'evt' && typeof msg.ev === 'string' && msg.ev) {
      const p = msg.p === undefined ? {} : msg.p;
      if (Array.isArray(msg.to)) {
        const to = new Set(msg.to.filter((x) => typeof x === 'string'));
        if (!to.size) return;
        const text = JSON.stringify({ t: 'evt', ev: msg.ev, p });
        for (const c of registry.clients()) if (to.has(c.id)) c.sendText(text);
      } else {
        broadcast0(msg.ev, p);
      }
    }
  }

  // ---- calls ------------------------------------------------------------------------------------

  /** Forward `m` to the services for `client`; resolves `r`, rejects Error(e) with code/data. */
  function call(m, p, client, timeoutMs = m.startsWith('git.') ? SVC_GIT_TIMEOUT_MS : SVC_CALL_TIMEOUT_MS) {
    if (!connected) return Promise.reject(noSvc());
    const owner = client ?? internalClient;
    const inflight = owner.svcInflight ?? 0;
    if (inflight >= SVC_MAX_INFLIGHT) return Promise.reject(svcError('too many requests', 'E_BUSY'));
    owner.svcInflight = inflight + 1;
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
        owner.svcInflight = Math.max(0, (owner.svcInflight ?? 1) - 1);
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

  // ---- pty integration (before createAgentServer copies the methods) ---------------------------

  /** A session as the clients see it: with the workspace it belongs to (`ws`, or null). */
  function deco(s) {
    if (!s || typeof s !== 'object') return s;
    const e = ptyWs.get(s.id);
    return { ...s, ws: e && e.createdAt === s.createdAt ? e.ws : null };
  }

  function link(s, ws) {
    ptyWs.set(s.id, { ws, createdAt: s.createdAt });
    // The host's links count running terminals (Recent's `terminals.live`; pty.exit unlinks there): an
    // exited one (moved after it ended, or one that ended before create() returned) stays a local link.
    if (!s.exited) send({ op: 'pty.link', id: s.id, ws, createdAt: s.createdAt });
  }

  function unlink(id) {
    ptyWs.delete(id);
    send({ op: 'pty.unlink', id });
  }

  /** `{ws, roots}` of a workspace (E_NOWS when the services do not know it). */
  async function resolveWs(ws, client) {
    const r = await call('workspace.resolve', { ws }, client);
    const root = r && Array.isArray(r.roots) && typeof r.roots[0] === 'string' && r.roots[0] ? r.roots[0] : null;
    if (!root) throw svcError(`unknown workspace ${ws}: open the folder again`, 'E_NOWS');
    return root;
  }

  const broadcast0 = registry.broadcast.bind(registry);
  registry.broadcast = (ev, p) => {
    if (ev === 'pty.changed' && p && Array.isArray(p.sessions)) {
      const ids = new Set(p.sessions.map((x) => x?.id));
      // A terminal that left the list (killed, pruned) loses its link.
      for (const id of [...ptyWs.keys()]) if (!ids.has(id)) ptyWs.delete(id);
      if (connected) sendAttention(p.sessions);
      return broadcast0(ev, { ...p, sessions: p.sessions.map(deco) });
    }
    if (ev === 'pty.exit' && p && typeof p.id === 'string') {
      // Recent's `terminals.live` counts running terminals; the local link stays until the session
      // leaves the list, so an exited terminal stays in its folder's panel.
      send({ op: 'pty.unlink', id: p.id });
    }
    return broadcast0(ev, p);
  };

  const methods = {};
  if (pty && pty.methods) {
    const create0 = pty.methods['pty.create'];
    const list0 = pty.methods['pty.list'];
    const attach0 = pty.methods['pty.attach'];

    if (typeof create0 === 'function') {
      pty.methods['pty.create'] = async (p = {}, client) => {
        const ws = p.ws;
        if (ws !== undefined && ws !== null && typeof ws !== 'string') throw svcError('missing or invalid parameter: ws', 'E_BADPARAM');
        if (!ws) {
          const { ws: _none, ...plain } = p;
          return deco(await create0(plain, client));
        }
        const root = await resolveWs(ws, client);
        const given = typeof p.cwd === 'string' ? p.cwd.trim() : '';
        // A relative cwd is the folder's, never the agent's (pty.js would resolve it against its own cwd).
        const cwd = !given ? root : path.isAbsolute(given) ? given : path.resolve(root, given);
        const { ws: _ws, ...rest } = p;
        // create0 would wait for the pid first, and the pty.changed that create() schedules would go out
        // without `ws`: link right after create() resolves, before that setImmediate broadcast.
        const s = await pty.create({ ...rest, cwd });
        link(s, ws);
        if (s.mirror) pty.openMirror(s);
        await pty.waitForPid(s);
        return deco(pty.toJson(s));
      };
    }
    if (typeof list0 === 'function') {
      pty.methods['pty.list'] = async (p = {}, client) => {
        const all = (await list0(p, client)).map(deco);
        return typeof p?.ws === 'string' && p.ws ? all.filter((s) => s.ws === p.ws) : all;
      };
    }
    if (typeof attach0 === 'function') {
      pty.methods['pty.attach'] = async (p, client) => {
        const r = await attach0(p, client);
        return r && typeof r === 'object' && r.session ? { ...r, session: deco(r.session) } : r;
      };
    }

    /** pty.assign {id, ws|null}: move a terminal into a workspace ("Move to this Folder"), or out of it. */
    methods['pty.assign'] = async (p = {}, client) => {
      await pty.ready;
      const s = pty.get(String(p.id));
      if (!s) throw new Error(`unknown terminal: ${p.id}`);
      const ws = p.ws;
      if (ws !== null && (typeof ws !== 'string' || !ws)) throw svcError('missing or invalid parameter: ws', 'E_BADPARAM');
      if (!connected) throw noSvc();
      if (ws === null) unlink(s.id);
      else {
        await resolveWs(ws, client);
        // It may have been removed while the services answered.
        if (pty.get(s.id) !== s) throw new Error(`unknown terminal: ${p.id}`);
        link(s, ws);
      }
      pty.emitChanged();
      return deco(pty.toJson(s));
    };
  }

  return {
    methods,

    features() {
      return connected ? [...SVC_FEATURES] : [];
    },

    /** The handler for a forwarded method (`fn(p, client)`), or null. */
    forward(m) {
      if (typeof m !== 'string') return null;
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

    /** fn() runs on every connect / disconnect (index.js broadcasts features.changed). */
    setOnChange(fn) {
      onChange = typeof fn === 'function' ? fn : null;
    },

    /** A phone socket closed: the host drops it from every workspace room. */
    onClientClose(client) {
      if (client && typeof client.id === 'string') send({ op: 'client.closed', client: { id: client.id } });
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
      since = null;
      for (const [, entry] of [...pending]) entry.done(noSvc());
      pending.clear();
      sock?.destroy();
      sock = null;
      if (wasConnected) changed();
    },
  };
}
