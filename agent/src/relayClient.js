// Relay client ("bridge"): keeps an outbound connection to an optional, self-hosted TermPocket relay
// (relay/server.js on your own server, e.g. wss://pc.example.com) so phones/laptops can reach this PC without any
// inbound port. For every client that connects to the relay, it opens a data socket to the relay and a
// local /ws socket to this agent, and splices them. The agent's own token auth still applies end to end.
//
// Enabled when <configDir>/relay.json exists:
//   { "url": "wss://pc.example.com", "key": "<RELAY_KEY>" }
//   optional: "default": false (this PC must never become the relay's default machine),
//             "app": true (written by the app's relay.set; the app may remove it again)
// Relay protocol (control socket /agent[?m=<machineId>[&default=0]], JSON text frames, PROTOCOL.md §10.14):
//   relay → PC  {t:"hello", relay, multi, machine, isDefault, sync?} · {t:"state", isDefault}
//               {t:"open", id, ip, origin, ua} · {t:"cancel", id} · {t:"pong", at}
//               relay 1.2 (Upload/Get, PROTOCOL.md §10.16): hello.sync {api:1, epoch, head} (null when sync is off),
//               {t:"sync", seq, tags:[…]|null, dev} after another PC uploaded · {t:"sync", reset:true, epoch}
//   PC → relay  {t:"ping", at} · {t:"pair", tags:[…]} (≤3, replaces this PC's set) · {t:"make-default"}
// Data socket: /agent/data?id=<id>[&m=<machineId>], both with header  Authorization: Bearer <key>.
// A relay older than 1.1 ignores m, default, pair and make-default (one PC per relay).

import fs from 'node:fs';
import path from 'node:path';
import WebSocket from 'ws';

import { writeJsonAtomic } from './config.js';

/** A machine id the relay accepts in `?m=` (the same rule as config.js and relay/server.js). */
export const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;
/** A pairing tag: the first 32 hex characters of sha256("termpocket-pair\n" + code). */
const TAG_RE = /^[0-9a-f]{32}$/;
const MAX_TAGS = 3;
/** A repository tag of Upload/Get (32 hex) and the relay's sync data epoch (16 hex). */
const SYNC_TAG_RE = /^[0-9a-f]{32}$/;
const SYNC_EPOCH_RE = /^[0-9a-f]{16}$/;
const MAX_SYNC_TAGS = 64;

/**
 * A relay 1.2 `{t:"sync"}` control message as onSync receives it, or null when it is not valid:
 * `{reset:true, epoch}` or `{seq, tags: string[]|null, epoch?}` (seq a non-negative safe integer, ≤ 64 tags).
 */
export function parseSyncPush(m) {
  if (!m || typeof m !== 'object') return null;
  if (m.reset === true) return typeof m.epoch === 'string' && SYNC_EPOCH_RE.test(m.epoch) ? { reset: true, epoch: m.epoch } : null;
  if (m.reset !== undefined && m.reset !== false) return null;
  if (!Number.isSafeInteger(m.seq) || m.seq < 0) return null;
  let tags = null;
  if (m.tags !== undefined && m.tags !== null) {
    if (!Array.isArray(m.tags) || m.tags.length > MAX_SYNC_TAGS) return null;
    if (!m.tags.every((t) => typeof t === 'string' && SYNC_TAG_RE.test(t))) return null;
    tags = [...new Set(m.tags)];
  }
  const out = { seq: m.seq, tags };
  if (m.epoch !== undefined) {
    if (typeof m.epoch !== 'string' || !SYNC_EPOCH_RE.test(m.epoch)) return null;
    out.epoch = m.epoch;
  }
  return out;
}

/** hello.sync of a relay 1.2 (`{api:1, epoch, head}`), or null (older relay, sync off, or not valid). */
export function parseHelloSync(v) {
  if (!v || typeof v !== 'object' || v.api !== 1) return null;
  if (typeof v.epoch !== 'string' || !SYNC_EPOCH_RE.test(v.epoch) || !Number.isSafeInteger(v.head) || v.head < 0) return null;
  return { epoch: v.epoch, head: v.head };
}

