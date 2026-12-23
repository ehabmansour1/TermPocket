// Upload/Get transport (PROTOCOL.md §10.15–10.16): the engine's HTTPS client of the relay's /sync/v1 API.
//
// All sync logic (keys, encryption, formats, git) lives in the desktop host's file services (tp-services, Rust).
// The engine only moves bytes: tp-services sends `{"t":"net","id","req":{method, path, query?, json?|b64?}}` on the
// services pipe, svcClient.js hands `req` to request() here, and the answer goes back as `{"op":"net.res",…}`.
// The engine never sees the sync key or any plaintext; tp-services never sees the relay key or the relay sync
// credential: request() accepts only an allowlist of /sync/v1 paths and adds the credential itself.
//
// The credential lives in <configDir>/sync.json (mode 0600):
//   {v:1, url:"https://pc.example.com", id:"s_…", secret, how:"relay-key"|"enrolled",
//    enrolled?: {"d_…": machineId}, created?: ["s_…"]}
// A PC with relay.json registers itself with RELAY_KEY (ensure()); a computer without the relay key is
// enrolled by a paired PC (enroll() on that PC, set() here). `enrolled` binds each paired computer to the one
// machineId it enrolled (a paired device must not take over another computer's, or this PC's, identity);
// `created` lists the relay devices this PC registered for others (it may remove those with its own credential).
// The secret is never logged, never returned by state(), and registered with the log redaction (onSecret).

import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { writeJsonAtomic } from './config.js';
import { cleanDevice, codedError, DEVICE_ID_RE } from './devices.js';
import { MACHINE_RE } from './relayClient.js';

/** A relay sync device id (`s_` + 24 hex). */
export const SYNC_ID_RE = /^s_[0-9a-f]{24}$/;
/** A relay sync device secret (32 random bytes, base64url). */
export const SYNC_SECRET_RE = /^[A-Za-z0-9_-]{43}$/;
/** The relay's data epoch (16 hex). */
export const EPOCH_RE = /^[0-9a-f]{16}$/;
/** Relay limits used until /usage answers (relay 1.2 defaults). */
export const DEFAULT_LIMITS = Object.freeze({ obj: 1048576, log: 65536, have: 1024, records: 64, objs: 256 });
export const SYNC_FILE = 'sync.json';
/** Deadline of one services request, counted from its arrival (queue time included). */
export const SYNC_NET_TIMEOUT_MS = 60_000;
/** Requests to the relay at the same time; the rest wait in a FIFO queue. */
export const SYNC_NET_MAX_INFLIGHT = 4;

const MAX_QUEUE = 64;
const MAX_JSON_BODY = Math.floor(1.1 * 1024 * 1024);
const MAX_BIN_BODY = 1024 * 1024 + 64 * 1024;
const MAX_JSON_ANSWER = 2 * 1024 * 1024;
const MAX_BIN_ANSWER = 1536 * 1024;
const MAX_QUERY_VALUES = 32;
const QUERY_KEY_RE = /^[a-z]{1,16}$/;
const QUERY_VALUE_RE = /^[0-9a-z_-]{1,64}$/;
const B64_RE = /^[A-Za-z0-9+/_-]*={0,2}$/;
const KID_RE = /^[0-9a-f]{16}$/;
/** After a failed registration (relay unreachable), ensure() tries again at most this often. */
const ENSURE_RETRY_MS = 30_000;
/** …and after a busy answer (relay starting up, rate limit). */
const BUSY_RETRY_MS = 2000;
/** A background /usage probe after a successful answer while the state is not `ok`, at most this often. */
const REPROBE_MS = 5000;
/** set() checks the new credential with this timeout. */
const SET_PROBE_MS = 5000;
/**
 * While the server is unreachable, ensure() runs again in the background after this delay, doubling up to
 * UNREACHABLE_RETRY_MAX_MS (one small GET /usage, or the registration). The services fetch only while the
 * state is `ok`, so without this nothing would bring the state back after a network blip.
 */
const UNREACHABLE_RETRY_MS = 30_000;
const UNREACHABLE_RETRY_MAX_MS = 300_000;

const NO_SERVER = 'Upload needs your server: pair this computer with a code (Welcome › PCs), or set up your relay (docs/relay.md)';
const OLD_RELAY = 'your server does not have Upload/Get yet: update the relay to 1.2 (docs/relay.md)';
const REFUSED = 'your server refused this computer (HTTP 401): it was removed from Upload/Get';
const BUSY = 'your server is busy: try again in a moment';

/** method + path allowlist for requests from the services (PROTOCOL.md §10.15; spec §4.6). */
const ALLOWED = [
  ['POST', /^\/sync\/v1\/obj\/have$/],
  ['PUT', /^\/sync\/v1\/obj\/[0-9a-f]{64}$/],
  ['GET', /^\/sync\/v1\/obj\/[0-9a-f]{64}$/],
  ['POST', /^\/sync\/v1\/log$/],
  ['GET', /^\/sync\/v1\/log$/],
  ['POST', /^\/sync\/v1\/ack$/],
  ['GET', /^\/sync\/v1\/usage$/],
  ['POST', /^\/sync\/v1\/reset$/],
  ['GET', /^\/sync\/v1\/devices$/],
  ['POST', /^\/sync\/v1\/devices\/self$/],
];

