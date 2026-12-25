// The encrypted formats of the server copy in the browser (always-on step 3, C9): the JS port of the parts
// of crates/tp-services synckey.rs / syncfmt.rs that a browser needs. Byte for byte the same as the Rust
// code (agent/test/syncfmt-web.test.mjs checks the Rust vectors):
//
//   keys      K (16 bytes, typed as the 28-character sync code) → two non-extractable CryptoKeys: `k`
//             (HKDF, the input of every per-object key) and `index` (HMAC-SHA256 with K_index =
//             HKDF-SHA256(salt "termpocket-sync v1", K, info "index", 32)); kid = HMAC(K_index, "kid")[0..8].
//   ids       vault tags hex(HMAC(K_index, label))[0..32]; object ids hex(HMAC(K_index, "obj\n"+O+"\n"+C+"\n"+i)).
//   objects   'TPO1' (48-byte header) + AES-256-GCM, AAD = header + object id; one chunk of a blob.
//   vault     'TPV1' (32-byte header) + AES-256-GCM, AAD = header + "tp-vault-v1\n" + tag; a ref body.
//             Key and nonce of both: HKDF-SHA256(salt, K, info, 44 bytes) = 32 key bytes + 12 nonce bytes.
//   codec     0 = stored, 1 = raw deflate (RFC 1951); 2 = a newer TermPocket (refused with data.newer).
//
// Pure: no DOM, no storage and no network at import or later. Uses globalThis.crypto.subtle,
// CompressionStream and DecompressionStream ('deflate-raw') when called. Errors are SyncFmtError
// {code, data}: E_SYNC_DAMAGED (data.newer for codec 2) | E_SYNC_KEY {kid} | E_BADPARAM | E_TOOBIG |
// E_UNSUPPORTED.
//
// Not ported (cut from v1): TPR1 records, root/remote tags, normRemote, stream and worktree ids, pin set
// bodies. The receiver checks follow syncfmt.rs open_chunk / open_vault in Rust's order.

import { CODE_ALPHABET } from '../pairing-client.js';
import { normalizeAnyCode, splitCode, decodeSyncCode, SYNC_LEN, kidText } from './sync.js';

export const C = Object.freeze({
  /** Chunk size of the live path and the largest a relay allows: 1 MiB − 1024. */
  LIVE_CHUNK: 1_047_552,
  /** The smallest chunk a receiver accepts: 64 KiB − 1024. */
  CHUNK_MIN: 64_512,
  OBJ_HEADER: 48,
  VAULT_HEADER: 32,
  GCM_TAG: 16,
  /** Sealed bytes of one vault ref body (relay limit). */
  VAULT_BODY_MAX: 65_536,
  /** The same as base64url characters. */
  VAULT_CHARS_MAX: Math.ceil((65_536 * 4) / 3),
  /** A vault body never inflates to more than this. */
  JSON_INFLATE_CAP: 4 * 1024 * 1024,
  /** The largest blob the browser joins in memory (a manifest of a big tree, a bundle). */
  BLOB_MAX: 32 * 1024 * 1024,
  /** Object ids and pin sets of one ref (relay limits). */
  OBJS_MAX: 256,
  PINS_MAX: 16,
  SYNC_LEN,
});

/** Error texts (plain, short English: shown to the user as they are). */
export const TEXT = Object.freeze({
  damaged: 'This part of the server copy was damaged or changed on your server. It was not used.',
  newer: 'This part of the server copy was made by a newer TermPocket. Update TermPocket on your computers.',
  empty: 'Type the sync code.',
  incomplete: 'A sync code has 28 letters and digits (7 groups of 4).',
  typo: 'That sync code has a typo. Check each group and try again.',
  pairing: 'That is a pairing code. Use Menu › Computers › Add a computer…',
  noCrypto: 'This browser has no Web Crypto here (it needs a secure https address).',
  noStreams: 'This browser cannot pack or unpack compressed data.',
  tooBig: 'This is too large for the server copy.',
});

export class SyncFmtError extends Error {
  constructor(code, message, data) {
    super(message);
    this.name = 'SyncFmtError';
    this.code = code;
    if (data !== undefined) this.data = data;
  }
}

