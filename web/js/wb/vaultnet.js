// The browser's client of the relay's /sync/v1 (always-on step 3, C10): the vault, objects and the
// browser device's own record, with the browser device credential that a computer enrolled
// (vaultkey.js). Same origin only: the page is served by the relay.
//
//   createVaultNet({cred, fetchFn = fetch, base = '/sync/v1', onAuthFailed}) → net:
//     vault({etag}) → {status: 200|304, etag, body?}     ref(tag, {ver}) → the relay's answer
//     putRef(tag, {expect, body, objs}) → {ver}            delRef(tag, {expect})
//     obj(id) → Uint8Array      putObj(id, bytes) → {stored}      have(ids) → {missing}
//     usage()      self({kid})      removeSelf()      healthz() (no credential)
//
// Rules: header `Authorization: TP-Sync <id>.<secret>`, credentials 'omit', cache 'no-store', no
// redirects, same origin; at most 3 GETs and 2 writes in flight; 20 s per call (objects 60 s).
// Errors are conn.js RpcError with the relay's code and data (E_STALE {ver}, E_MISSING {missing}, E_FULL
// {web?, vault?}, E_TOOMANY, E_RATE, E_FORBIDDEN, E_NOREF, …), or E_NET.
// The first 401 latches: onAuthFailed() runs once and every later call throws E_AUTH without a request
// (vaultkey.js makes a new net after the next enrolment). Without a credential nothing is sent to
// /sync/v1 at all (relay 1.4 counts failed logins per address). 401 and 403 are never retried.
// 429 / 503: a Retry-After of at most 5 s is waited for and the call tried again (twice at most);
// otherwise the calls wait for Retry-After (else 30 s, doubling to 5 min) and throw the same code with
// data.retryAfter (ms) without a request meanwhile. A 429 with {web:true} (the daily upload limit)
// holds back only putObj.
//
// No DOM, no storage.

import { RpcError } from '../conn.js';
import { b64urlEncode } from './syncfmt-web.js';

const TAG_RE = /^[0-9a-f]{32}$/;
const ID_RE = /^[0-9a-f]{64}$/;
const DEV_RE = /^s_[0-9a-f]{24}$/;
const SECRET_RE = /^[A-Za-z0-9_-]{43}$/;
const KID_RE = /^[0-9a-f]{16}$/;

export const NET = Object.freeze({
  GETS: 3,
  WRITES: 2,
  TIMEOUT_MS: 20_000,
  OBJ_TIMEOUT_MS: 60_000,
  HAVE_MAX: 1024,
  RETRY_SHORT_MS: 5_000,
  BACKOFF_MIN_MS: 30_000,
  BACKOFF_MAX_MS: 300_000,
  /** The largest object (or JSON answer) accepted from the relay. */
  OBJ_MAX: 1_100_000,
  JSON_MAX: 4 * 1024 * 1024,
});

const TEXT = Object.freeze({
  net: 'Your server cannot be reached.',
  timeout: 'Your server did not answer in time.',
  auth: 'Your server no longer accepts this browser.',
  nocred: 'This browser is not set up for the server copy.',
  busy: 'Your server is busy. Try again in a moment.',
  bad: 'Your server sent an answer this page cannot read.',
});

const defaultSleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** A small counting semaphore. */
function slots(n) {
  let free = n;
  const waiting = [];
  return {
    async take() {
      if (free > 0) { free--; return; }
      await new Promise((resolve) => waiting.push(resolve));
    },
    give() {
      const next = waiting.shift();
      if (next) next();
      else free++;
    },
    get busy() { return n - free; },
    get queued() { return waiting.length; },
  };
}

/** The ms of a Retry-After header (seconds or an HTTP date), or null. */
function retryAfterMs(value, now) {
  if (value === null || value === undefined || value === '') return null;
  const s = String(value).trim();
  if (/^\d{1,9}$/.test(s)) return Number(s) * 1000;
  const at = Date.parse(s);
  return Number.isFinite(at) ? Math.max(0, at - now) : null;
}

/** /sync/v1 → /healthz next to it ('https://h/sync/v1' → 'https://h/healthz'). */
function healthzUrl(base) {
  const b = String(base).replace(/\/+$/, '');
  return `${b.replace(/\/sync\/v1$/, '')}/healthz`;
}