/** May the services send `method path` to the relay? (exact paths only: no query, no `..`, no encoding). */
export function allowedNet(method, p) {
  if (typeof method !== 'string' || typeof p !== 'string' || p.length > 128) return false;
  return ALLOWED.some(([m, re]) => m === method && re.test(p));
}

/** `?k=v&k=v2` from `{k: "v" | ["v", "v2"]}`; '' for none; null when a key or value is not allowed. */
export function syncQuery(query) {
  if (query === undefined || query === null) return '';
  if (typeof query !== 'object' || Array.isArray(query)) return null;
  const sp = new URLSearchParams();
  let n = 0;
  for (const [k, v] of Object.entries(query)) {
    if (!QUERY_KEY_RE.test(k)) return null;
    for (const x of Array.isArray(v) ? v : [v]) {
      if (typeof x !== 'string' || !QUERY_VALUE_RE.test(x)) return null;
      n += 1;
      if (n > MAX_QUERY_VALUES) return null;
      sp.append(k, x);
    }
  }
  const s = sp.toString();
  return s ? `?${s}` : '';
}

/**
 * The origin a credential may be set for: `https://host[:port]` (no user info, path, query or fragment), or
 * `http://127.0.0.1` / `http://localhost` (tests). Null otherwise.
 */
export function syncBaseUrl(value) {
  const u = parseOrigin(value);
  if (!u) return null;
  if (u.protocol === 'https:') return u.origin;
  if (u.protocol === 'http:' && (u.hostname === '127.0.0.1' || u.hostname === 'localhost')) return u.origin;
  return null;
}

function parseOrigin(value) {
  if (typeof value !== 'string' || !value.trim() || value.length > 300) return null;
  let u;
  try {
    u = new URL(value.trim());
  } catch {
    return null;
  }
  if (u.protocol !== 'https:' && u.protocol !== 'http:') return null;
  if (u.username || u.password || u.search || u.hash || (u.pathname && u.pathname !== '/') || !u.hostname) return null;
  return u;
}

/** The relay's http(s) origin for a relay.json url (`wss→https`, `ws→http`, path dropped), or null. */
export function relayHttpOrigin(url) {
  try {
    const u = new URL(String(url ?? '').trim().replace(/^ws/i, 'http'));
    return u.protocol === 'https:' || u.protocol === 'http:' ? u.origin : null;
  } catch {
    return null;
  }
}

/** A path for the debug log: object ids cut to 8 characters. */
function shortPath(p) {
  return String(p).replace(/[0-9a-f]{64}/g, (id) => `${id.slice(0, 8)}…`);
}

/** Relay limits from an untrusted answer: positive safe integers only (tp-services clamps them again). */
function cleanLimits(v) {
  const out = { ...DEFAULT_LIMITS };
  if (!v || typeof v !== 'object') return out;
  for (const k of Object.keys(DEFAULT_LIMITS)) {
    if (Number.isSafeInteger(v[k]) && v[k] > 0) out[k] = v[k];
  }
  return out;
}

const finiteOrNull = (v) => (typeof v === 'number' && Number.isFinite(v) && v >= 0 ? v : null);
const isRelayCode = (json) => !!json && typeof json === 'object' && typeof json.code === 'string' && /^E_[A-Z_]+$/.test(json.code);
/** A relay older than 1.2: /sync/v1 is unknown (404 from its static files, 405 from its GET/HEAD gate), not a 1.2 JSON error. */
const isOldRelay = (r) => (r.status === 404 || r.status === 405) && !isRelayCode(r.json);
const isSyncOff = (r) => r.status === 503 && r.json?.code === 'E_SYNC_OFF';

/** A coded error for a failed relay answer `r` (§4.2 texts). */
function relayError(r) {
  if (r.status === 0) {
    if (r.code === 'nocred') return codedError(NO_SERVER, 'E_SYNC_NOSERVER');
    return codedError(`your server cannot be reached: ${r.e || 'no answer'}`, 'E_SYNC_OFFLINE');
  }
  if (r.status === 401) return codedError(REFUSED, 'E_SYNC_OFFLINE');
  if (isOldRelay(r)) return codedError(OLD_RELAY, 'E_SYNC_NOSERVER');
  if (isSyncOff(r)) return codedError(typeof r.json?.e === 'string' && r.json.e ? r.json.e : 'Upload/Get is turned off on your server', 'E_SYNC_NOSERVER');
  if (r.status === 429 || r.status === 503) return codedError(BUSY, 'E_SYNC_OFFLINE');
  if (r.status === 507) return codedError("your server's sync space is full", 'E_SYNC_FULL');
  const e = typeof r.json?.e === 'string' && r.json.e ? r.json.e.slice(0, 300) : r.e || `HTTP ${r.status}`;
  return codedError(e, isRelayCode(r.json) ? r.json.code : 'E_RELAY');
}