const HIGH_WATER = 8 * 1024 * 1024;
const LOW_WATER = 1024 * 1024;
const MAX_QUEUED_BYTES = 8 * 1024 * 1024;
const SILENCE_MS = 70_000;
const PING_MS = 25_000;
// /status reports the control socket as not connected once no pong arrived for this long (a silently
// dropped connection is only torn down after SILENCE_MS; the monitor should not show green until then).
const STALE_MS = PING_MS + 20_000;
const BACKOFF_MS = 1000;
const MAX_BACKOFF_MS = 30_000;
/** After close 4000 "replaced" (another PC with the same id, or a relay 1.0 shared by two PCs). */
const REPLACED_RETRY_MS = 30_000;
const REPLACED_ERROR = "another PC with the same machine id took this PC's place on the relay (or the relay is older than 1.1 and another PC uses it)";

const RELAY_FILE = 'relay.json';
const URL_RE = /^wss?:\/\//i;
const MIN_KEY = 32;

/** Normalises and checks a relay url / key; throws with a readable message (prefixed by `where`). */
function checkRelay(url, key, where) {
  const u = String(url ?? '').trim().replace(/\/+$/, '');
  const k = String(key ?? '');
  if (!URL_RE.test(u)) throw new Error(`${where}"url" must start with wss:// (or ws:// for local tests)`);
  if (k.length < MIN_KEY) throw new Error(`${where}"key" missing or shorter than ${MIN_KEY} characters`);
  return { url: u, key: k };
}

/**
 * Reads and validates relay.json; returns null when the relay is not configured (no file).
 * @returns {{url: string, key: string, mayDefault: boolean, app: boolean, file: string}|null}
 *   mayDefault = json.default !== false; app = json.app === true (written by relay.set).
 * @throws on an invalid file.
 */
export function loadRelayConfig(configDir) {
  const file = path.join(configDir, RELAY_FILE);
  let text;
  try { text = fs.readFileSync(file, 'utf8'); } catch { return null; }
  let cfg;
  try { cfg = JSON.parse(text.replace(/^\uFEFF/, '')); } catch (e) { throw new Error(`${file}: invalid JSON (${e.message})`); }
  const { url, key } = checkRelay(cfg?.url, cfg?.key, `${file}: `);
  return { url, key, mayDefault: cfg?.default !== false, app: cfg?.app === true, file };
}

/** Was this relay.json written by the app (`"app": true`)? An unreadable or invalid file counts as hand-made. */
function isAppWritten(file) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, ''))?.app === true;
  } catch {
    return false;
  }
}

/**
 * Writes relay.json (the app's relay.set): validates url (^wss?://) and key (≥32 characters), copies an
 * existing relay.json to relay.json.bak, then writes {url, key, default?: false, app: true} atomically with
 * mode 0600. Returns what loadRelayConfig would now return. A file the app wrote itself does not replace an
 * existing relay.json.bak, so the copy of a hand-made relay.json survives repeated relay.set calls.
 */
export function writeRelayConfig(configDir, { url, key, mayDefault = true } = {}) {
  const checked = checkRelay(url, key, '');
  const file = path.join(configDir, RELAY_FILE);
  fs.mkdirSync(configDir, { recursive: true });
  const bak = `${file}.bak`;
  if (fs.existsSync(file) && !(isAppWritten(file) && fs.existsSync(bak))) {
    fs.copyFileSync(file, bak);
    try { fs.chmodSync(bak, 0o600); } catch { /* not supported everywhere */ }
  }
  const json = { url: checked.url, key: checked.key, ...(mayDefault === false ? { default: false } : {}), app: true };
  writeJsonAtomic(file, json);
  return { url: checked.url, key: checked.key, mayDefault: mayDefault !== false, app: true, file };
}

/**
 * Renames relay.json to relay.json.removed (replacing an older .removed). A missing relay.json is fine.
 * Callers check `app` first (relay.set {url:null}). Returns true when a file was renamed.
 */
export function removeRelayConfig(configDir) {
  const file = path.join(configDir, RELAY_FILE);
  try {
    fs.renameSync(file, `${file}.removed`);
    return true;
  } catch (err) {
    if (err.code === 'ENOENT') return false;
    throw err;
  }
}