const OBJ_MAGIC = [0x54, 0x50, 0x4f, 0x31]; // TPO1
const VAULT_MAGIC = [0x54, 0x50, 0x56, 0x31]; // TPV1
const INDEX_SALT = 'termpocket-sync v1';
const OBJ_INFO = 'termpocket-sync v1 obj';
const VAULT_INFO = 'termpocket-sync v1 vault';
const VAULT_AAD = 'tp-vault-v1\n';
const CODE_CHECK = 'termpocket-sync-code\n';

const HEX_RE = /^(?:[0-9a-fA-F]{2})*$/;
const KID_RE = /^[0-9a-f]{16}$/;
const TAG_RE = /^[0-9a-f]{32}$/;
const ID_RE = /^[0-9a-f]{64}$/;
const DEV_RE = /^s_[0-9a-f]{24}$/;
const B64_RE = /^[A-Za-z0-9_-]*$/;
const B64_ALPHABET = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
const B64_VALUE = (() => {
  const t = new Int16Array(128).fill(-1);
  for (let i = 0; i < 64; i++) t[B64_ALPHABET.charCodeAt(i)] = i;
  return t;
})();

const encoder = new TextEncoder();
const utf8 = (text) => encoder.encode(String(text));

const damaged = (data) => new SyncFmtError('E_SYNC_DAMAGED', TEXT.damaged, data);
const newer = () => new SyncFmtError('E_SYNC_DAMAGED', TEXT.newer, { newer: true });
const badParam = (what) => new SyncFmtError('E_BADPARAM', `bad parameter: ${what}`, { what });
function otherKey(kidBytes) {
  const kid = hex(kidBytes);
  return new SyncFmtError('E_SYNC_KEY', `This was made with another sync key (${kidText(kid)}).`, { kid });
}

function subtle() {
  const c = globalThis.crypto;
  const s = c && c.subtle;
  if (!s) throw new SyncFmtError('E_UNSUPPORTED', TEXT.noCrypto, { missing: 'subtle' });
  return s;
}

function randomBytes(n) {
  const c = globalThis.crypto;
  if (!c || typeof c.getRandomValues !== 'function') throw new SyncFmtError('E_UNSUPPORTED', TEXT.noCrypto, { missing: 'subtle' });
  return c.getRandomValues(new Uint8Array(n));
}

/** Uint8Array | ArrayBuffer | view → Uint8Array (no copy); anything else → E_BADPARAM. */
function bytesOf(v, what = 'bytes') {
  if (v instanceof Uint8Array) return v;
  if (v instanceof ArrayBuffer) return new Uint8Array(v);
  if (ArrayBuffer.isView(v)) return new Uint8Array(v.buffer, v.byteOffset, v.byteLength);
  throw badParam(what);
}

