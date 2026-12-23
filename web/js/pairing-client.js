// Pairing by code (PROTOCOL §10.13), the client side shared by the phone app (pair.js) and the desktop
// app's "Add a PC" (wb/pcs.js):
//
//   normalizeCode / formatCode   the one-time code: 10 Crockford base32 characters, shown XXXXX-XXXXX
//   pairTag                      first 32 hex of sha256("termpocket-pair\n" + code): the relay routes
//                                /ws?pair=<tag> to the PC that shows the code (the code never reaches
//                                proxy logs)
//   parsePairLink                "https://h/?m=ID#pair=CODE", "wss://h/ws?m=ID", "h", "https://h"
//   pairSocketUrl                the /ws URL to exchange a code on (?m= when the PC is known, else ?pair=)
//   exchangeCode                 pair.exchange as the first frame on /ws → the device token
//
// No DOM access: the agent's unit tests import this file in Node. SHA-256 uses crypto.subtle when the
// page has it, else a small pure-JS implementation (plain-http LAN pages have no crypto.subtle).

export const CODE_ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
export const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;
export const DEVICE_ID_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}$/;
export const DEVICE_TOKEN_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}$/;

const CODE_RE = /^[0-9A-HJKMNP-TV-Z]{10}$/;
const TAG_PREFIX = 'termpocket-pair\n';
const ROUTE_KINDS = new Set(['tailscale', 'relay', 'manual']);
const SERVER_CODES = new Set(['E_PAIR', 'E_DENIED', 'E_BUSY', 'E_BADPARAM']);

/**
 * A failed exchange. `code` is one of E_PAIR E_DENIED E_BUSY E_BADPARAM (from the PC) or, decided
 * here, E_OLDPC (the PC has no pairing codes) E_NOROUTE (network) E_UNKNOWNCODE (relay: no PC shows
 * that code, close 4404) E_OFFLINE (relay: PC offline, close 4503) E_TIMEOUT; E_CANCELLED only when
 * the caller aborted through `signal`.
 */
export class PairError extends Error {
  constructor(code, message) {
    super(message);
    this.name = 'PairError';
    this.code = code;
  }
}

/* ------------------------------------------------------------------ codes */

/**
 * The code typed or scanned → its 10 canonical characters, or null. Uppercase; "-" and spaces
 * removed; O→0, I→1, L→1 (PROTOCOL §10.13).
 */
export function normalizeCode(text) {
  if (typeof text !== 'string' && typeof text !== 'number') return null;
  const s = String(text).toUpperCase().replace(/[-\s]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1');
  return CODE_RE.test(s) ? s : null;
}

/** 'XXXXXXXXXX' → 'XXXXX-XXXXX' (any input is normalised first; an invalid one is returned as is). */
export function formatCode(code) {
  const c = normalizeCode(code);
  if (!c) return String(code ?? '');
  return `${c.slice(0, 5)}-${c.slice(5)}`;
}

/* ------------------------------------------------------------------ SHA-256 */

const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

const rotr = (x, n) => (x >>> n) | (x << (32 - n));

const utf8 = (text) => new TextEncoder().encode(text);

const toHex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');

/** SHA-256 of a UTF-8 string → 64 hex characters, in plain JavaScript (FIPS 180-4). */
export function sha256HexJs(text) {
  const bytes = utf8(String(text));
  const len = bytes.length;
  const total = Math.ceil((len + 9) / 64) * 64;
  const buf = new Uint8Array(total);
  buf.set(bytes);
  buf[len] = 0x80;
  const dv = new DataView(buf.buffer);
  dv.setUint32(total - 8, Math.floor(len / 0x20000000));
  dv.setUint32(total - 4, (len * 8) >>> 0);
  const H = new Uint32Array([0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19]);
  const W = new Uint32Array(64);
  for (let off = 0; off < total; off += 64) {
    for (let i = 0; i < 16; i++) W[i] = dv.getUint32(off + i * 4);
    for (let i = 16; i < 64; i++) {
      const w15 = W[i - 15];
      const w2 = W[i - 2];
      const s0 = rotr(w15, 7) ^ rotr(w15, 18) ^ (w15 >>> 3);
      const s1 = rotr(w2, 17) ^ rotr(w2, 19) ^ (w2 >>> 10);
      W[i] = (W[i - 16] + s0 + W[i - 7] + s1) | 0;
    }
    let a = H[0]; let b = H[1]; let c = H[2]; let d = H[3];
    let e = H[4]; let f = H[5]; let g = H[6]; let hh = H[7];
    for (let i = 0; i < 64; i++) {
      const S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      const ch = (e & f) ^ (~e & g);
      const t1 = (hh + S1 + ch + K[i] + W[i]) | 0;
      const S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) | 0;
      hh = g; g = f; f = e; e = (d + t1) | 0;
      d = c; c = b; b = a; a = (t1 + t2) | 0;
    }
    H[0] += a; H[1] += b; H[2] += c; H[3] += d;
    H[4] += e; H[5] += f; H[6] += g; H[7] += hh;
  }
  const out = new Uint8Array(32);
  const odv = new DataView(out.buffer);
  for (let i = 0; i < 8; i++) odv.setUint32(i * 4, H[i]);
  return toHex(out);
}