/** The relay's https origin for a ws(s):// url (no path, never the key). */
function httpOrigin(url) {
  return new URL(String(url).replace(/^ws/i, 'http')).origin;
}

/**
 * GET <http(s) form of url>/healthz[?m=<machineId>] with a timeout.
 * @returns {Promise<{ok: boolean, version: string|null, multi: boolean, online: boolean|null, lastSeen: number|null}>}
 *   multi is true only for relay 1.1+; online is the machine's state with a machineId (or the relay's
 *   pcOnline), null when the relay does not say.
 * @throws Error(reason) on a network failure, a timeout, an HTTP error or an answer that is not a relay's.
 */
export async function probeRelay(url, { machineId = null, timeoutMs = 5000 } = {}) {
  let base;
  try {
    base = httpOrigin(String(url ?? '').trim());
  } catch {
    throw new Error('not a valid relay address');
  }
  const m = typeof machineId === 'string' && MACHINE_RE.test(machineId) ? machineId : null;
  const target = `${base}/healthz${m ? `?m=${encodeURIComponent(m)}` : ''}`;
  let res;
  try {
    res = await fetch(target, { signal: AbortSignal.timeout(timeoutMs), headers: { Accept: 'application/json' }, redirect: 'error' });
  } catch (err) {
    if (err?.name === 'TimeoutError' || err?.name === 'AbortError') throw new Error(`no answer within ${Math.round(timeoutMs / 1000)} s`);
    const cause = err?.cause;
    throw new Error(cause?.code || cause?.message || err?.message || 'network error');
  }
  if (!res.ok) {
    try { await res.body?.cancel(); } catch { /* ignore */ }
    throw new Error(`HTTP ${res.status}`);
  }
  let body;
  try {
    body = await res.json();
  } catch {
    throw new Error('the answer is not a TermPocket relay\'s (no JSON from /healthz)');
  }
  if (!body || typeof body !== 'object' || typeof body.relay !== 'string') throw new Error('the answer is not a TermPocket relay\'s');
  const online = typeof body.online === 'boolean' ? body.online : typeof body.pcOnline === 'boolean' ? body.pcOnline : null;
  return {
    ok: body.ok === true,
    version: body.relay,
    multi: body.multi === true,
    online,
    lastSeen: Number.isFinite(body.lastSeen) ? body.lastSeen : null,
  };
}

/**
 * @param {{relay: {url: string, key: string, mayDefault?: boolean}, port: number, log: object, machineId?: string|null,
 *          pingMs?: number, silenceMs?: number, staleMs?: number, backoffMs?: number, replacedRetryMs?: number,
 *          onState?: (state: 'connecting'|'connected'|'error', detail: string|null,
 *                     info: {url: string, version: string|null, multi: boolean|null, isDefault: boolean|null}) => void,
 *          onSync?: (msg: {seq?: number, tags?: string[]|null, epoch?: string, reset?: true, hello?: true}) => void}} opts
 *   (the timing options exist for tests). machineId (when it matches MACHINE_RE) registers this PC as `?m=` on
 *   a relay 1.1; relay.mayDefault === false adds `default=0`. onState is called whenever the control socket's
 *   state or the relay's hello/state answers change (consecutive duplicates are dropped; never after
 *   dispose): 'connecting' until the first connection or while retrying without an error, 'connected', or
 *   'error' with the reason (kept while retrying, so a flapping relay does not flicker). info carries the
 *   relay's https origin and, once known, its version, multi (true from relay 1.1) and isDefault. Neither
 *   the detail nor info contains the key. onSync (relay 1.2, Upload/Get) is called for every valid `{t:"sync"}`
 *   control message (parseSyncPush) and for a hello that carries `sync` ({seq: head, tags: null, epoch, hello: true}).
 * @returns {{dispose(): void, status(): {configured: true, url: string, connected: boolean, since: number|null,
 *            sessions: number, lastError: string|null, reconnects: number, relayVersion: string|null,
 *            multi: boolean|null, isDefault: boolean|null, sync: boolean}, setPairTags(tags: string[]): void,
 *            makeDefault(): boolean}}
 */