function concat(...parts) {
  let n = 0;
  for (const p of parts) n += p.length;
  const out = new Uint8Array(n);
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

const sameBytes = (a, b) => a.length === b.length && a.every((x, i) => x === b[i]);

/* ------------------------------------------------------------------ hex and base64url */

/** Bytes → lowercase hex. */
export function hex(bytes) {
  const b = bytesOf(bytes);
  let s = '';
  for (let i = 0; i < b.length; i++) s += b[i].toString(16).padStart(2, '0');
  return s;
}

/** Hex (either case, even length) → bytes; anything else → E_BADPARAM. */
export function unhex(text) {
  if (typeof text !== 'string' || !HEX_RE.test(text)) throw badParam('hex');
  const out = new Uint8Array(text.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(text.slice(i * 2, i * 2 + 2), 16);
  return out;
}

/** Bytes → base64url without padding. */
export function b64urlEncode(bytes) {
  const b = bytesOf(bytes);
  let s = '';
  let i = 0;
  for (; i + 2 < b.length; i += 3) {
    const v = (b[i] << 16) | (b[i + 1] << 8) | b[i + 2];
    s += B64_ALPHABET[v >> 18] + B64_ALPHABET[(v >> 12) & 63] + B64_ALPHABET[(v >> 6) & 63] + B64_ALPHABET[v & 63];
  }
  if (b.length - i === 1) {
    const v = b[i] << 16;
    s += B64_ALPHABET[v >> 18] + B64_ALPHABET[(v >> 12) & 63];
  } else if (b.length - i === 2) {
    const v = (b[i] << 16) | (b[i + 1] << 8);
    s += B64_ALPHABET[v >> 18] + B64_ALPHABET[(v >> 12) & 63] + B64_ALPHABET[(v >> 6) & 63];
  }
  return s;
}

/**
 * Strict base64url without padding → bytes (as Rust's URL_SAFE_NO_PAD): only A-Z a-z 0-9 - _, no '=',
 * no length ≡ 1 (mod 4), and the unused bits of the last character must be 0. Anything else → E_BADPARAM.
 */
export function b64urlDecode(text) {
  if (typeof text !== 'string' || !B64_RE.test(text) || text.length % 4 === 1) throw badParam('base64url');
  const out = new Uint8Array(Math.floor((text.length * 3) / 4));
  let acc = 0;
  let bits = 0;
  let at = 0;
  for (let i = 0; i < text.length; i++) {
    acc = (acc << 6) | B64_VALUE[text.charCodeAt(i)];
    bits += 6;
    if (bits >= 8) {
      bits -= 8;
      out[at++] = (acc >> bits) & 0xff;
      acc &= (1 << bits) - 1;
    }
  }
  if (acc !== 0) throw badParam('base64url');
  return out;
}

/* ------------------------------------------------------------------ deflate */

function hasStream(Ctor, kind) {
  if (typeof Ctor !== 'function') return false;
  try {
    // eslint-disable-next-line no-new
    new Ctor(kind);
    return true;
  } catch {
    return false;
  }
}

/** Raw deflate (RFC 1951) with CompressionStream; E_UNSUPPORTED without it. */
export async function deflateRaw(bytes) {
  const input = bytesOf(bytes);
  if (!hasStream(globalThis.CompressionStream, 'deflate-raw')) throw new SyncFmtError('E_UNSUPPORTED', TEXT.noStreams, { missing: 'streams' });
  const cs = new globalThis.CompressionStream('deflate-raw');
  const writer = cs.writable.getWriter();
  const done = writer.write(input).then(() => writer.close());
  const parts = await readAll(cs.readable.getReader(), Infinity);
  await done;
  return parts;
}

/**
 * Inflates raw deflate data; null when it is broken or would inflate to more than `cap` bytes (reading
 * stops at cap + 1). Without DecompressionStream → E_UNSUPPORTED.
 */
export async function inflateRaw(bytes, cap) {
  const input = bytesOf(bytes);
  const max = Number.isFinite(cap) && cap >= 0 ? Math.floor(cap) : 0;
  if (!hasStream(globalThis.DecompressionStream, 'deflate-raw')) throw new SyncFmtError('E_UNSUPPORTED', TEXT.noStreams, { missing: 'streams' });
  const ds = new globalThis.DecompressionStream('deflate-raw');
  const writer = ds.writable.getWriter();
  const written = writer.write(input).then(() => writer.close()).catch(() => {});
  let out;
  try {
    out = await readAll(ds.readable.getReader(), max);
  } catch {
    out = null;
  }
  await written;
  return out;
}

/** Reads a stream to its end → bytes, or null (and the stream cancelled) past `max` bytes. */
async function readAll(reader, max) {
  const parts = [];
  let total = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    const chunk = bytesOf(value);
    total += chunk.length;
    if (total > max) {
      reader.cancel().catch(() => {});
      return null;
    }
    parts.push(chunk);
  }
  return concat(...parts);
}

/** (codec, bytes): forced 0 or 1, else 1 only when deflate is strictly shorter (0 without CompressionStream). */
async function pack(raw, codec) {
  if (codec === 0) return { codec: 0, bytes: raw };
  if (codec === 1) return { codec: 1, bytes: await deflateRaw(raw) };
  if (codec !== undefined) throw badParam('codec');
  if (raw.length === 0 || !hasStream(globalThis.CompressionStream, 'deflate-raw')) return { codec: 0, bytes: raw };
  const d = await deflateRaw(raw);
  return d.length < raw.length ? { codec: 1, bytes: d } : { codec: 0, bytes: raw };
}

/* ------------------------------------------------------------------ probe and codes */

/**
 * What this browser lacks for the server copy: 'secure' (not a secure context), 'subtle' (no WebCrypto,
 * or no HKDF / AES-GCM), 'streams' (no DecompressionStream for 'deflate-raw'), 'indexeddb'.
 */
export async function probe(env = globalThis) {
  const e = env && typeof env === 'object' ? env : {};
  const missing = [];
  if (e.isSecureContext === false) missing.push('secure');
  const c = e.crypto;
  let ok = !!(c && c.subtle && typeof c.getRandomValues === 'function');
  if (ok) {
    try {
      const raw = new Uint8Array(32);
      await c.subtle.importKey('raw', raw.subarray(0, 16), 'HKDF', false, ['deriveBits']);
      await c.subtle.importKey('raw', raw, { name: 'AES-GCM' }, false, ['encrypt', 'decrypt']);
    } catch {
      ok = false;
    }
  }
  if (!ok) missing.push('subtle');
  if (!hasStream(e.DecompressionStream, 'deflate-raw')) missing.push('streams');
  if (!e.indexedDB || (typeof e.indexedDB !== 'object' && typeof e.indexedDB !== 'function')) missing.push('indexeddb');
  return { ok: missing.length === 0, missing };
}

/**
 * A typed code → {sync, pair, error}. 28 characters = a sync code; 38 = a computer pairing code (its
 * last 28 are the sync code, `pair` its first 10, never used here); 10 = a pairing code only
 * ('pairing'). error: null | 'empty' | 'pairing' | 'incomplete' (another length) | 'typo' (a character
 * outside the alphabet, or padding bits that are not 0). The 2 check characters are checked by
 * keyFromCode (they need SHA-256).
 */
export function codeParts(text) {
  const raw = typeof text === 'string' || typeof text === 'number' ? String(text) : '';
  const stripped = raw.replace(/[-\s\u00b7]/g, '');
  if (!stripped) return { sync: null, pair: null, error: 'empty' };
  if (stripped.length > 128) return { sync: null, pair: null, error: 'incomplete' };
  const s = normalizeAnyCode(stripped);
  if (!s) return { sync: null, pair: null, error: 'typo' };
  const { pair, sync } = splitCode(s);
  if (pair && !sync) return { sync: null, pair, error: 'pairing' };
  if (!sync) return { sync: null, pair: null, error: 'incomplete' };
  if (!decodeSyncCode(sync)) return { sync: null, pair, error: 'typo' };
  return { sync, pair, error: null };
}

/* ------------------------------------------------------------------ keys */

function checkKey(key) {
  if (!key || typeof key !== 'object' || !key.k || !key.index || !(key.kidBytes instanceof Uint8Array) || key.kidBytes.length !== 8) {
    throw badParam('key');
  }
  return key;
}

/**
 * A typed sync code (28 characters, or the last 28 of a 38-character computer code) → WebSyncKey.
 * E_BADPARAM {why: 'empty'|'pairing'|'incomplete'|'typo'} with the text to show.
 */
export async function keyFromCode(text) {
  const p = codeParts(text);
  if (p.error) throw new SyncFmtError('E_BADPARAM', TEXT[p.error], { why: p.error });
  const d = decodeSyncCode(p.sync);
  if (!d) throw new SyncFmtError('E_BADPARAM', TEXT.typo, { why: 'typo' });
  const msg = concat(utf8(CODE_CHECK), d.key);
  let sum;
  try {
    sum = new Uint8Array(await subtle().digest('SHA-256', msg));
  } finally {
    msg.fill(0);
  }
  const ten = (sum[0] << 2) | (sum[1] >> 6);
  sum.fill(0);
  const check = CODE_ALPHABET[(ten >> 5) & 31] + CODE_ALPHABET[ten & 31];
  if (check !== d.check) {
    d.key.fill(0);
    throw new SyncFmtError('E_BADPARAM', TEXT.typo, { why: 'typo' });
  }
  return keyFromBytes(d.key);
}

/**
 * K (16 bytes) → WebSyncKey {kid: 16 hex, kidBytes, k: HKDF CryptoKey ['deriveBits'], index: HMAC-SHA256
 * CryptoKey (K_index, 256 bits) ['sign']}, both non-extractable. `k16` is zero-filled afterwards.
 */
export async function keyFromBytes(k16) {
  if (!(k16 instanceof Uint8Array) || k16.length !== 16) throw badParam('key bytes');
  try {
    const s = subtle();
    const base = await s.importKey('raw', k16, 'HKDF', false, ['deriveKey']);
    const k = await s.importKey('raw', k16, 'HKDF', false, ['deriveBits']);
    const index = await s.deriveKey(
      { name: 'HKDF', hash: 'SHA-256', salt: utf8(INDEX_SALT), info: utf8('index') },
      base,
      { name: 'HMAC', hash: 'SHA-256', length: 256 },
      false,
      ['sign'],
    );
    const mac = new Uint8Array(await s.sign('HMAC', index, utf8('kid')));
    const kidBytes = mac.slice(0, 8);
    mac.fill(0);
    return Object.freeze({ kid: hex(kidBytes), kidBytes, k, index });
  } finally {
    k16.fill(0);
  }
}

/** The stored parts (IndexedDB `key` store) → WebSyncKey. */
export function keyFromParts({ kid, k, index } = {}) {
  if (typeof kid !== 'string' || !KID_RE.test(kid) || !k || !index) throw badParam('key');
  return Object.freeze({ kid, kidBytes: unhex(kid), k, index });
}

async function mac(key, text) {
  checkKey(key);
  return new Uint8Array(await subtle().sign('HMAC', key.index, utf8(text)));
}

/** A vault ref's tag: hex(HMAC(K_index, utf8(label)))[0..32]. */
export async function vaultTag(key, label) {
  if (typeof label !== 'string' || !label) throw badParam('label');
  return hex((await mac(key, label)).subarray(0, 16));
}

/** The relay id of chunk `i` of `o` cut at `chunk` bytes: hex(HMAC(K_index, "obj\n"+o+"\n"+chunk+"\n"+i)). */
export async function objId(key, o, chunk, i) {
  if (typeof o !== 'string' || !o) throw badParam('o');
  if (!Number.isSafeInteger(chunk) || chunk < 1) throw badParam('chunk');
  if (!Number.isSafeInteger(i) || i < 0) throw badParam('i');
  return hex(await mac(key, `obj\n${o}\n${chunk}\n${i}`));
}

/** max(1, ceil(size / chunk)). */
export function chunkCount(size, chunk) {
  const c = Math.max(1, Math.floor(Number(chunk) || 0));
  return Math.max(1, Math.ceil(Math.max(0, Number(size) || 0) / c));
}

/** The raw length of chunk `i` of a plan (0 for the one chunk of an empty blob). */
export function chunkLen(plan, i) {
  const start = i * plan.chunk;
  const end = Math.min(start + plan.chunk, plan.size);
  return Math.max(0, end - start);
}

/** How a blob (git blob oid, or 'manifest:'/'overlay:' + sha256) is cut into relay objects. */
export async function planBlob(key, o, size, chunk) {
  checkKey(key);
  if (typeof o !== 'string' || !o || o.length > 200) throw badParam('o');
  if (!Number.isSafeInteger(size) || size < 0) throw badParam('size');
  if (!Number.isSafeInteger(chunk) || chunk < C.CHUNK_MIN || chunk > C.LIVE_CHUNK) throw badParam('chunk');
  if (size > C.BLOB_MAX) throw new SyncFmtError('E_TOOBIG', TEXT.tooBig, { size, max: C.BLOB_MAX });
  const n = chunkCount(size, chunk);
  const ids = await Promise.all(Array.from({ length: n }, (_, i) => objId(key, o, chunk, i)));
  return { o, size, chunk, ids };
}

function checkPlan(plan) {
  const ok = plan && typeof plan === 'object' && Number.isSafeInteger(plan.size) && plan.size >= 0
    && Number.isSafeInteger(plan.chunk) && plan.chunk >= 1 && Array.isArray(plan.ids)
    && plan.ids.length === chunkCount(plan.size, plan.chunk);
  if (!ok) throw badParam('plan');
  return plan;
}

/** {aes, nonce}: HKDF-SHA256(salt, K, info, 44 bytes) → a non-extractable AES-256-GCM key and the nonce. */
async function derive(key, salt, info, usage) {
  const s = subtle();
  const okm = new Uint8Array(await s.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt, info: utf8(info) }, key.k, 352));
  try {
    const aes = await s.importKey('raw', okm.subarray(0, 32), { name: 'AES-GCM' }, false, [usage]);
    return { aes, nonce: okm.slice(32, 44) };
  } finally {
    okm.fill(0);
  }
}