export function createVaultNet({
  cred = null,
  fetchFn = globalThis.fetch,
  base = '/sync/v1',
  onAuthFailed = null,
  now = Date.now,
  sleep = defaultSleep,
  timeouts = {},
} = {}) {
  const c = cred && typeof cred === 'object' ? cred : null;
  const usable = !!(c && DEV_RE.test(String(c.id)) && SECRET_RE.test(String(c.secret)));
  const auth = usable ? `TP-Sync ${c.id}.${c.secret}` : null;
  const root = String(base).replace(/\/+$/, '');
  const gets = slots(NET.GETS);
  const writes = slots(NET.WRITES);
  const callMs = Number(timeouts.call) > 0 ? Number(timeouts.call) : NET.TIMEOUT_MS;
  const objMs = Number(timeouts.obj) > 0 ? Number(timeouts.obj) : NET.OBJ_TIMEOUT_MS;
  let latched = false;
  let authNoted = false;
  /** scope ('all' | 'upload') → {until, code, message} */
  const pause = new Map();
  let strikes = 0;

  const fail = (m, message, code, data) => new RpcError(message, m, code, data);

  function noteAuthFailed() {
    latched = true;
    if (authNoted) return;
    authNoted = true;
    if (typeof onAuthFailed === 'function') {
      try { onAuthFailed(); } catch (err) { console.error(err); }
    }
  }

  function paused(m, scope) {
    const t = now();
    for (const s of scope === 'upload' ? ['all', 'upload'] : ['all']) {
      const p = pause.get(s);
      if (p && p.until > t) throw fail(m, p.message, p.code, { retryAfter: p.until - t });
    }
  }

  async function errorOf(m, res) {
    let j = null;
    try {
      const text = await res.text();
      j = text ? JSON.parse(text) : null;
    } catch {
      j = null;
    }
    const data = {};
    let code = null;
    let message = null;
    if (j && typeof j === 'object' && !Array.isArray(j)) {
      for (const [k, v] of Object.entries(j)) if (k !== 'ok' && k !== 'code' && k !== 'e') data[k] = v;
      if (typeof j.code === 'string' && /^E_[A-Z0-9_]+$/.test(j.code)) code = j.code;
      if (typeof j.e === 'string' && j.e) message = j.e;
    }
    if (!code) {
      const byStatus = { 400: 'E_BADREQ', 401: 'E_AUTH', 403: 'E_FORBIDDEN', 404: 'E_NOTFOUND', 409: 'E_STALE', 413: 'E_TOOBIG', 429: 'E_RATE', 503: 'E_BUSY', 507: 'E_FULL' };
      code = byStatus[res.status] || 'E_NET';
    }
    if (!message) message = code === 'E_NET' ? `${TEXT.net} (HTTP ${res.status})` : `HTTP ${res.status}`;
    return fail(m, message, code, Object.keys(data).length ? data : undefined);
  }

  /**
   * One request. opt: {method, path (below base) | url, json, bytes, write, timeout, accept:
   * 'json'|'bytes', etag, scope: 'all'|'upload', noAuth}
   */
  async function call(m, opt) {
    const noAuth = !!opt.noAuth;
    if (!noAuth) {
      if (!auth) throw fail(m, TEXT.nocred, 'E_AUTH', { nocred: true });
      if (latched) throw fail(m, TEXT.auth, 'E_AUTH');
      paused(m, opt.scope);
    }
    const lane = opt.write ? writes : gets;
    for (let attempt = 0; ; attempt++) {
      await lane.take();
      // The lane and the timeout last until the whole answer is read (an object body is up to 1 MiB).
      let sent = null;
      let out;
      try {
        sent = await send(m, opt, noAuth);
        out = await answer(m, opt, sent.res, noAuth, attempt);
      } catch (err) {
        // The body stalled (the timer aborted it) or the connection broke while it came.
        if (sent && sent.timedOut() && (!(err instanceof RpcError) || err.code === 'E_NET')) throw fail(m, TEXT.timeout, 'E_NET', { timeout: true });
        if (!(err instanceof RpcError)) throw fail(m, TEXT.net, 'E_NET', { detail: String((err && err.message) || err).slice(0, 200) });
        throw err;
      } finally {
        if (sent) sent.done();
        lane.give();
      }
      if (out.retryIn !== undefined) {
        await sleep(out.retryIn);
        continue;
      }
      return out.value;
    }
  }

  /** A response → {value}, or {retryIn: ms} for a short Retry-After; else it throws the relay's error. */
  async function answer(m, opt, res, noAuth, attempt) {
    if (res.status === 304 && opt.etag) return { value: { status: 304, etag: res.headers.get('ETag') || opt.etag } };
    if (res.ok) {
      strikes = 0;
      return { value: await read(m, opt, res) };
    }
    if (res.status === 401 && !noAuth) {
      noteAuthFailed();
      const err = await errorOf(m, res);
      throw fail(m, err.message || TEXT.auth, 'E_AUTH', err.data);
    }
    if ((res.status === 429 || res.status === 503) && !noAuth) {
      const err = await errorOf(m, res);
      const hinted = retryAfterMs(res.headers.get('Retry-After'), now());
      if (hinted !== null && hinted <= NET.RETRY_SHORT_MS && attempt < 2) return { retryIn: hinted };
      let wait = hinted;
      if (wait === null) {
        wait = Math.min(NET.BACKOFF_MAX_MS, NET.BACKOFF_MIN_MS * 2 ** strikes);
        strikes++;
      }
      const scope = res.status === 429 && err.data && err.data.web === true && opt.scope === 'upload' ? 'upload' : 'all';
      pause.set(scope, { until: now() + wait, code: err.code, message: err.message });
      throw fail(m, err.message, err.code, { ...(err.data || {}), retryAfter: wait });
    }
    throw await errorOf(m, res);
  }

  /** Starts the fetch → {res, done(), timedOut()}; the timer runs on until done() (the body is read). */
  async function send(m, opt, noAuth) {
    const headers = {};
    if (!noAuth) headers.Authorization = auth;
    let body;
    if (opt.json !== undefined) {
      headers['Content-Type'] = 'application/json';
      body = JSON.stringify(opt.json);
    } else if (opt.bytes !== undefined) {
      headers['Content-Type'] = 'application/octet-stream';
      body = opt.bytes;
    }
    if (opt.etag) headers['If-None-Match'] = opt.etag;
    const ctl = typeof AbortController === 'function' ? new AbortController() : null;
    let timedOut = false;
    const ms = opt.timeout || callMs;
    const timer = setTimeout(() => {
      timedOut = true;
      if (ctl) ctl.abort();
    }, ms);
    const done = () => clearTimeout(timer);
    try {
      const init = {
        method: opt.method,
        headers,
        credentials: 'omit',
        cache: 'no-store',
        redirect: 'error',
        mode: 'same-origin',
        referrerPolicy: 'no-referrer',
      };
      if (body !== undefined) init.body = body;
      if (ctl) init.signal = ctl.signal;
      const url = opt.url || `${root}${opt.path}`;
      const p = fetchFn(url, init);
      // Without AbortController the timer still ends the wait.
      const res = await (ctl ? p : Promise.race([p, new Promise((_, reject) => setTimeout(() => reject(new Error('timeout')), ms))]));
      return { res, done, timedOut: () => timedOut };
    } catch (err) {
      done();
      if (timedOut) throw fail(m, TEXT.timeout, 'E_NET', { timeout: true });
      throw fail(m, TEXT.net, 'E_NET', { detail: String((err && err.message) || err).slice(0, 200) });
    }
  }

  async function read(m, opt, res) {
    const len = Number(res.headers.get('Content-Length'));
    if (opt.accept === 'bytes') {
      if (Number.isFinite(len) && len > NET.OBJ_MAX) throw fail(m, TEXT.bad, 'E_TOOBIG', { size: len });
      const buf = new Uint8Array(await res.arrayBuffer());
      if (buf.length > NET.OBJ_MAX) throw fail(m, TEXT.bad, 'E_TOOBIG', { size: buf.length });
      return buf;
    }
    if (Number.isFinite(len) && len > NET.JSON_MAX) throw fail(m, TEXT.bad, 'E_TOOBIG', { size: len });
    let j;
    try {
      const text = await res.text();
      if (text.length > NET.JSON_MAX) throw new Error('too big');
      j = JSON.parse(text);
    } catch {
      throw fail(m, TEXT.bad, 'E_NET', { bad: true });
    }
    if (!j || typeof j !== 'object' || Array.isArray(j)) throw fail(m, TEXT.bad, 'E_NET', { bad: true });
    if (opt.etagged) return { status: 200, etag: res.headers.get('ETag') || null, body: j };
    return j;
  }

  const checkTag = (m, tag) => {
    if (typeof tag !== 'string' || !TAG_RE.test(tag)) throw fail(m, 'bad vault tag', 'E_BADPARAM');
  };
  const checkId = (m, id) => {
    if (typeof id !== 'string' || !ID_RE.test(id)) throw fail(m, 'bad object id', 'E_BADPARAM');
  };
  const checkVer = (m, v, what) => {
    if (!Number.isSafeInteger(v) || v < 0) throw fail(m, `bad ${what}`, 'E_BADPARAM');
  };

  return {
    /** The credential's device id ('' without one). */
    get id() { return usable ? c.id : ''; },
    /** True once a 401 latched this net (every call throws E_AUTH). */
    get latched() { return latched; },
    /** In-flight counts (tests). */
    get inflight() { return { gets: gets.busy, writes: writes.busy, queued: gets.queued + writes.queued }; },

    async vault({ etag } = {}) {
      const tag = typeof etag === 'string' && etag ? etag : undefined;
      return call('vault', { method: 'GET', path: '/vault', etag: tag, etagged: true });
    },
    async ref(tag, { ver } = {}) {
      checkTag('ref', tag);
      let q = '';
      if (ver !== undefined && ver !== null) {
        checkVer('ref', ver, 'ver');
        q = `?ver=${ver}`;
      }
      return call('ref', { method: 'GET', path: `/vault/${tag}${q}` });
    },
    async putRef(tag, { expect, body, objs } = {}) {
      checkTag('putRef', tag);
      checkVer('putRef', expect, 'expect');
      const text = typeof body === 'string' ? body.replace(/=+$/, '') : b64urlEncode(body);
      const ids = Array.isArray(objs) ? [...new Set(objs)] : [];
      for (const id of ids) checkId('putRef', id);
      return call('putRef', { method: 'PUT', path: `/vault/${tag}`, json: { expect, body: text, objs: ids, pins: [] }, write: true });
    },
    async delRef(tag, { expect } = {}) {
      checkTag('delRef', tag);
      checkVer('delRef', expect, 'expect');
      return call('delRef', { method: 'DELETE', path: `/vault/${tag}?expect=${expect}`, write: true });
    },
    async obj(id) {
      checkId('obj', id);
      return call('obj', { method: 'GET', path: `/obj/${id}`, accept: 'bytes', timeout: objMs });
    },
    async putObj(id, bytes) {
      checkId('putObj', id);
      if (!(bytes instanceof Uint8Array) || bytes.length === 0) throw fail('putObj', 'bad object bytes', 'E_BADPARAM');
      return call('putObj', { method: 'PUT', path: `/obj/${id}`, bytes, write: true, timeout: objMs, scope: 'upload' });
    },
    /** POST /obj/have in batches of 1024 → {missing} (in the order asked). */
    async have(ids) {
      const list = Array.isArray(ids) ? [...new Set(ids)] : [];
      for (const id of list) checkId('have', id);
      const missing = [];
      for (let i = 0; i < list.length; i += NET.HAVE_MAX) {
        const part = list.slice(i, i + NET.HAVE_MAX);
        const r = await call('have', { method: 'POST', path: '/obj/have', json: { ids: part }, write: true });
        const miss = new Set(Array.isArray(r && r.missing) ? r.missing : []);
        for (const id of part) if (miss.has(id)) missing.push(id);
      }
      return { missing };
    },
    async usage() {
      return call('usage', { method: 'GET', path: '/usage' });
    },
    async self({ kid } = {}) {
      if (kid !== undefined && kid !== null && !(typeof kid === 'string' && KID_RE.test(kid))) throw fail('self', 'bad kid', 'E_BADPARAM');
      return call('self', { method: 'POST', path: '/devices/self', json: kid === undefined ? {} : { kid }, write: true });
    },
    async removeSelf() {
      if (!usable) throw fail('removeSelf', TEXT.nocred, 'E_AUTH', { nocred: true });
      return call('removeSelf', { method: 'DELETE', path: `/devices/${c.id}`, write: true });
    },
    /** GET /healthz next to base (no credential, never latched) → {ok, relay, sync, …}. */
    async healthz() {
      return call('healthz', { method: 'GET', url: healthzUrl(root), noAuth: true });
    },
  };
}