/**
 * The relay's routing tag of a code: the first 32 hex characters of sha256("termpocket-pair\n" + code).
 * `subtle` defaults to crypto.subtle; pass null to force the pure-JS fallback (tests).
 */
export async function pairTag(code, { subtle = globalThis.crypto && globalThis.crypto.subtle } = {}) {
  const c = normalizeCode(code);
  if (!c) throw new PairError('E_BADPARAM', 'That is not a pairing code (10 letters and digits, like 7KQ2M-X9PDA).');
  const text = TAG_PREFIX + c;
  if (subtle && typeof subtle.digest === 'function') {
    try {
      const digest = await subtle.digest('SHA-256', utf8(text));
      return toHex(new Uint8Array(digest)).slice(0, 32);
    } catch { /* fall through to the JS implementation */ }
  }
  return sha256HexJs(text).slice(0, 32);
}

/* ------------------------------------------------------------------ links and socket URLs */

const SCHEME_RE = /^[a-z][a-z0-9+.-]*:\/\//i;
const ORIGIN_PROTO = { 'https:': 'https:', 'http:': 'http:', 'wss:': 'https:', 'ws:': 'http:' };

/**
 * A pairing link, a PC address or a socket URL → {origin, machineId?, code?} or null.
 *   "https://pc.example.com/?m=ID#pair=7KQ2M-X9PDA" → {origin:"https://pc.example.com", machineId, code}
 *   "wss://pc.example.com/ws?m=ID"                  → {origin:"https://pc.example.com", machineId}
 *   "pc.example.com", "https://pc.example.com"      → {origin:"https://pc.example.com"}
 * A plain host gets https:// unless it is loopback, an IP address or a one-label LAN name (http://).
 * Only the origin of the address is kept (no path); `code` is normalised.
 */