async function encrypt(key, salt, info, plain, aad) {
  const { aes, nonce } = await derive(key, salt, info, 'encrypt');
  const ct = await subtle().encrypt({ name: 'AES-GCM', iv: nonce, additionalData: aad, tagLength: 128 }, aes, plain);
  return new Uint8Array(ct);
}

async function decrypt(key, salt, info, ct, aad) {
  let k;
  try {
    k = await derive(key, salt, info, 'decrypt');
  } catch {
    throw damaged();
  }
  try {
    return new Uint8Array(await subtle().decrypt({ name: 'AES-GCM', iv: k.nonce, additionalData: aad, tagLength: 128 }, k.aes, ct));
  } catch {
    throw damaged();
  }
}

function saltOf(opt) {
  if (opt === undefined) return randomBytes(16);
  const s = bytesOf(opt, 'salt');
  if (s.length !== 16) throw badParam('salt');
  return s;
}

/* ------------------------------------------------------------------ objects */

/**
 * Encrypts chunk `i` of `plan` (its raw bytes) → the relay object: 'TPO1', codec, 0 0 0, kid, salt,
 * u32 i, u32 n, u64 size (48 bytes), then AES-256-GCM with AAD = header + the object id. `salt` and
 * `codec` are for tests (a fresh random salt; codec 1 only when deflate is shorter).
 */
