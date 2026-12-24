// Pairing by code (PROTOCOL.md §10.13): one-time codes, the pre-auth `pair.exchange`, approval on this PC,
// and the managed `/pair` page.
//
// A code is 10 Crockford base32 characters (50 bits), shown XXXXX-XXXXX, valid 10 minutes, at most 3 live,
// usable once; 10 wrong codes void every live code. A matching `pair.exchange` becomes a request that waits
// (≤ 120 s, ≤ 3 at a time) until the user answers on this PC (`decide`: the host's dialog through stdin, or
// `pair.approve` from a local window); only an Allow mints a device token. Sessions and requests live in
// memory only: an engine restart voids them all.
//
// The relay learns only a tag of each live code (first 32 hex of sha256("termpocket-pair\n" + code)), so a
// device that knows nothing but the relay's address can reach this PC with /ws?pair=<tag>.
//
// Nothing here logs a code, a token or a pairing link; `onSecret` hands them to the log ring's redaction.

import crypto from 'node:crypto';
import { createRequire } from 'node:module';
import { cleanDevice, codedError, KINDS, MAX_DEVICES } from './devices.js';

const require = createRequire(import.meta.url);

export const CODE_ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const CODE_RE = /^[0-9A-HJKMNP-TV-Z]{10}$/;
const MAX_LIVE_CODES = 3;
const MAX_PENDING = 3;
const MAX_MISSES = 10;
/** /pair reuses the newest unused code while it has at least this much time left. */
const PAGE_REUSE_MS = 120_000;

export const E_PAIR_WRONG = 'the pairing code is wrong or has expired';
export const E_PAIR_USED = 'this pairing code was already used: if this was not you, press Deny on the PC';
export const E_PAIR_GONE = 'that request is no longer waiting';
export const E_DENIED_NO = 'the PC did not allow this device';
export const E_DENIED_TIMEOUT = 'nobody answered on the PC within 2 minutes';

/**
 * Typed or scanned code → the 10 canonical characters, or null. Uppercase; `-` and white space removed;
 * O→0, I and L→1.
 */
export function normalizeCode(text) {
  if (typeof text !== 'string' || text.length > 64) return null;
  const s = text.toUpperCase().replace(/[-\s]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1');
  return CODE_RE.test(s) ? s : null;
}

/** 'XXXXX-XXXXX' */
export function formatCode(code) {
  return `${code.slice(0, 5)}-${code.slice(5)}`;
}

/** The relay rendezvous tag of a (normalised) code: first 32 hex of sha256("termpocket-pair\n" + code). */
export function pairTag(code) {
  return crypto.createHash('sha256').update(`termpocket-pair\n${code}`, 'utf8').digest('hex').slice(0, 32);
}

function codeHash(code) {
  return crypto.createHash('sha256').update(`termpocket-code\n${code}`, 'utf8').digest();
}

function newCode() {
  let s = '';
  for (let i = 0; i < 10; i++) s += CODE_ALPHABET[crypto.randomInt(32)];
  return s;
}

export function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c]);
}

/** Render a QR code as an SVG string using qrcode-terminal's bundled encoder (no extra deps); '' on failure. */
export function qrSvg(text) {
  try {
    const QRCode = require('qrcode-terminal/vendor/QRCode');
    const QRErrorCorrectLevel = require('qrcode-terminal/vendor/QRCode/QRErrorCorrectLevel');
    const qr = new QRCode(-1, QRErrorCorrectLevel.M);
    qr.addData(text);
    qr.make();
    const n = qr.getModuleCount();
    const quiet = 4;
    const size = n + quiet * 2;
    let d = '';
    for (let r = 0; r < n; r++) {
      for (let c = 0; c < n; c++) {
        if (qr.isDark(r, c)) d += `M${c + quiet} ${r + quiet}h1v1h-1z`;
      }
    }
    return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 ${size} ${size}" shape-rendering="crispEdges" width="280" height="280"><rect width="${size}" height="${size}" fill="#fff"/><path d="${d}" fill="#000"/></svg>`;
  } catch {
    return '';
  }
}