export function parsePairLink(text) {
  let s = String(text ?? '').trim();
  if (!s || /\s/.test(s)) return null;
  if (!SCHEME_RE.test(s)) {
    const host = s.split(/[/?#]/)[0].toLowerCase();
    const local = /^(?:localhost|\d{1,3}(?:\.\d{1,3}){3}|\[[0-9a-f:.]+\]|[^.:[\]]+)(?::\d+)?$/.test(host);
    s = `${local ? 'http' : 'https'}://${s}`;
  }
  let u;
  try { u = new URL(s); } catch { return null; }
  const proto = ORIGIN_PROTO[u.protocol];
  if (!proto || !u.hostname || u.username || u.password) return null;
  const out = { origin: `${proto}//${u.host}` };
  const m = u.searchParams.get('m');
  if (m && MACHINE_RE.test(m)) out.machineId = m;
  const pm = /(?:^#|[&?])pair=([^&]+)/.exec(u.hash || '');
  if (pm) {
    let raw = pm[1];
    try { raw = decodeURIComponent(raw); } catch { /* keep it */ }
    const code = normalizeCode(raw);
    if (code) out.code = code;
  }
  return out;
}

/**
 * The socket to exchange a code on: "wss://h/ws?m=<machineId>" when the PC is known (a scanned link),
 * else "wss://h/ws?pair=<tag>" (a typed code: the relay finds the PC that shows it; an engine ignores
 * the query). `origin` may be any address parsePairLink accepts; http → ws, https → wss.
 */
export async function pairSocketUrl(origin, { machineId, code } = {}) {
  const link = parsePairLink(origin);
  if (!link) throw new PairError('E_NOROUTE', `“${String(origin ?? '')}” is not a valid address.`);
  const proto = link.origin.startsWith('https:') ? 'wss:' : 'ws:';
  const base = `${proto}//${link.origin.slice(link.origin.indexOf('//') + 2)}/ws`;
  if (typeof machineId === 'string' && MACHINE_RE.test(machineId)) return `${base}?m=${encodeURIComponent(machineId)}`;
  if (normalizeCode(code)) return `${base}?pair=${await pairTag(code)}`;
  return base;
}

/* ------------------------------------------------------------------ the exchange */

// eslint-disable-next-line no-control-regex
const cleanName = (v) => (typeof v === 'string' ? v.replace(/[\u0000-\u001f\u007f]/g, '').trim().slice(0, 64) : '');

function routesOf(list) {
  if (!Array.isArray(list)) return [];
  return list
    .filter((r) => r && typeof r === 'object' && ROUTE_KINDS.has(r.kind) && typeof r.url === 'string' && r.url.length <= 300)
    .map((r) => ({ kind: r.kind, url: r.url }));
}

/** The exchange's result frame → the documented shape, or null when it is not a pairing result. */
function resultOf(r) {
  if (!r || typeof r !== 'object' || typeof r.token !== 'string' || !DEVICE_TOKEN_RE.test(r.token)) return null;
  const fromToken = r.token.slice(0, r.token.indexOf('.'));
  return {
    deviceId: typeof r.deviceId === 'string' && DEVICE_ID_RE.test(r.deviceId) ? r.deviceId : fromToken,
    token: r.token,
    machineId: typeof r.machineId === 'string' && MACHINE_RE.test(r.machineId) ? r.machineId : null,
    name: cleanName(r.name),
    scope: r.scope === 'view' ? 'view' : 'full',
    routes: routesOf(r.routes),
  };
}

function closeError(code, reason, { opened, waiting }) {
  const why = String(reason || '');
  if (code === 4404) return new PairError('E_UNKNOWNCODE', 'No PC on that relay is showing this code. Check the code, or make a new one on the PC.');
  if (code === 4503) {
    return new PairError('E_OFFLINE', /unknown/i.test(why)
      ? 'The relay does not know that PC. Start TermPocket on it and try again.'
      : 'That PC is offline. Start TermPocket on it (or wake it) and try again.');
  }
  if (code === 4429) return new PairError('E_BUSY', 'Too many failed attempts from this network. Wait a few minutes and try again.');
  if (code === 4403) return new PairError('E_DENIED', 'the PC did not allow this device');
  if (code === 4401) {
    if (/^unauthorized$/i.test(why)) return new PairError('E_OLDPC', 'That PC runs an older TermPocket without pairing codes.');
    if (/timeout/i.test(why)) return new PairError('E_TIMEOUT', 'The PC did not answer in time. Try again.');
    return new PairError('E_PAIR', 'the pairing code is wrong or has expired');
  }
  if (!opened) return new PairError('E_NOROUTE', 'Cannot reach the PC at that address.');
  return new PairError('E_NOROUTE', waiting
    ? 'The connection to the PC was lost while waiting for approval.'
    : 'The connection closed before the PC answered.');
}

/**
 * Exchanges a code for a device token: opens `url`, sends pair.exchange {code, name, kind, client} as
 * the first frame, reports pair.waiting through onWaiting({pc, expires}) while the PC asks its user,
 * and resolves with {deviceId, token, machineId, name, scope, routes}. Rejects with a PairError.
 *   kind    'computer' | 'phone' | 'browser'
 *   client  defaults to 'desktop' for a computer, else 'pwa'
 *   signal  optional AbortSignal (rejects with E_CANCELLED)
 */
export function exchangeCode({
  url, code, name, kind, onWaiting, timeoutMs = 150000, WebSocketImpl = globalThis.WebSocket, client, signal,
} = {}) {
  return new Promise((resolve, reject) => {
    const c = normalizeCode(code);
    if (!c) { reject(new PairError('E_BADPARAM', 'That is not a pairing code (10 letters and digits, like 7KQ2M-X9PDA).')); return; }
    if (typeof WebSocketImpl !== 'function') { reject(new PairError('E_NOROUTE', 'This browser cannot open a connection to the PC.')); return; }
    if (signal && signal.aborted) { reject(new PairError('E_CANCELLED', 'Pairing was cancelled.')); return; }
    const deviceKind = kind === 'computer' || kind === 'phone' ? kind : 'browser';
    let ws;
    try {
      ws = new WebSocketImpl(url);
    } catch (err) {
      reject(new PairError('E_NOROUTE', `Cannot connect to the PC: ${(err && err.message) || err}`));
      return;
    }
    let done = false;
    let opened = false;
    let waiting = false;
    const onAbort = () => finish(new PairError('E_CANCELLED', 'Pairing was cancelled.'));
    const timer = setTimeout(() => finish(new PairError('E_TIMEOUT', 'The PC did not answer in time. Try again.')), timeoutMs);
    if (signal && typeof signal.addEventListener === 'function') signal.addEventListener('abort', onAbort, { once: true });

    function finish(err, result) {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (signal && typeof signal.removeEventListener === 'function') signal.removeEventListener('abort', onAbort);
      ws.onopen = null;
      ws.onmessage = null;
      ws.onerror = null;
      ws.onclose = null;
      try { if (ws.readyState === 0 || ws.readyState === 1) ws.close(1000); } catch { /* ignore */ }
      if (err) reject(err);
      else resolve(result);
    }

    ws.onopen = () => {
      opened = true;
      const p = {
        code: formatCode(c),
        name: cleanName(name) || (deviceKind === 'computer' ? 'Computer' : deviceKind === 'phone' ? 'Phone' : 'Browser'),
        kind: deviceKind,
        client: typeof client === 'string' && client ? client : deviceKind === 'computer' ? 'desktop' : 'pwa',
      };
      try {
        ws.send(JSON.stringify({ t: 'req', id: 1, m: 'pair.exchange', p }));
      } catch (err) {
        finish(new PairError('E_NOROUTE', `Cannot talk to the PC: ${(err && err.message) || err}`));
      }
    };
    ws.onmessage = (e) => {
      if (typeof e.data !== 'string') return;
      let msg;
      try { msg = JSON.parse(e.data); } catch { return; }
      if (!msg || typeof msg !== 'object') return;
      if (msg.t === 'evt' && msg.ev === 'pair.waiting') {
        waiting = true;
        const w = msg.p && typeof msg.p === 'object' ? msg.p : {};
        const expires = Number(w.expires);
        try {
          if (typeof onWaiting === 'function') onWaiting({ pc: cleanName(w.pc), expires: Number.isFinite(expires) ? expires : null });
        } catch (err) { console.error('[termpocket] onWaiting failed', err); }
        return;
      }
      if (msg.t !== 'res' || msg.id !== 1) return;
      if (msg.ok) {
        const r = resultOf(msg.r);
        if (r) finish(null, r);
        else finish(new PairError('E_OLDPC', 'That PC answered with something this version of TermPocket does not understand.'));
        return;
      }
      const e2 = typeof msg.e === 'string' && msg.e ? msg.e : 'pairing failed';
      if (/first message must be auth/i.test(e2)) {
        finish(new PairError('E_OLDPC', 'That PC runs an older TermPocket without pairing codes.'));
      } else {
        finish(new PairError(SERVER_CODES.has(msg.code) ? msg.code : 'E_PAIR', e2));
      }
    };
    ws.onerror = () => { /* a close event follows */ };
    ws.onclose = (e) => finish(closeError(e && e.code, e && e.reason, { opened, waiting }));
  });
}