export async function sealChunk(key, plan, i, raw, { salt, codec } = {}) {
  checkKey(key);
  checkPlan(plan);
  if (!Number.isSafeInteger(i) || i < 0 || i >= plan.ids.length) throw badParam('chunk index');
  const data = bytesOf(raw, 'raw');
  if (data.length !== chunkLen(plan, i)) throw badParam('chunk length');
  const s = saltOf(salt);
  const packed = await pack(data, codec);
  const header = new Uint8Array(C.OBJ_HEADER);
  header.set(OBJ_MAGIC, 0);
  header[4] = packed.codec;
  header.set(key.kidBytes, 8);
  header.set(s, 16);
  const dv = new DataView(header.buffer);
  dv.setUint32(32, i);
  dv.setUint32(36, plan.ids.length);
  dv.setBigUint64(40, BigInt(plan.size));
  const aad = concat(header, utf8(plan.ids[i]));
  return concat(header, await encrypt(key, s, OBJ_INFO, packed.bytes, aad));
}

/** Checks and decrypts chunk `i` of `plan` (the receiver checks of syncfmt.rs open_chunk, in order). */
export async function openChunk(key, plan, i, obj) {
  checkKey(key);
  checkPlan(plan);
  const b = bytesOf(obj, 'object');
  if (b.length < C.OBJ_HEADER + C.GCM_TAG) throw damaged();
  const header = b.subarray(0, C.OBJ_HEADER);
  if (!OBJ_MAGIC.every((x, n) => header[n] === x)) throw damaged();
  const codec = header[4];
  if (codec === 2) throw newer();
  if (codec > 1 || header[5] !== 0 || header[6] !== 0 || header[7] !== 0) throw damaged();
  const kid = header.subarray(8, 16);
  if (!sameBytes(kid, key.kidBytes)) throw otherKey(kid);
  const salt = header.slice(16, 32);
  const dv = new DataView(header.buffer, header.byteOffset, header.byteLength);
  const gotI = dv.getUint32(32);
  const gotN = dv.getUint32(36);
  const gotSize = dv.getBigUint64(40);
  if (gotN === 0 || gotI >= gotN) throw damaged();
  if (gotI !== i || gotN !== plan.ids.length || gotSize !== BigInt(plan.size)) throw damaged();
  const id = plan.ids[i];
  if (typeof id !== 'string') throw damaged();
  const aad = concat(header, utf8(id));
  const plain = await decrypt(key, salt, OBJ_INFO, b.subarray(C.OBJ_HEADER), aad);
  const want = chunkLen(plan, i);
  const raw = codec === 1 ? await inflateRaw(plain, want) : plain;
  if (!raw || raw.length !== want) throw damaged();
  return raw;
}