export function startRelayClient({
  relay,
  port,
  log,
  machineId = null,
  pingMs = PING_MS,
  silenceMs = SILENCE_MS,
  staleMs = STALE_MS,
  backoffMs = BACKOFF_MS,
  replacedRetryMs = REPLACED_RETRY_MS,
  onState = null,
  onSync = null,
}) {
  const RELAY = relay.url;
  const AUTH = { Authorization: `Bearer ${relay.key}` };
  const PUBLIC_HOST = new URL(RELAY.replace(/^ws/i, 'http')).host;
  const ORIGIN = httpOrigin(RELAY);
  const LOCAL = `ws://127.0.0.1:${port}/ws`;
  const M = typeof machineId === 'string' && MACHINE_RE.test(machineId) ? machineId : null;
  const query = [M ? `m=${encodeURIComponent(M)}` : null, relay.mayDefault === false ? 'default=0' : null].filter(Boolean);
  const CONTROL_URL = `${RELAY}/agent${query.length ? `?${query.join('&')}` : ''}`;
  const DATA_SUFFIX = M ? `&m=${encodeURIComponent(M)}` : '';
  const sessions = new Map(); // id -> { local, data }

  let ctl = null;
  let backoff = backoffMs;
  let lastPong = Date.now();
  let retryTimer = null;
  let disposed = false;
  let everConnected = false;
  // Local monitor (/status): never includes the key.
  let connectedSince = null;
  let lastError = null;
  let reconnects = 0;
  let lastReported = '';
  // What the relay said in hello / state (kept across reconnects; every hello refreshes all three).
  let relayVersion = null;
  let multi = null;
  let isDefault = null;
  /** The relay's last hello carried a valid `sync` (relay 1.2 with Upload/Get on). */
  let relaySync = false;
  let pairTags = [];

  function emitSync(msg) {
    if (disposed || typeof onSync !== 'function') return;
    try {
      onSync(msg);
    } catch (e) {
      log.warn(`relay sync listener failed: ${e.message}`);
    }
  }

  /** The control socket's state as onState reports it (same rules as status()). */
  function currentState() {
    const open = !!ctl && ctl.readyState === WebSocket.OPEN;
    const silentMs = Date.now() - lastPong;
    if (open && silentMs > staleMs) return ['error', `relay not answering (no reply for ${Math.round(silentMs / 1000)} s)`];
    if (open) return ['connected', null];
    return lastError ? ['error', lastError] : ['connecting', null];
  }

  function report() {
    if (disposed || typeof onState !== 'function') return;
    const [state, detail] = currentState();
    // The "no reply for N s" count changes every tick: compare without it.
    const key = `${state}|${state === 'error' && /^relay not answering/.test(detail) ? 'stale' : detail}|${relayVersion}|${multi}|${isDefault}`;
    if (key === lastReported) return;
    lastReported = key;
    try {
      onState(state, detail, { url: ORIGIN, version: relayVersion, multi, isDefault });
    } catch (e) {
      log.warn(`relay state listener failed: ${e.message}`);
    }
  }

  /** Sends a control message when the control socket is open; returns whether it was sent. */
  function sendCtl(obj) {
    if (!ctl || ctl.readyState !== WebSocket.OPEN) return false;
    try {
      ctl.send(JSON.stringify(obj));
      return true;
    } catch {
      return false; // the close handler reconnects
    }
  }

  function connect() {
    if (disposed) return;
    const ws = new WebSocket(CONTROL_URL, { headers: AUTH, handshakeTimeout: 15_000 });
    ctl = ws;
    report();
    let refused = false;
    ws.on('open', () => {
      backoff = backoffMs;
      lastPong = Date.now();
      everConnected = true;
      connectedSince = Date.now();
      lastError = null;
      log.info(`connected to relay ${RELAY}${M ? ` as ${M}` : ''}`);
      report();
    });
    ws.on('message', (data) => {
      let m;
      try { m = JSON.parse(data); } catch { return; }
      if (m?.t === 'open') openSession(m);
      else if (m?.t === 'cancel') closeSession(m.id);
      else if (m?.t === 'pong') { lastPong = Date.now(); report(); }
      else if (m?.t === 'hello') {
        relayVersion = String(m.relay ?? '').slice(0, 32) || null;
        multi = m.multi === true;
        isDefault = m.isDefault === true;
        const hs = parseHelloSync(m.sync);
        relaySync = !!hs;
        if (pairTags.length) sendCtl({ t: 'pair', tags: pairTags });
        report();
        // Uploads made while this PC was away: the services fetch everything newer than their cursors.
        if (hs) emitSync({ seq: hs.head, tags: null, epoch: hs.epoch, hello: true });
      } else if (m?.t === 'state') {
        isDefault = m.isDefault === true;
        report();
      } else if (m?.t === 'sync') {
        const msg = parseSyncPush(m);
        if (msg) emitSync(msg);
        else log.debug?.('relay: ignored an invalid sync message');
      }
    });
    ws.on('pong', () => { lastPong = Date.now(); report(); });
    ws.on('unexpected-response', (_req, res) => {
      lastError = `relay refused the connection: HTTP ${res.statusCode}${res.statusCode === 401 ? ' (wrong key in relay.json?)' : ''}`;
      log.warn(lastError);
      // With an 'unexpected-response' listener, ws leaves the socket CONNECTING until we abort it: without
      // this, one 502/503 from the relay's proxy (relay restarting) stopped all reconnect attempts for good.
      refused = true;
      try { res.resume(); } catch { /* ignore */ }
      ws.terminate(); // -> 'error' + 'close' -> retry with backoff
    });
    ws.on('error', (e) => { if (refused) return; lastError = `relay socket error: ${e.message}`; if (everConnected || backoff <= 2000) log.warn(`relay socket error: ${e.message}`); });
    ws.on('close', (code) => {
      if (ctl === ws) ctl = null;
      if (disposed) return;
      let wait = backoff;
      if (code === 4000) {
        // Replaced: retrying at once would kick the other connection out again, every second.
        lastError = REPLACED_ERROR;
        wait = Math.max(backoff, replacedRetryMs);
        log.warn(`${REPLACED_ERROR}; retrying in ${Math.round(wait / 1000)}s`);
      } else {
        if (connectedSince !== null && !lastError) lastError = `relay connection closed (${code})`;
        log.info(`relay connection closed (${code}); retrying in ${Math.round(wait / 1000)}s`);
      }
      connectedSince = null;
      reconnects += 1;
      retryTimer = setTimeout(connect, wait);
      backoff = Math.min(backoff * 2, MAX_BACKOFF_MS);
      report();
    });
  }

  // Detect half-open control connections (sleep/resume, NAT rebinding…).
  const pinger = setInterval(() => {
    if (!ctl || ctl.readyState !== WebSocket.OPEN) return;
    report(); // an open but silent control socket turns into 'error' (and back once a pong arrives)
    if (Date.now() - lastPong > silenceMs) {
      lastError = `relay silent for ${Math.round(silenceMs / 1000)} s; reconnecting`;
      log.warn(lastError);
      ctl.terminate();
      return;
    }
    try {
      ctl.ping();
      ctl.send(JSON.stringify({ t: 'ping', at: Date.now() }));
    } catch { /* close handler reconnects */ }
  }, pingMs);
  pinger.unref?.();

  function openSession({ id, ip, origin }) {
    if (typeof id !== 'string' || !id || id.length > 64 || sessions.has(id)) return;
    // The agent keys its auth rate limit on X-Forwarded-For (trusted from loopback): always send a
    // non-empty hop. Host = the relay's public name (allowed via relay.json by the agent's Host
    // policy); Origin = the browser's, so the agent's same-origin check still applies.
    // X-TermPocket-Via marks the socket as relayed for the local monitor (only trusted from loopback).
    const headers = { 'X-Forwarded-For': typeof ip === 'string' && ip ? ip.slice(0, 64) : 'relay-unknown', Host: PUBLIC_HOST, 'X-TermPocket-Via': 'relay' };
    if (typeof origin === 'string' && origin) headers.Origin = origin.slice(0, 200);
    const s = {
      local: new WebSocket(LOCAL, { headers, perMessageDeflate: false }),
      data: new WebSocket(`${RELAY}/agent/data?id=${encodeURIComponent(id)}${DATA_SUFFIX}`, { headers: AUTH, perMessageDeflate: false }),
    };
    sessions.set(id, s);
    splice(s.local, s.data);
    const end = (other) => (code, reason) => {
      if (other.readyState === WebSocket.CONNECTING || other.readyState === WebSocket.OPEN) {
        const c = code === 1000 || (code >= 3000 && code <= 4999) ? code : 1000;
        try { other.close(c, reason); } catch { other.terminate(); }
      }
      if (s.local.readyState >= WebSocket.CLOSING && s.data.readyState >= WebSocket.CLOSING) sessions.delete(id);
    };
    s.local.on('close', end(s.data));
    s.data.on('close', end(s.local));
    s.local.on('error', (e) => log.warn(`local socket for relay client ${id.slice(0, 6)}: ${e.message}`));
    s.data.on('error', (e) => log.warn(`relay data socket ${id.slice(0, 6)}: ${e.message}`));
    log.info(`relay client ${id.slice(0, 6)} from ${headers['X-Forwarded-For']}`);
  }

  /** Pipes a<->b preserving text/binary frames, queueing until both are open, with back-pressure. */
  function splice(a, b) {
    const pump = (src, dst) => {
      const queue = [];
      let queued = 0;
      src.on('message', (d, isBinary) => {
        if (dst.readyState !== WebSocket.OPEN) {
          queued += d.length;
          if (queued > MAX_QUEUED_BYTES) { src.close(1009, 'peer not ready'); return; }
          queue.push([d, isBinary]);
          return;
        }
        dst.send(d, { binary: isBinary });
        if (dst.bufferedAmount > HIGH_WATER && src._socket && !src._vscPaused) {
          src._vscPaused = true;
          src._socket.pause();
          const t = setInterval(() => {
            if (dst.readyState !== WebSocket.OPEN || dst.bufferedAmount < LOW_WATER) {
              clearInterval(t);
              src._vscPaused = false;
              src._socket?.resume();
            }
          }, 50);
        }
      });
      dst.on('open', () => {
        for (const [d, isBinary] of queue.splice(0)) dst.send(d, { binary: isBinary });
        queued = 0;
      });
    };
    pump(a, b);
    pump(b, a);
  }

  function closeSession(id) {
    const s = sessions.get(id);
    if (!s) return;
    for (const w of [s.local, s.data]) { try { w.close(1000); } catch { /* ignore */ } }
    sessions.delete(id);
  }

  connect();

  return {
    status: () => {
      const open = !!ctl && ctl.readyState === WebSocket.OPEN;
      const silentMs = Date.now() - lastPong;
      const stale = open && silentMs > staleMs;
      const connected = open && !stale;
      const err = stale ? `relay not answering (no reply for ${Math.round(silentMs / 1000)} s)` : lastError;
      return {
        configured: true,
        url: RELAY,
        connected,
        since: connected ? connectedSince : null,
        sessions: sessions.size,
        lastError: err,
        reconnects,
        relayVersion,
        multi,
        isDefault,
        sync: relaySync,
      };
    },
    /** The live pairing tags of this PC (≤3 valid ones are kept); sent now and again after every hello. */
    setPairTags(tags) {
      pairTags = Array.isArray(tags) ? [...new Set(tags.filter((t) => typeof t === 'string' && TAG_RE.test(t)))].slice(0, MAX_TAGS) : [];
      if (!disposed) sendCtl({ t: 'pair', tags: pairTags });
    },
    /** Asks the relay to make this PC its default machine (answered by {t:"state"}); false when not connected. */
    makeDefault() {
      if (disposed) return false;
      return sendCtl({ t: 'make-default' });
    },
    dispose() {
      disposed = true;
      clearInterval(pinger);
      clearTimeout(retryTimer);
      for (const id of [...sessions.keys()]) closeSession(id);
      try { ctl?.close(1000, 'agent shutting down'); } catch { /* ignore */ }
    },
  };
}