const hhmm = (ms) => {
  const d = new Date(ms);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
};

const noop = () => {};

/**
 * @param {object} opts
 * @param {object} opts.devices                  the device store (devices.js)
 * @param {object} [opts.log]
 * @param {string} [opts.hostname]               this PC's name (shown to the new device)
 * @param {string|null} [opts.machineId]
 * @param {() => object[]} [opts.routes]         [{kind, url}] this PC can be reached on
 * @param {() => string|null} [opts.linkBase]    https origin for the QR link (relay 1.1, Tailscale, publicUrl)
 * @param {() => boolean} [opts.relayOld]        the relay is older than 1.1 (the page says so)
 * @param {() => string[]} [opts.lanUrls]        http://<LAN address>:<port> when the agent listens on the LAN
 * @param {(obj: object) => void} [opts.onLine]          managed stdout line
 * @param {(ev: string, p: object) => void} [opts.onLocalEvent]   event to this PC's own clients
 * @param {(tags: string[]) => void} [opts.setPairTags]  relay rendezvous tags of the live unused codes
 * @param {(s: string) => void} [opts.onSecret]          log-ring redaction
 * @param {() => number} [opts.now]
 * @param {number} [opts.approvalMs]
 * @param {number} [opts.codeMs]
 */
export function createPairing({
  devices,
  log,
  hostname = '',
  machineId = null,
  routes = () => [],
  linkBase = () => null,
  relayOld = () => false,
  lanUrls = () => [],
  onLine = noop,
  onLocalEvent = noop,
  setPairTags = noop,
  onSecret = noop,
  now = Date.now,
  approvalMs = 120_000,
  codeMs = 600_000,
} = {}) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  /** Code sessions, oldest first: {pairId, code, codeHash, tag, createdAt, expiresAt, misses, used} */
  let sessions = [];
  /** req → {request: PairRequest, finish(kind, value), timer} */
  const requests = new Map();
  let lastTags = '';
  let disposed = false;
  /** One timer per code: drops it from the relay's tags when it expires (nothing else may happen meanwhile). */
  const expiryTimers = new Set();

  const call = (fn, ...args) => {
    try {
      fn(...args);
    } catch (err) {
      logger.warn(`pairing hook failed: ${err.message}`);
    }
  };

  /** Drop expired and burned sessions; tell the relay when the set of live unused tags changed. */
  function prune() {
    const t = now();
    sessions = sessions.filter((s) => s.expiresAt > t && s.misses < MAX_MISSES);
    publishTags();
  }

  function liveTags() {
    const t = now();
    return sessions.filter((s) => !s.used && s.expiresAt > t && s.misses < MAX_MISSES).map((s) => s.tag);
  }

  function publishTags(force = false) {
    const tags = liveTags();
    const key = tags.join(',');
    if (!force && key === lastTags) return;
    lastTags = key;
    call(setPairTags, tags);
  }

  function routeList() {
    try {
      const r = routes();
      return Array.isArray(r) ? r.filter((x) => x && typeof x.kind === 'string' && typeof x.url === 'string').map((x) => ({ kind: x.kind, url: x.url })) : [];
    } catch {
      return [];
    }
  }

  function base() {
    try {
      const b = linkBase();
      return typeof b === 'string' && b ? b.replace(/\/+$/, '') : null;
    } catch {
      return null;
    }
  }

  function describe(s) {
    const b = base();
    const m = typeof machineId === 'string' && machineId ? `?m=${encodeURIComponent(machineId)}` : '';
    return {
      pairId: s.pairId,
      code: formatCode(s.code),
      expiresAt: s.expiresAt,
      machineId: machineId ?? null,
      name: hostname,
      routes: routeList(),
      link: b ? `${b}/${m}#pair=${s.code}` : null,
    };
  }

  function begin({ scope } = {}) {
    if (disposed) throw codedError('pairing is not available', 'E_BUSY');
    if (scope === 'view') throw codedError('view-only pairing is not available yet', 'E_BADPARAM');
    if (scope !== undefined && scope !== null && scope !== 'full') throw codedError('missing or invalid parameter: scope', 'E_BADPARAM');
    prune();
    const t = now();
    let code = newCode();
    while (sessions.some((s) => s.code === code)) code = newCode();
    const s = {
      pairId: `pp_${crypto.randomBytes(9).toString('base64url')}`,
      code,
      codeHash: codeHash(code),
      tag: pairTag(code),
      createdAt: t,
      expiresAt: t + codeMs,
      misses: 0,
      used: false,
    };
    call(onSecret, code);
    call(onSecret, formatCode(code));
    sessions.push(s);
    while (sessions.length > MAX_LIVE_CODES) sessions.shift();
    publishTags();
    const timer = setTimeout(() => {
      expiryTimers.delete(timer);
      if (!disposed) prune();
    }, codeMs + 50);
    timer.unref?.();
    expiryTimers.add(timer);
    logger.info(`pairing code created (valid until ${hhmm(s.expiresAt)})`);
    return describe(s);
  }

  function pageSession({ fresh = false } = {}) {
    prune();
    if (!fresh) {
      const t = now();
      for (let i = sessions.length - 1; i >= 0; i--) {
        const s = sessions[i];
        if (!s.used && s.expiresAt - t >= PAGE_REUSE_MS) return describe(s);
      }
    }
    return begin({});
  }

  function pendingList() {
    return [...requests.values()].map((r) => ({ ...r.request }));
  }

  function done(request, result, extra = {}) {
    const line = { t: 'pair.done', req: request.req, result, ...(extra.deviceId ? { deviceId: extra.deviceId } : {}) };
    call(onLine, line);
    call(onLocalEvent, 'pair.done', { req: request.req, result, ...(extra.deviceId ? { deviceId: extra.deviceId } : {}), name: extra.name ?? request.name });
    logger.info(`pairing request ${request.req} (${request.name}): ${result}`);
  }

  /**
   * The pre-auth exchange (§2.4 rules 3–7; the frames, the limiter and the code format are server.js's).
   * socketCtx = {via, ip, onWaiting(payload), closed: Promise, isOpen?(): boolean}.
   * Resolves {deviceId, token, machineId, name, scope, routes}; rejects Error with `code`
   * (E_PAIR / E_DENIED / E_BUSY / E_BADPARAM). `err.failure === true` marks a wrong code (a failed auth).
   */
  function exchange(p, socketCtx = {}) {
    return new Promise((resolve, reject) => {
      if (disposed) return reject(codedError('pairing is not available', 'E_BUSY'));
      const params = p && typeof p === 'object' ? p : {};
      const code = normalizeCode(params.code);
      if (!code) return reject(codedError('missing or invalid parameter: code', 'E_BADPARAM'));
      const name = cleanDevice(params.name);
      if (!name) return reject(codedError('missing or invalid parameter: name', 'E_BADPARAM'));
      const kind = KINDS.has(params.kind) ? params.kind : 'browser';

      prune();
      const hash = codeHash(code);
      let hit = null;
      // Compare against every session (no early exit).
      for (const s of sessions) {
        if (crypto.timingSafeEqual(s.codeHash, hash) && !hit) hit = s;
      }
      if (!hit) {
        for (const s of sessions) s.misses += 1;
        const burned = sessions.filter((s) => s.misses >= MAX_MISSES).length;
        if (burned) logger.warn(`${burned} pairing code(s) voided after ${MAX_MISSES} wrong codes`);
        prune();
        return reject(Object.assign(codedError(E_PAIR_WRONG, 'E_PAIR'), { failure: true }));
      }
      if (hit.used) return reject(codedError(E_PAIR_USED, 'E_PAIR'));
      if (requests.size >= MAX_PENDING) return reject(codedError('too many pairing requests are waiting: answer them on the PC first', 'E_BUSY'));
      if (devices && devices.size >= MAX_DEVICES) return reject(codedError(`too many paired devices (${MAX_DEVICES}): revoke one first`, 'E_BUSY'));

      hit.used = true;
      publishTags();
      const via = ['local', 'direct', 'tailscale', 'relay'].includes(socketCtx.via) ? socketCtx.via : 'direct';
      // Printable ASCII without spaces (the desktop host drops a `pair.request` line with anything else).
      const ip = typeof socketCtx.ip === 'string' ? socketCtx.ip.replace(/[^\x21-\x7e]/g, '').slice(0, 64) : '';
      const request = { req: `r_${crypto.randomBytes(12).toString('base64url')}`, name, kind, via, ip, expires: now() + approvalMs };

      let settled = false;
      const entry = { request, timer: null, finish: null };
      const finish = (outcome, allowed) => {
        if (settled) return null;
        settled = true;
        clearTimeout(entry.timer);
        requests.delete(request.req);
        if (outcome === 'decided' && allowed) {
          if (typeof socketCtx.isOpen === 'function' && !socketCtx.isOpen()) {
            done(request, 'cancelled');
            reject(codedError('the pairing request was cancelled', 'E_DENIED'));
            return null;
          }
          let minted;
          try {
            minted = devices.mint({ name, kind, via });
          } catch (err) {
            logger.error(`pairing request ${request.req}: cannot add the device: ${err.message}`);
            done(request, 'denied');
            reject(err.code ? err : codedError(err.message, 'E_BUSY'));
            return 'denied';
          }
          call(onSecret, minted.token);
          done(request, 'allowed', { deviceId: minted.device.id, name: minted.device.name });
          call(onLocalEvent, 'devices.changed', {});
          resolve({ deviceId: minted.device.id, token: minted.token, machineId: machineId ?? null, name: hostname, scope: 'full', routes: routeList() });
          return 'allowed';
        }
        if (outcome === 'decided') {
          done(request, 'denied');
          reject(codedError(E_DENIED_NO, 'E_DENIED'));
          return 'denied';
        }
        if (outcome === 'expired') {
          done(request, 'expired');
          reject(codedError(E_DENIED_TIMEOUT, 'E_DENIED'));
          return null;
        }
        done(request, 'cancelled');
        reject(codedError('the pairing request was cancelled', 'E_DENIED'));
        return null;
      };
      entry.finish = finish;
      entry.timer = setTimeout(() => finish('expired'), approvalMs);
      entry.timer.unref?.();
      requests.set(request.req, entry);
      if (socketCtx.closed && typeof socketCtx.closed.then === 'function') {
        socketCtx.closed.then(
          () => finish('cancelled'),
          () => finish('cancelled'),
        );
      }

      if (typeof socketCtx.onWaiting === 'function') call(socketCtx.onWaiting, { pc: hostname, expires: request.expires });
      call(onLine, { t: 'pair.request', ...request });
      call(onLocalEvent, 'pair.pending', { ...request });
      logger.info(`pairing request ${request.req}: ${name} (${kind}) via ${via}${ip ? ` from ${ip}` : ''}`);
    });
  }

  /** The user's answer (`by` is for the log). First call wins: 'allowed' | 'denied', or null when not waiting. */
  function decide(req, allow, by = 'user') {
    const entry = typeof req === 'string' ? requests.get(req) : undefined;
    if (!entry) return null;
    logger.info(`pairing request ${req}: ${allow ? 'allow' : 'deny'} from ${by}`);
    return entry.finish('decided', allow === true);
  }

  function renderPage(session, { legacyEnabled = true } = {}) {
    const link = session && session.link ? session.link : null;
    const svg = link ? qrSvg(link) : '';
    const list = Array.isArray(session?.routes) ? session.routes : [];
    const label = { relay: 'Relay', tailscale: 'Tailscale', manual: 'Address' };
    const routeLines = list.map((r) => `<li>${escapeHtml(label[r.kind] ?? r.kind)}: ${escapeHtml(r.url)}</li>`).join('');
    let lan = [];
    try {
      lan = (lanUrls() || []).filter((u) => typeof u === 'string' && u);
    } catch {
      lan = [];
    }
    const old = (() => {
      try {
        return relayOld() === true;
      } catch {
        return false;
      }
    })();
    const reach = link
      ? ''
      : `<p class="warn">Set up Tailscale or your relay so phones can reach this PC${lan.length ? `; computers on this network can use ${lan.map((u) => escapeHtml(u)).join(' or ')}` : ''}.</p>`;
    const oldNote = old ? '<p class="warn">Update your relay (docs/relay.md) to pair phones through it.</p>' : '';
    const legacyNote = legacyEnabled
      ? '<p class="note">Phones paired earlier keep working (legacy pairing). Manage devices on the Welcome page › Devices.</p>'
      : '<p class="note">Legacy pairing is turned off: phones paired with the old link must pair again with a code. Manage devices on the Welcome page › Devices.</p>';
    return `<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>Pair a device</title>
<style>
  :root{color-scheme:dark light}
  body{margin:0;font:16px/1.5 system-ui,sans-serif;background:#111418;color:#e8eaed;display:flex;justify-content:center}
  main{max-width:560px;padding:24px 16px}
  h1{font-size:22px;margin:0 0 8px}
  .code{font:600 40px/1.2 ui-monospace,SFMono-Regular,Consolas,monospace;letter-spacing:.08em;margin:12px 0;user-select:all}
  .qr{background:#fff;padding:12px;border-radius:12px;display:inline-block;margin:12px 0}
  code{display:block;word-break:break-all;background:#1d2228;padding:12px;border-radius:8px;user-select:all}
  ul{padding-left:20px}
  a{color:#8ab4f8}
  p.note{color:#9aa0a6;font-size:14px}
  p.warn{color:#fdd663;font-size:14px}
</style></head>
<body><main>
<h1>Pair a device</h1>
<div class="code">${escapeHtml(session?.code ?? '')}</div>
<p>Valid until ${escapeHtml(hhmm(session?.expiresAt ?? now()))}. Each code works once.</p>
${svg ? `<div class="qr">${svg}</div>` : ''}
${link ? `<code>${escapeHtml(link)}</code>` : ''}
${reach}${oldNote}
${routeLines ? `<ul>${routeLines}</ul>` : ''}
<p><a href="/pair?new=1">New code</a></p>
<p class="note">On the phone: scan the code. On another computer: TermPocket › Welcome › PCs › Add a PC, then type the address of your relay (or this PC's Tailscale name) and this code.</p>
<p class="note">TermPocket asks you on this PC before the device is added.</p>
<p class="note">If you start TermPocket from the phone's home screen, open it there and type the code (a scanned link opens the browser, which keeps its own pairing).</p>
${legacyNote}
</main></body></html>`;
  }

  return {
    begin,
    pageSession,
    exchange,
    decide,
    pending: pendingList,
    /** Relay tags of the live unused codes (re-sent when the relay client restarts). */
    liveTags,
    /** Push the current tags to the relay again (after a relay client restart). */
    republish() {
      publishTags(true);
    },
    /**
     * Apply the clock now (the engine's `test.clock` control line under --test, m67-spec §11.6): drop expired
     * codes and expire the waiting requests whose window has passed. The timers do the same in real time.
     */
    tick() {
      if (disposed) return;
      prune();
      const t = now();
      for (const entry of [...requests.values()]) if (entry.request.expires <= t) entry.finish('expired');
    },
    renderPage,
    dispose() {
      if (disposed) return;
      disposed = true;
      for (const t of expiryTimers) clearTimeout(t);
      expiryTimers.clear();
      for (const entry of [...requests.values()]) entry.finish('cancelled');
      requests.clear();
      sessions = [];
    },
  };
}