/**
 * Fetches (`getObj(id, i)` → bytes), checks and joins every chunk of `plan`, then verifies the whole:
 * {oid, hash} = the git blob oid (sha1 or sha256), {sha256} = sha256 of the bytes ('manifest:' and
 * 'overlay:' objects). → the bytes; E_SYNC_DAMAGED when anything does not match.
 */
export async function openBlob(key, plan, getObj, check) {
  checkKey(key);
  checkPlan(plan);
  if (typeof getObj !== 'function') throw badParam('getObj');
  const c = check && typeof check === 'object' ? check : {};
  const byOid = typeof c.oid === 'string' && c.oid;
  const bySha = typeof c.sha256 === 'string' && c.sha256;
  if (!byOid && !bySha) throw badParam('check');
  if (plan.size > C.BLOB_MAX) throw new SyncFmtError('E_TOOBIG', TEXT.tooBig, { size: plan.size, max: C.BLOB_MAX });
  const out = new Uint8Array(plan.size);
  for (let i = 0; i < plan.ids.length; i++) {
    const obj = await getObj(plan.ids[i], i);
    if (obj == null) throw damaged({ missing: plan.ids[i] });
    const raw = await openChunk(key, plan, i, obj);
    out.set(raw, i * plan.chunk);
  }
  const got = byOid ? await blobOid(out, c.hash || 'sha1') : await sha256hex(out);
  if (got !== (byOid ? c.oid : c.sha256)) throw damaged();
  return out;
}