/**
 * @param {object} opts
 * @param {string|null} opts.configDir         where sync.json lives (null: memory only, nothing persisted)
 * @param {string|null} opts.machineId          this PC's machine id (registration, enrolment check)
 * @param {string} [opts.hostname]              this PC's name (registration)
 * @param {object} [opts.log]
 * @param {() => ({url: string, key: string}|null)} [opts.getRelay]  relay.json in use (url wss://…), or null
 * @param {(s: object) => void} [opts.onState]  state(), whenever state, dev, epoch, limits or push change
 * @param {(secret: string) => void} [opts.onSecret]  every relay sync secret this engine handles (log redaction)
 * @param {typeof fetch} [opts.fetchImpl]
 * @param {() => number} [opts.now]             clock of the request deadlines (tests)
 * @param {number} [opts.timeoutMs]             deadline of one request (from its arrival)
 * @param {number} [opts.maxInflight]
 * @param {number} [opts.retryMs]             first background re-check while unreachable (doubles up to 5 min)
 */
export function createSyncNet({
  configDir = null,
  machineId = null,
  hostname = '',
  log,
  getRelay = () => null,
  onState = () => {},
  onSecret = () => {},
  fetchImpl = globalThis.fetch,
  now = Date.now,
  timeoutMs = SYNC_NET_TIMEOUT_MS,
  maxInflight = SYNC_NET_MAX_INFLIGHT,
  retryMs = UNREACHABLE_RETRY_MS,
} = {}) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  const file = configDir ? path.join(configDir, SYNC_FILE) : null;
  const ownMachine = typeof machineId === 'string' && MACHINE_RE.test(machineId) ? machineId : null;
  const ownName = cleanDevice(String(hostname ?? '')) || 'PC';

  /** {url, id, secret, how} or null. */
  let cred = null;
  /** Paired device `d_…` → the machineId it enrolled. */
  let enrolled = {};
  /** Relay devices this PC registered for other computers. */
  let created = [];
  /** Enrolments in progress: machineId → the paired device asking (null: this PC). */
  const enrolling = new Map();
  let st = 'none';
  let detail = null;
  let dev = '';
  let epoch = '';
  let limits = { ...DEFAULT_LIMITS };
  let used = null;
  let quota = null;
  /** relay.json's control socket is connected (setPush). */
  let relayUp = false;
  /** While the server is unreachable: a background check (ensure()) with a growing delay. */
  let retryTimer = null;
  let retryDelay = retryMs;
  let lastReported = '';
  let disposed = false;
  let ensuring = null;
  /** After a failed registration: no new attempt before this time (unless forced). */
  let registerRetryAt = 0;
  let probing = null;
  let probedAt = 0;
  /** FIFO of services requests waiting for a slot: {prep, arrived, resolve, timer}. */
  const queue = [];
  let active = 0;
  /** AbortControllers of the HTTP requests in flight (dispose aborts them). */
  const inflight = new Set();

  // ---- sync.json ---------------------------------------------------------------------------------

  function safeSecret(s) {
    try {
      onSecret(s);
    } catch (err) {
      logger.debug(`sync: secret listener failed: ${err.message}`);
    }
  }

  function load() {
    if (!file) return;
    let text;
    try {
      text = fs.readFileSync(file, 'utf8');
    } catch (err) {
      if (err.code !== 'ENOENT') logger.error(`sync: cannot read ${SYNC_FILE} (${err.code || err.message}); Upload/Get has no server until it is set up again`);
      return;
    }
    let j = null;
    try {
      j = JSON.parse(text.replace(/^\uFEFF/, ''));
    } catch {
      j = null;
    }
    const url = j && typeof j === 'object' ? parseOrigin(j.url)?.origin ?? null : null;
    if (!j || j.v !== 1 || !url || !SYNC_ID_RE.test(j.id) || !SYNC_SECRET_RE.test(j.secret)) {
      // A secret in a damaged file still must not show up in a log line.
      if (j && typeof j.secret === 'string') safeSecret(j.secret);
      try {
        fs.renameSync(file, `${file}.corrupt`);
      } catch {
        /* best effort */
      }
      logger.error(`sync: ${SYNC_FILE} is damaged; moved aside as ${SYNC_FILE}.corrupt (Upload/Get needs its server set up again)`);
      return;
    }
    cred = { url, id: j.id, secret: j.secret, how: j.how === 'relay-key' ? 'relay-key' : 'enrolled' };
    safeSecret(cred.secret);
    if (j.enrolled && typeof j.enrolled === 'object' && !Array.isArray(j.enrolled)) {
      for (const [d, m] of Object.entries(j.enrolled)) if (DEVICE_ID_RE.test(d) && typeof m === 'string' && MACHINE_RE.test(m)) enrolled[d] = m;
    }
    if (Array.isArray(j.created)) created = [...new Set(j.created.filter((x) => typeof x === 'string' && SYNC_ID_RE.test(x)))];
    st = 'unreachable';
    detail = 'not checked yet';
  }

  function save() {
    if (!file || !cred) return;
    const json = { v: 1, url: cred.url, id: cred.id, secret: cred.secret, how: cred.how };
    if (Object.keys(enrolled).length) json.enrolled = enrolled;
    if (created.length) json.created = created;
    try {
      fs.mkdirSync(configDir, { recursive: true });
      writeJsonAtomic(file, json);
    } catch (err) {
      logger.error(`sync: cannot write ${SYNC_FILE}: ${err.code || err.message}`);
    }
  }

  // ---- state -------------------------------------------------------------------------------------

  function relayCfg() {
    let r = null;
    try {
      r = getRelay();
    } catch {
      r = null;
    }
    if (!r || typeof r.key !== 'string' || !r.key) return null;
    const origin = relayHttpOrigin(r.url);
    return origin ? { origin, key: r.key } : null;
  }

  /**
   * relay.json's relay when its key may be used for this PC's sync server: only on that relay's own origin
   * (never sent to a server a credential was enrolled on elsewhere). Null otherwise.
   */
  function keyRelay() {
    const relay = relayCfg();
    return relay && (!cred || cred.url === relay.origin) ? relay : null;
  }

  /** Where requests go: the credential's server, else the relay of relay.json. */
  function base() {
    return cred ? cred.url : relayCfg()?.origin ?? null;
  }

  /**
   * The relay pushes `{t:"sync"}` for this PC's sync server: relay.json's control socket is up and that relay is
   * the server the credential belongs to (pushes of another relay say nothing about an enrolled server elsewhere).
   */
  function pushOn() {
    if (!relayUp) return false;
    const relay = relayCfg();
    return !!relay && (!cred || cred.url === relay.origin);
  }

  function state() {
    const push = pushOn();
    return {
      state: st,
      url: base(),
      id: cred ? cred.id : null,
      dev,
      epoch,
      limits: { ...limits },
      used,
      quota,
      how: cred ? cred.how : null,
      push,
      ...(detail ? { detail } : {}),
    };
  }

  function report() {
    if (disposed) return;
    const key = JSON.stringify([st, dev, epoch, limits, pushOn()]);
    if (key === lastReported) return;
    lastReported = key;
    try {
      onState(state());
    } catch (err) {
      logger.warn(`sync: state listener failed: ${err.message}`);
    }
  }

  function setState(next, why = null) {
    if (next !== st) logger.info(`sync: server ${next}${why ? ` (${why})` : ''}`);
    st = next;
    detail = why;
    if (next !== 'ok') dev = '';
    if (next === 'unreachable') scheduleRetry();
    else stopRetry();
    report();
  }

  function stopRetry() {
    if (retryTimer) clearTimeout(retryTimer);
    retryTimer = null;
    retryDelay = retryMs;
  }

  /** Unreachable: check again later (backoff), so the state returns to `ok` without a user action. */
  function scheduleRetry() {
    if (disposed || retryTimer) return;
    if (!cred && !relayCfg()) return;
    const ms = retryDelay;
    retryDelay = Math.min(retryDelay * 2, Math.max(retryMs, UNREACHABLE_RETRY_MAX_MS));
    retryTimer = setTimeout(() => {
      retryTimer = null;
      if (disposed || st !== 'unreachable') return;
      ensure({ force: true }).catch(() => {});
    }, ms);
    retryTimer.unref?.();
  }

  /** A credential changed: nothing about the relay is known until /usage answers. */
  function credChanged() {
    dev = '';
    epoch = '';
    used = null;
    quota = null;
    limits = { ...DEFAULT_LIMITS };
  }

  function applyUsage(json) {
    if (!json || typeof json !== 'object') return false;
    if (EPOCH_RE.test(json.epoch)) epoch = json.epoch;
    limits = cleanLimits(json.limits);
    used = finiteOrNull(json.used);
    quota = finiteOrNull(json.quota);
    dev = cred ? cred.id : '';
    probedAt = now();
    setState('ok');
    return true;
  }

  /** The effect of a relay answer to a request made with this PC's own sync credential. */
  function noteAnswer(r, p) {
    if (r.status === 0) {
      if (r.network && st === 'ok') setState('unreachable', r.e || 'no answer');
      return;
    }
    if (r.status === 401) return setState('revoked', 'HTTP 401');
    if (isOldRelay(r) && !/^\/sync\/v1\/obj\//.test(p)) return setState('old', `HTTP ${r.status}`);
    if (isSyncOff(r)) return setState('off', 'turned off on the relay');
    if (p === '/sync/v1/usage' && r.status === 200 && r.json && r.json.ok !== false) {
      applyUsage(r.json);
      return;
    }
    if (st !== 'ok' && r.status >= 200 && r.status < 500 && r.status !== 429) reprobe();
  }

  function reprobe() {
    if (probing || disposed || now() - probedAt < REPROBE_MS) return;
    probe().catch(() => {});
  }

  // ---- HTTP --------------------------------------------------------------------------------------

  /**
   * One HTTP request to the relay. Never throws: {status, json?, b64?, e?} with status 0 for a network error
   * (`network: true`), a timeout (`e: "timeout"`) or an answer that is too large.
   */
  async function http({ method, pathname, search = '', body = null, type = null, auth, ms = timeoutMs, url = base() }) {
    if (!url) return { status: 0, e: 'no sync credential', code: 'nocred' };
    if (ms <= 0) return { status: 0, e: 'timeout' };
    const ac = new AbortController();
    let timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      ac.abort();
    }, ms);
    timer.unref?.();
    inflight.add(ac);
    const t0 = Date.now();
    const headers = { Accept: 'application/json, application/octet-stream', Authorization: auth };
    if (body) headers['Content-Type'] = type;
    let out;
    try {
      let res;
      try {
        res = await fetchImpl(`${url}${pathname}${search}`, { method, headers, body: body ?? undefined, signal: ac.signal, redirect: 'error', cache: 'no-store' });
      } catch (err) {
        out = failure(err, timedOut);
        return out;
      }
      const ct = String(res.headers.get('content-type') || '').toLowerCase();
      const bin = ct.startsWith('application/octet-stream');
      const json = ct.startsWith('application/json');
      const cap = bin ? MAX_BIN_ANSWER : MAX_JSON_ANSWER;
      const declared = Number(res.headers.get('content-length'));
      if (Number.isFinite(declared) && declared > cap) {
        ac.abort();
        out = { status: 0, e: "the relay's answer is too large" };
        return out;
      }
      const chunks = [];
      let size = 0;
      try {
        if (res.body) {
          for await (const chunk of res.body) {
            size += chunk.length;
            if (size > cap) {
              ac.abort();
              out = { status: 0, e: "the relay's answer is too large" };
              return out;
            }
            chunks.push(chunk);
          }
        }
      } catch (err) {
        out = failure(err, timedOut);
        return out;
      }
      const buf = Buffer.concat(chunks);
      if (bin) {
        out = { status: res.status, b64: buf.toString('base64') };
      } else if (json) {
        try {
          out = { status: res.status, json: JSON.parse(buf.toString('utf8')) };
        } catch {
          out = { status: res.status, e: 'bad JSON from the relay' };
        }
      } else if (!buf.length) {
        out = { status: res.status };
      } else {
        out = { status: res.status, e: `unexpected answer from the relay (HTTP ${res.status})` };
      }
      return out;
    } finally {
      clearTimeout(timer);
      inflight.delete(ac);
      logger.debug(`sync: ${method} ${shortPath(pathname)} ${out ? out.status : 0} ${Date.now() - t0}ms`);
    }
  }

  function failure(err, timedOut) {
    if (timedOut) return { status: 0, e: 'timeout' };
    if (disposed) return { status: 0, e: 'engine shutting down' };
    const cause = err?.cause;
    const code = typeof cause?.code === 'string' ? cause.code : typeof err?.code === 'string' ? err.code : '';
    const msg = cause?.message || err?.message || 'network error';
    return { status: 0, e: String(msg).slice(0, 300), network: true, errCode: code };
  }

  const deviceAuth = () => `TP-Sync ${cred.id}.${cred.secret}`;

  // ---- registration and probes ---------------------------------------------------------------------

  /** GET /usage with this PC's credential; updates the state. */
  function probe(ms = timeoutMs) {
    if (!cred) return Promise.resolve({ status: 0, e: 'no sync credential', code: 'nocred' });
    if (!probing) {
      probing = (async () => {
        const r = await http({ method: 'GET', pathname: '/sync/v1/usage', auth: deviceAuth(), ms });
        probedAt = now();
        if (r.status === 0 && !r.code) {
          if (st !== 'revoked') setState('unreachable', r.e || 'no answer');
        } else if (r.status === 200 && r.json && r.json.ok !== false) {
          applyUsage(r.json);
        } else if (r.status === 429 || (r.status === 503 && !isSyncOff(r))) {
          setState('unreachable', BUSY);
        } else {
          noteAnswer(r, '/sync/v1/usage');
          if (st === 'ok' && r.status !== 200) setState('unreachable', `HTTP ${r.status}`);
        }
        return r;
      })().finally(() => {
        probing = null;
      });
    }
    return probing;
  }

  /** POST /sync/v1/devices with RELAY_KEY for this PC itself. */
  async function register(relay) {
    if (!ownMachine) {
      setState('none', 'this PC has no machine id');
      return;
    }
    const body = Buffer.from(JSON.stringify({ machineId: ownMachine, name: ownName }));
    const r = await http({ method: 'POST', pathname: '/sync/v1/devices', body, type: 'application/json', auth: `Bearer ${relay.key}`, url: relay.origin });
    const j = r.json;
    if ((r.status === 201 || r.status === 200) && j && SYNC_ID_RE.test(j.id) && SYNC_SECRET_RE.test(j.secret)) {
      safeSecret(j.secret);
      cred = { url: relay.origin, id: j.id, secret: j.secret, how: 'relay-key' };
      credChanged();
      if (EPOCH_RE.test(j.epoch)) epoch = j.epoch;
      save();
      registerRetryAt = 0;
      logger.info(`sync: registered this PC on the relay (device …${j.id.slice(-6)})`);
      await probe();
      return;
    }
    // A busy relay (starting, rate limit) is asked again soon; anything else at most every 30 s.
    const busy = r.status === 429 || (r.status === 503 && !isSyncOff(r));
    registerRetryAt = now() + (busy ? BUSY_RETRY_MS : ENSURE_RETRY_MS);
    if (r.status === 0) setState('unreachable', r.e || 'no answer');
    else if (isOldRelay(r)) setState('old', `HTTP ${r.status}`);
    else if (isSyncOff(r)) setState('off', 'turned off on the relay');
    else if (r.status === 401) setState('none', 'the relay refused the relay key (HTTP 401)');
    else if (r.status === 429 || r.status === 503) setState('unreachable', BUSY);
    else setState('unreachable', typeof j?.e === 'string' && j.e ? j.e.slice(0, 200) : `HTTP ${r.status}`);
  }

  /**
   * Registers this PC with RELAY_KEY when relay.json exists and there is no credential (or the credential was
   * made for another relay with the key), else probes /usage. Resolves with state(). After a failed
   * registration the next attempt waits (30 s; 2 s when the relay was busy) unless `force` (the user asked).
   */
  function ensure({ force = false } = {}) {
    if (disposed) return Promise.resolve(state());
    if (!ensuring) {
      ensuring = (async () => {
        const relay = relayCfg();
        const stale = cred && cred.how === 'relay-key' && relay && cred.url !== relay.origin;
        if (relay && (!cred || stale)) {
          if (!force && now() < registerRetryAt) return state();
          await register(relay);
          return state();
        }
        if (!cred) {
          setState('none');
          return state();
        }
        await probe();
        return state();
      })().finally(() => {
        ensuring = null;
      });
    }
    return ensuring;
  }

  // ---- services requests ---------------------------------------------------------------------------

  /** Validates a services request; {error} or {method, path, search, body, type}. */
  function prepare(req) {
    const notAllowed = { error: { status: 0, e: 'not allowed' } };
    if (!req || typeof req !== 'object' || Array.isArray(req)) return notAllowed;
    const { method, path: p } = req;
    if (!allowedNet(method, p)) return notAllowed;
    const search = syncQuery(req.query);
    if (search === null) return notAllowed;
    const hasJson = req.json !== undefined;
    const hasB64 = req.b64 !== undefined;
    if (hasJson && hasB64) return notAllowed;
    if (method === 'GET' && (hasJson || hasB64)) return notAllowed;
    let body = null;
    let type = null;
    if (hasJson) {
      let text;
      try {
        text = JSON.stringify(req.json);
      } catch {
        return notAllowed;
      }
      if (typeof text !== 'string' || Buffer.byteLength(text) > MAX_JSON_BODY) return { error: { status: 0, e: 'request too large' } };
      body = Buffer.from(text, 'utf8');
      type = 'application/json';
    } else if (hasB64) {
      if (typeof req.b64 !== 'string') return notAllowed;
      if (req.b64.length > Math.ceil(MAX_BIN_BODY / 3) * 4 + 4) return { error: { status: 0, e: 'request too large' } };
      if (!B64_RE.test(req.b64)) return notAllowed;
      body = Buffer.from(req.b64, 'base64');
      if (body.length > MAX_BIN_BODY) return { error: { status: 0, e: 'request too large' } };
      type = 'application/octet-stream';
    }
    return { method, path: p, search, body, type };
  }

  /** Sends one services request; `deadline` = its arrival + timeoutMs (a registration first counts too). */
  async function run(prep, deadline) {
    if (!cred) {
      await ensure();
      if (!cred) return { status: 0, e: 'no sync credential', code: 'nocred' };
    }
    const ms = deadline - now();
    if (ms <= 0) return { status: 0, e: 'timeout' };
    const r = await http({ method: prep.method, pathname: prep.path, search: prep.search, body: prep.body, type: prep.type, auth: deviceAuth(), ms });
    noteAnswer(r, prep.path);
    return r;
  }

  /** The wire answer: {status, json?, b64?, e?, code?} (internal fields dropped). */
  function wire(r) {
    const out = { status: r.status };
    if (r.json !== undefined) out.json = r.json;
    if (r.b64 !== undefined) out.b64 = r.b64;
    if (r.e !== undefined) out.e = r.e;
    if (r.code !== undefined) out.code = r.code;
    return out;
  }

  function pump() {
    while (active < maxInflight && queue.length && !disposed) {
      const item = queue.shift();
      clearTimeout(item.timer);
      const left = item.arrived + timeoutMs - now();
      if (left <= 0) {
        item.resolve({ status: 0, e: 'timeout' });
        continue;
      }
      active += 1;
      run(item.prep, item.arrived + timeoutMs)
        .then(
          (r) => item.resolve(wire(r)),
          (err) => item.resolve({ status: 0, e: String(err?.message || err).slice(0, 300) }),
        )
        .finally(() => {
          active -= 1;
          pump();
        });
    }
  }

  /**
   * A request from the services (`{t:"net"}`): allowlisted path, this PC's credential added, at most
   * `maxInflight` at once (FIFO), answered within `timeoutMs` of its arrival. Never throws.
   */
  function request(req) {
    const arrived = now();
    return new Promise((resolve) => {
      if (disposed) return resolve({ status: 0, e: 'engine shutting down' });
      const prep = prepare(req);
      if (prep.error) return resolve(prep.error);
      if (queue.length >= MAX_QUEUE) return resolve({ status: 0, e: 'too many requests' });
      const item = { prep, arrived, resolve, timer: null };
      // Still queued at the deadline: answered without being sent (the waiter in tp-services gives up at 65 s).
      item.timer = setTimeout(() => {
        const i = queue.indexOf(item);
        if (i === -1) return;
        queue.splice(i, 1);
        resolve({ status: 0, e: 'timeout' });
      }, Math.max(0, arrived + timeoutMs - now()));
      item.timer.unref?.();
      queue.push(item);
      pump();
    });
  }

  // ---- engine-owned operations (syncnet.*) ---------------------------------------------------------

  /** The credential to act with: this PC's own, else the relay key; throws E_SYNC_NOSERVER without either. */
  async function actingAuth() {
    if (!cred) await ensure();
    if (cred) return { auth: deviceAuth(), url: cred.url, device: true };
    const relay = keyRelay();
    if (relay) return { auth: `Bearer ${relay.key}`, url: relay.origin, device: false };
    throw codedError(NO_SERVER, 'E_SYNC_NOSERVER');
  }

  /**
   * Registers ANOTHER computer on the relay (POST /sync/v1/devices with this PC's credential or RELAY_KEY).
   * `deviceId` is the paired device asking (`d_…`), null for this PC itself: a paired device stays bound to the
   * first machineId it enrolled, and no machineId is enrolled twice from different devices.
   */
  async function enroll({ machineId: m, name, deviceId = null } = {}) {
    if (typeof m !== 'string' || !MACHINE_RE.test(m)) throw codedError('missing or invalid parameter: machineId', 'E_BADPARAM');
    const nm = cleanDevice(name);
    if (!nm) throw codedError('missing or invalid parameter: name', 'E_BADPARAM');
    if (ownMachine && m === ownMachine) throw codedError('that is this PC', 'E_FORBIDDEN');
    const d = typeof deviceId === 'string' && DEVICE_ID_RE.test(deviceId) ? deviceId : null;
    if (d) {
      for (const [other, mid] of Object.entries(enrolled)) {
        if ((other === d && mid !== m) || (other !== d && mid === m)) {
          throw codedError('that computer is already set up for Upload/Get', 'E_FORBIDDEN');
        }
      }
    }
    // One enrolment per machineId and per paired device at a time: the binding above is recorded only after the
    // relay answered, so two overlapping calls must not both pass the check.
    if (enrolling.has(m) || (d && [...enrolling.values()].includes(d))) {
      throw codedError('that computer is being set up for Upload/Get: try again in a moment', 'E_BUSY');
    }
    enrolling.set(m, d);
    try {
      const act = await actingAuth();
      const body = Buffer.from(JSON.stringify({ machineId: m, name: nm }));
      const r = await http({ method: 'POST', pathname: '/sync/v1/devices', body, type: 'application/json', auth: act.auth, url: act.url });
      if (act.device) noteAnswer(r, '/sync/v1/devices');
      const j = r.json;
      if ((r.status === 201 || r.status === 200) && j && j.ok !== false && SYNC_ID_RE.test(j.id) && SYNC_SECRET_RE.test(j.secret)) {
        safeSecret(j.secret);
        if (d) enrolled[d] = m;
        if (!created.includes(j.id)) created.push(j.id);
        save();
        logger.info(`sync device created for ${nm}`);
        return { url: act.url, id: j.id, secret: j.secret, epoch: EPOCH_RE.test(j.epoch) ? j.epoch : epoch || null };
      }
      throw relayError(r);
    } finally {
      enrolling.delete(m);
    }
  }

  /** Uses a credential made for this computer by a paired PC (enroll there). */
  async function set({ url, id, secret } = {}) {
    const origin = syncBaseUrl(url);
    if (!origin) throw codedError('missing or invalid parameter: url', 'E_BADPARAM');
    if (typeof id !== 'string' || !SYNC_ID_RE.test(id)) throw codedError('missing or invalid parameter: id', 'E_BADPARAM');
    if (typeof secret !== 'string' || !SYNC_SECRET_RE.test(secret)) throw codedError('missing or invalid parameter: secret', 'E_BADPARAM');
    safeSecret(secret);
    const r = await http({ method: 'GET', pathname: '/sync/v1/usage', auth: `TP-Sync ${id}.${secret}`, ms: SET_PROBE_MS, url: origin });
    if (r.status === 401) throw codedError(REFUSED, 'E_SYNC_OFFLINE');
    cred = { url: origin, id, secret, how: 'enrolled' };
    credChanged();
    save();
    logger.info(`sync: this computer now uses the sync device …${id.slice(-6)}`);
    if (r.status === 200 && r.json && r.json.ok !== false) applyUsage(r.json);
    else if (r.status === 0) setState('unreachable', r.e || 'no answer');
    else if (isOldRelay(r)) setState('old', `HTTP ${r.status}`);
    else if (isSyncOff(r)) setState('off', 'turned off on the relay');
    else setState('unreachable', r.status === 429 || r.status === 503 ? BUSY : `HTTP ${r.status}`);
    return state();
  }

  /** Drops the credential (sync.json → sync.json.removed). */
  function forget() {
    if (file) {
      try {
        fs.renameSync(file, `${file}.removed`);
      } catch (err) {
        if (err.code !== 'ENOENT') logger.warn(`sync: cannot move ${SYNC_FILE} aside: ${err.code || err.message}`);
      }
    }
    const had = !!cred;
    cred = null;
    credChanged();
    registerRetryAt = 0;
    if (had) logger.info('sync: this computer forgot its sync device');
    setState('none');
    return state();
  }

  /** The relay's sync devices, each marked `you` and `removable` (what remove() can do from here). */
  async function devices() {
    const act = await actingAuth();
    const r = await http({ method: 'GET', pathname: '/sync/v1/devices', auth: act.auth, url: act.url });
    if (act.device) noteAnswer(r, '/sync/v1/devices');
    if (r.status !== 200 || !r.json || !Array.isArray(r.json.devices)) throw relayError(r);
    const key = !!keyRelay();
    const out = [];
    for (const d of r.json.devices) {
      if (!d || typeof d !== 'object' || !SYNC_ID_RE.test(d.id)) continue;
      const mine = !!cred && d.id === cred.id;
      out.push({
        id: d.id,
        machineId: typeof d.machineId === 'string' && MACHINE_RE.test(d.machineId) ? d.machineId : null,
        name: cleanDevice(d.name) || null,
        kid: typeof d.kid === 'string' && KID_RE.test(d.kid) ? d.kid : null,
        createdAt: finiteOrNull(d.createdAt),
        lastSeen: finiteOrNull(d.lastSeen),
        you: mine,
        removable: key || mine || (!!cred && (created.includes(d.id) || d.createdBy === cred.id)),
      });
    }
    return out;
  }

  /** DELETE /sync/v1/devices/:id: immediate on the relay. */
  async function remove(id) {
    if (typeof id !== 'string' || !SYNC_ID_RE.test(id)) throw codedError('missing or invalid parameter: id', 'E_BADPARAM');
    const relay = keyRelay();
    const self = !!cred && id === cred.id;
    let act;
    if (relay && !self) act = { auth: `Bearer ${relay.key}`, url: relay.origin, device: false };
    else if (cred) act = { auth: deviceAuth(), url: cred.url, device: true };
    else throw codedError(NO_SERVER, 'E_SYNC_NOSERVER');
    const r = await http({ method: 'DELETE', pathname: `/sync/v1/devices/${id}`, auth: act.auth, url: act.url });
    if (act.device && !self) noteAnswer(r, '/sync/v1/devices');
    if (r.status >= 200 && r.status < 300) {
      created = created.filter((x) => x !== id);
      logger.info(`sync: removed the sync device …${id.slice(-6)}`);
      if (self) forget();
      else save();
      return;
    }
    if (r.status === 403) throw codedError('remove it on the PC that has your relay key', 'E_FORBIDDEN');
    if (r.status === 404 && isRelayCode(r.json)) throw codedError('unknown sync device: refresh the list', 'E_NOTFOUND');
    throw relayError(r);
  }

  /**
   * "Test upload size": PUT one object of `limits.obj` random bytes under a random id (it expires with the TTL).
   * → "ok" | "too-big" (413, or the connection was reset) | "failed".
   */
  async function probeSize() {
    if (!cred) await ensure();
    if (!cred) return 'failed';
    const size = Number.isSafeInteger(limits.obj) && limits.obj >= 65536 && limits.obj <= DEFAULT_LIMITS.obj ? limits.obj : DEFAULT_LIMITS.obj;
    const id = crypto.randomBytes(32).toString('hex');
    const r = await http({ method: 'PUT', pathname: `/sync/v1/obj/${id}`, body: crypto.randomBytes(size), type: 'application/octet-stream', auth: deviceAuth() });
    if (r.status === 201 || r.status === 200) return 'ok';
    if (r.status === 413) return 'too-big';
    if (r.status === 0 && r.network && /ECONNRESET|EPIPE|UND_ERR_SOCKET|other side closed|socket hang up/i.test(`${r.errCode} ${r.e}`)) return 'too-big';
    noteAnswer(r, '/sync/v1/obj/');
    return 'failed';
  }

  /** relay.json's control socket is up (the relay pushes `{t:"sync"}` on it) or down. */
  function setPush(on) {
    relayUp = !!on;
    report();
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    stopRetry();
    for (const item of queue.splice(0)) {
      clearTimeout(item.timer);
      item.resolve({ status: 0, e: 'engine shutting down' });
    }
    for (const ac of [...inflight]) ac.abort();
  }

  load();

  return {
    state,
    ensure,
    probe: () => probe().then(() => state()),
    request,
    enroll,
    set,
    forget,
    devices,
    remove,
    probeSize,
    setPush,
    dispose,
  };
}