/** The git blob oid of `bytes`: digest("blob <len>\0" + bytes) with SHA-1 (default) or SHA-256. */
export async function blobOid(bytes, hash = 'sha1') {
  const b = bytesOf(bytes);
  let algo;
  if (hash === 'sha1') algo = 'SHA-1';
  else if (hash === 'sha256') algo = 'SHA-256';
  else throw badParam('hash');
  const data = concat(utf8(`blob ${b.length}\0`), b);
  return hex(new Uint8Array(await subtle().digest(algo, data)));
}

/** sha256 of `bytes` as 64 lowercase hex. */
export async function sha256hex(bytes) {
  return hex(new Uint8Array(await subtle().digest('SHA-256', bytesOf(bytes))));
}

/* ------------------------------------------------------------------ vault refs */

/**
 * Seals a vault ref body for `tag`: 'TPV1', codec, 0 0 0, kid, salt (32 bytes), then AES-256-GCM with
 * AAD = header + "tp-vault-v1\n" + tag. `plain` is a string (UTF-8) or bytes. A result over 65,536 bytes
 * → E_TOOBIG {size, max} (the relay would refuse it).
 */
export async function sealVault(key, tag, plain, { salt, codec } = {}) {
  checkKey(key);
  if (typeof tag !== 'string' || !TAG_RE.test(tag)) throw badParam('tag');
  const data = typeof plain === 'string' ? utf8(plain) : bytesOf(plain, 'plain');
  const s = saltOf(salt);
  const packed = await pack(data, codec);
  const header = new Uint8Array(C.VAULT_HEADER);
  header.set(VAULT_MAGIC, 0);
  header[4] = packed.codec;
  header.set(key.kidBytes, 8);
  header.set(s, 16);
  const aad = concat(header, utf8(VAULT_AAD), utf8(tag));
  const out = concat(header, await encrypt(key, s, VAULT_INFO, packed.bytes, aad));
  if (out.length > C.VAULT_BODY_MAX) throw new SyncFmtError('E_TOOBIG', TEXT.tooBig, { size: out.length, max: C.VAULT_BODY_MAX });
  return out;
}

/** Opens a vault ref body sealed for `tag` (syncfmt.rs open_vault's checks, in order) → the plaintext. */
export async function openVault(key, tag, sealed) {
  checkKey(key);
  if (typeof tag !== 'string' || !TAG_RE.test(tag)) throw badParam('tag');
  const b = bytesOf(sealed, 'sealed');
  if (b.length < C.VAULT_HEADER + C.GCM_TAG || b.length > C.VAULT_BODY_MAX) throw damaged();
  const header = b.subarray(0, C.VAULT_HEADER);
  if (!VAULT_MAGIC.every((x, n) => header[n] === x)) throw damaged();
  const codec = header[4];
  if (codec === 2) throw newer();
  if (codec > 1 || header[5] !== 0 || header[6] !== 0 || header[7] !== 0) throw damaged();
  const kid = header.subarray(8, 16);
  if (!sameBytes(kid, key.kidBytes)) throw otherKey(kid);
  const salt = header.slice(16, 32);
  const aad = concat(header, utf8(VAULT_AAD), utf8(tag));
  const plain = await decrypt(key, salt, VAULT_INFO, b.subarray(C.VAULT_HEADER), aad);
  if (codec !== 1) return plain;
  const raw = await inflateRaw(plain, C.JSON_INFLATE_CAP);
  if (!raw) throw damaged();
  return raw;
}

/** A parsed ref ({tag, body: base64url, …}, from parseRef) → its JSON body (an object). */
export async function openVaultJson(key, ref) {
  if (!ref || typeof ref !== 'object' || typeof ref.body !== 'string') throw badParam('ref');
  let sealed;
  try {
    sealed = b64urlDecode(ref.body.replace(/=+$/, ''));
  } catch {
    throw damaged();
  }
  const plain = await openVault(key, ref.tag, sealed);
  let v;
  try {
    v = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(plain));
  } catch {
    throw damaged();
  }
  if (!v || typeof v !== 'object' || Array.isArray(v)) throw damaged();
  return v;
}

const idList = (v, max) => {
  if (v === undefined || v === null) return [];
  if (!Array.isArray(v) || v.length > max || !v.every((id) => typeof id === 'string' && ID_RE.test(id))) return null;
  return [...v];
};

/**
 * A relay answer of GET /vault/<tag> (or a stored copy of one) → {tag, ver, prev, at, dev, body, objs,
 * pins}, or null when it is not a ref of `tag`. Trailing '=' of the body are trimmed; the body must be
 * strict base64url of at most 65,536 bytes.
 */
export function parseRef(tag, json) {
  if (typeof tag !== 'string' || !TAG_RE.test(tag)) return null;
  if (!json || typeof json !== 'object' || Array.isArray(json)) return null;
  if (json.tag !== undefined && json.tag !== tag) return null;
  const { ver, at, dev } = json;
  const prev = json.prev === undefined || json.prev === null ? 0 : json.prev;
  if (!Number.isSafeInteger(ver) || ver < 1) return null;
  if (!Number.isSafeInteger(prev) || prev < 0) return null;
  if (!Number.isSafeInteger(at) || at < 0) return null;
  if (typeof dev !== 'string' || !DEV_RE.test(dev)) return null;
  if (typeof json.body !== 'string') return null;
  const body = json.body.replace(/=+$/, '');
  if (body.length < 2 || body.length > C.VAULT_CHARS_MAX) return null;
  try {
    if (b64urlDecode(body).length > C.VAULT_BODY_MAX) return null;
  } catch {
    return null;
  }
  const objs = idList(json.objs, C.OBJS_MAX);
  const pins = idList(json.pins, C.PINS_MAX);
  if (!objs || !pins) return null;
  return { tag, ver, prev, at, dev, body, objs, pins };
}

/* ------------------------------------------------------------------ tests only */

async function deriveBytes(key, salt, info, n = 44) {
  checkKey(key);
  const bits = await subtle().deriveBits({ name: 'HKDF', hash: 'SHA-256', salt: bytesOf(salt), info: utf8(info) }, key.k, n * 8);
  return new Uint8Array(bits);
}

async function indexBytes(k16) {
  const s = subtle();
  const ikm = await s.importKey('raw', bytesOf(k16), 'HKDF', false, ['deriveBits']);
  return new Uint8Array(await s.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt: utf8(INDEX_SALT), info: utf8('index') }, ikm, 256));
}

/** For the tests: the raw HKDF output of a key (the object key/nonce vector) and K_index of raw bytes. */
export const _test = Object.freeze({ deriveBytes, indexBytes });
