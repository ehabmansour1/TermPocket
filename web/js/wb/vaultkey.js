// The sync key and the relay credential of this browser (always-on step 3, C10). The sync code is typed
// only in the Server copy panel (vaultkey-ui.js) and turned into two non-extractable CryptoKeys kept in
// IndexedDB (vaultdb.js); K and the code never leave this browser. A computer that is on enrols the
// browser on the relay (syncnet.enrollWeb over /ws, twice: a nonce, then the proof that this browser holds
// K); the browser's own /sync/v1 credential comes back over /ws once (the written-down rule change).
//
//   createVaultKeys({db, makeNet, storage = localStorage, channel, now, env}) → keys:
//     state() → {state: 'none'|'ready'|'rotated'|'revoked'|'unsupported', kid, machineId, checked, by, …}
//               the current snapshot; `await keys.state()` (or keys.ready()) waits for the first load
//     ready() → Promise (the first load from IndexedDB)
//     enroll(conn, text, {name}) → {kid, id}       rekey(text) → {kid}
//     key() → Promise<WebSyncKey|null>              credential() → Promise<cred record|null>
//     net() → the relay client (one stable object; it follows enrolment and forget; no request without
//             a working credential)
//     gate({force}) → {ok, why?}: before a credential /healthz relay ≥ 1.4.0 (never a /sync/v1 probe),
//             after it GET /vault has web:1 (cached 10 min; observe() refreshes it)
//     observe(vaultBody, {webidx}) (each GET /vault 200 body; epoch change → drop refs/objs/seen; a
//             webidx that fails with E_SYNC_KEY, or none of this key's tags after an epoch change while
//             the computers write refs → 'rotated')
//     onAuthFailed() → 'revoked'      forget({force}) → {lost} (E_PENDING {n} unless force)      pending() → n
//     onChange(fn) → off              post(msg) / onMessage(fn): the BroadcastChannel 'termpocket-vault'
//                                     ({t:'key'}, {t:'cred'}, {t:'edits', tree})
//   Pure helpers for the panel and the tests: TEXTS, errorText, versionAtLeast, codeCounter,
//   homeScreenHint, newWebMachineId, unsupportedReason.
//
// The database is opened only when localStorage `termpocket.vault` is "1" (set after an enrolment) or
// when enroll/rekey/forget run (the panel is open). No DOM.

import {
  probe, codeParts, keyFromCode, keyFromParts, vaultTag, parseRef, openVaultJson, TEXT as FMT,
} from './syncfmt-web.js';
import { createVaultNet } from './vaultnet.js';
import { openVaultDb, STORES } from './vaultdb.js';
import { kidText, SYNC_LEN, COMPUTER_LEN } from './sync.js';

export const FLAG = 'termpocket.vault';
export const CHANNEL = 'termpocket-vault';
export const RELAY_MIN = '1.4.0';

const WEB_ID_RE = /^web_[0-9a-f]{20}$/;
const EPOCH_RE = /^[0-9a-f]{16}$/;
const NONCE_RE = /^[0-9a-f]{32}$/;
const DEV_RE = /^s_[0-9a-f]{24}$/;
const SECRET_RE = /^[A-Za-z0-9_-]{43}$/;
const KID_RE = /^[0-9a-f]{16}$/;
const GATE_TTL_MS = 10 * 60 * 1000;
const ENROLL_TIMEOUT_MS = 30_000;
const WEBIDX_TRIES = 3;
const NET_METHODS = ['vault', 'ref', 'putRef', 'delRef', 'obj', 'putObj', 'have', 'usage', 'self', 'removeSelf', 'healthz'];

const REASONS = {
  secure: 'this page is not on a secure (https) address',
  subtle: 'it has no Web Crypto',
  streams: 'it cannot unpack compressed data',
  indexeddb: 'it cannot keep data for this website',
};

/** Every text of the Server copy panel (plain, short English). */
export const TEXTS = Object.freeze({
  title: 'Server copy on this browser',
  lead: 'When your PC and Mac are both off, this browser can open the copy of your projects kept encrypted on your server, and edit it. Your edits reach your computers when they are on again.',
  help: 'On your PC or Mac: Welcome › Upload/Get › Show sync code. Type it here. It never leaves this browser.',
  label: 'Sync code',
  button: 'Set up this browser',
  rekeyButton: 'Use this sync code',
  progress: 'Checking with your computer…',
  done: (kid) => `This browser is set up (${kidText(kid)}).`,
  empty: FMT.empty,
  incomplete: FMT.incomplete,
  typo: FMT.typo,
  pairing: FMT.pairing,
  wrongKey: (kid) => (typeof kid === 'string' && KID_RE.test(kid)
    ? `This is not the sync code your computers use (they use ${kidText(kid)}).`
    : 'This is not the sync code your computers use.'),
  oldRelay: 'Your server needs relay 1.4 for the server copy.',
  webOff: 'Turn on Server copy on your PC or Mac first (Welcome › Server copy).',
  unsupported: (reason) => `This browser cannot open the server copy: ${reason}. Use a recent Chrome, Edge, Firefox or Safari (iOS 16.4 or later).`,
  revoked: 'Your server no longer accepts this browser. Set it up again while your PC or Mac is on.',
  rotated: 'Your computers use a new sync key now. Type the new sync code.',
  ios: 'On iPhone and iPad, add TermPocket to the Home Screen. Safari removes a website\'s data after 7 days without a visit.',
  forgetButton: 'Forget the server copy on this browser',
  forgetTitle: 'Forget the server copy on this browser?',
  forgetPending: (n) => (Number(n) === 1
    ? '1 change made here has not reached a computer yet. It is lost if you forget now.'
    : `${Number(n) || 0} changes made here have not reached a computer yet. They are lost if you forget now.`),
  forget: 'Forget',
  forgetAnyway: 'Forget anyway',
  cancel: 'Cancel',
  forgotten: 'Forgotten. If someone could have copied this browser, rotate the sync key on your PC: Welcome › Upload/Get › Rotate sync key…',
  origin: 'Open the website from your server address to use the server copy.',
  nonce: 'That took too long. Try again.',
  needComputer: 'Set up this browser while your PC or Mac is on.',
  needSetup: 'This browser is not set up for the server copy. Set it up while your PC or Mac is on.',
  noUpload: 'Set up Upload/Get on your PC or Mac first (Welcome › Upload/Get).',
  rate: 'Too many tries. Wait 10 minutes, then try again.',
  tooMany: 'Your server already has the most browsers it allows. Remove one on your PC or Mac (Welcome › Server copy).',
  oldComputer: 'Update TermPocket on your PC or Mac first (version 2.3 or later).',
  forbidden: 'Only a browser paired with your PC or Mac can set up the server copy.',
  syncOff: 'Upload/Get is turned off on your server.',
  net: 'Your server cannot be reached. Try again.',
  badAnswer: 'Your computer sent an answer this page cannot use. Try again.',
  show: 'Show',
  hide: 'Hide',
  counter: (n, of) => `${n} of ${of}`,
  failed: 'Something went wrong. Try again.',
});

/** The reasons of a probe's `missing` list as one phrase. */
export function unsupportedReason(missing) {
  const list = (Array.isArray(missing) ? missing : []).map((m) => REASONS[m]).filter(Boolean);
  return list.length ? list.join(', ') : 'it lacks something this page needs';
}

/** An error of this module: {code, data}, `message` = the text to show. */
export class VaultKeyError extends Error {
  constructor(code, message, data) {
    super(message);
    this.name = 'VaultKeyError';
    this.code = code;
    if (data !== undefined) this.data = data;
  }
}

const keyError = (code, message, data) => new VaultKeyError(code, message, data);

/** The text to show for an error of enrolment, rekey, forget or the relay client. */
export function errorText(err) {
  const e = err && typeof err === 'object' ? err : { message: String(err || '') };
  const data = e.data && typeof e.data === 'object' ? e.data : {};
  switch (e.code) {
    case 'E_RELAY_OLD': return TEXTS.oldRelay;
    case 'E_WEB_OFF': return TEXTS.webOff;
    case 'E_SYNC_KEY': return TEXTS.wrongKey(data.kid);
    case 'E_NONCE': return TEXTS.nonce;
    case 'E_ORIGIN': return TEXTS.origin;
    case 'E_AUTH': return data.nocred ? TEXTS.needSetup : TEXTS.revoked;
    case 'E_SYNC_NOSERVER':
    case 'E_SYNC_NOKEY': return TEXTS.noUpload;
    case 'E_RATE': return TEXTS.rate;
    case 'E_TOOMANY': return TEXTS.tooMany;
    case 'E_NOMETHOD':
    case 'E_OLDPC': return TEXTS.oldComputer;
    case 'E_NOCONN': return TEXTS.needComputer;
    case 'E_PENDING': return TEXTS.forgetPending(data.n);
    case 'E_FORBIDDEN': return TEXTS.forbidden;
    case 'E_SYNC_OFF': return TEXTS.syncOff;
    case 'E_NET': return TEXTS.net;
    case 'E_UNSUPPORTED': return TEXTS.unsupported(unsupportedReason(data.missing ? [].concat(data.missing) : []));
    case 'E_BADPARAM':
      if (typeof data.why === 'string' && typeof FMT[data.why] === 'string') return FMT[data.why];
      break;
    default:
      break;
  }
  const msg = typeof e.message === 'string' ? e.message : '';
  if (/unknown method/i.test(msg)) return TEXTS.oldComputer;
  if (e.name === 'ConnError') return TEXTS.needComputer;
  return msg || TEXTS.failed;
}

/** Is version `v` ('1.4.0', '1.10.2') at least `min`? Compared part by part as numbers. */
export function versionAtLeast(v, min = RELAY_MIN) {
  if (typeof v !== 'string' || !/^\d+(\.\d+)*/.test(v.trim())) return false;
  const a = v.trim().split('.').map((x) => parseInt(x, 10) || 0);
  const b = String(min).split('.').map((x) => parseInt(x, 10) || 0);
  for (let i = 0; i < Math.max(a.length, b.length); i++) {
    const d = (a[i] || 0) - (b[i] || 0);
    if (d) return d > 0;
  }
  return true;
}

/** A fresh browser machine id: 'web_' + 20 lowercase hex. */
export function newWebMachineId(cryptoImpl = globalThis.crypto) {
  if (!cryptoImpl || typeof cryptoImpl.getRandomValues !== 'function') throw keyError('E_UNSUPPORTED', TEXTS.unsupported(REASONS.subtle), { missing: ['subtle'] });
  const b = cryptoImpl.getRandomValues(new Uint8Array(10));
  return `web_${Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('')}`;
}

const ALPHA_RE = /^[0-9A-HJKMNP-TV-Z]*$/;

/**
 * The typed code → {count, of, text: '17 of 28', grouped}: `grouped` is the code in groups of 4
 * (a 38-character computer code: XXXXX-XXXXX-XXXX-…), or the text as typed when it has a character
 * that is not in a sync code.
 */
export function codeCounter(text) {
  const raw = String(text ?? '');
  const s = raw.toUpperCase().replace(/[-\s\u00b7]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1');
  const count = s.length;
  const of = count > SYNC_LEN ? COMPUTER_LEN : SYNC_LEN;
  let grouped = raw;
  if (ALPHA_RE.test(s)) {
    if (count <= SYNC_LEN) grouped = (s.match(/.{1,4}/g) || []).join('-');
    else {
      const head = [s.slice(0, 5), s.slice(5, 10)].filter(Boolean);
      grouped = [...head, ...(s.slice(10).match(/.{1,4}/g) || [])].join('-');
    }
  }
  return { count, of, text: TEXTS.counter(count, of), grouped };
}

/** iPhone / iPad Safari, not opened from the Home Screen: its data goes after 7 days without a visit. */
export function homeScreenHint(env = globalThis) {
  const nav = env && env.navigator ? env.navigator : null;
  if (!nav) return false;
  const ua = String(nav.userAgent || '');
  const ios = /iPad|iPhone|iPod/.test(ua) || (nav.platform === 'MacIntel' && Number(nav.maxTouchPoints) > 1);
  if (!ios) return false;
  let standalone = nav.standalone === true;
  try {
    if (!standalone && typeof env.matchMedia === 'function') standalone = !!env.matchMedia('(display-mode: standalone)').matches;
  } catch { /* no media queries */ }
  return !standalone;
}

/** 'wss://h' → 'https://h'; an http(s) origin or null. */
function httpOrigin(url) {
  if (typeof url !== 'string' || !url.trim()) return null;
  let s = url.trim();
  if (/^wss:/i.test(s)) s = `https:${s.slice(4)}`;
  else if (/^ws:/i.test(s)) s = `http:${s.slice(3)}`;
  try {
    const u = new URL(s);
    if (u.protocol !== 'https:' && u.protocol !== 'http:') return null;
    return u.origin;
  } catch {
    return null;
  }
}

function defaultStorage(env) {
  try {
    return env && env.localStorage ? env.localStorage : null;
  } catch {
    return null;
  }
}

const validCred = (c) => !!(c && typeof c === 'object' && DEV_RE.test(String(c.id)) && SECRET_RE.test(String(c.secret)));

export function createVaultKeys({ db = null, makeNet = null, storage, channel, now = Date.now, env = globalThis } = {}) {
  const e = env && typeof env === 'object' ? env : {};
  const store = storage === undefined ? defaultStorage(e) : storage;
  const mk = typeof makeNet === 'function' ? makeNet : (cred, opts) => createVaultNet({ cred, ...opts });
  const openDb = typeof db === 'function' ? db : db ? () => db : () => openVaultDb({ indexedDB: e.indexedDB });
  const origin = () => (e.location && typeof e.location.origin === 'string' ? e.location.origin : '');

  let dbHandle = null;
  let loading = null;
  let loadedOnce = false;
  /** Bumped by every load and every change made here: an older load never overwrites a newer state. */
  let loadGen = 0;
  let missing = [];
  let key = null;
  let cred = null;
  let machineId = null;
  let checked = null;
  let revoked = false;
  let rotated = null;
  let epoch = null;
  let epochMoved = false;
  let netInst = null;
  let bare = null;
  let gateCache = null;
  let chain = Promise.resolve();
  const subs = new Set();
  const msgSubs = new Set();

  let ch = null;
  let ownChannel = false;
  if (channel === undefined) {
    if (typeof e.BroadcastChannel === 'function') {
      try {
        ch = new e.BroadcastChannel(CHANNEL);
        ownChannel = true;
        if (typeof ch.unref === 'function') ch.unref();
      } catch {
        ch = null;
      }
    }
  } else {
    ch = channel || null;
  }
  const onMsg = (ev) => {
    const msg = ev && ev.data !== undefined ? ev.data : ev;
    if (!msg || typeof msg !== 'object') return;
    if (msg.t === 'key' || msg.t === 'cred') reload();
    for (const fn of [...msgSubs]) { try { fn(msg); } catch (err) { console.error(err); } }
  };
  if (ch) {
    if (typeof ch.addEventListener === 'function') ch.addEventListener('message', onMsg);
    else ch.onmessage = onMsg;
  }

  const flagOn = () => {
    try { return !!store && store.getItem(FLAG) === '1'; } catch { return false; }
  };
  const setFlag = (on) => {
    try {
      if (!store) return;
      if (on) store.setItem(FLAG, '1');
      else store.removeItem(FLAG);
    } catch { /* private mode: the database alone */ }
  };

  async function getDb() {
    if (!dbHandle) dbHandle = await openDb();
    if (!dbHandle) throw keyError('E_UNSUPPORTED', TEXTS.unsupported(REASONS.indexeddb), { missing: ['indexeddb'] });
    return dbHandle;
  }

  const metaGet = async (d, k) => {
    const r = await d.get('meta', k);
    return r && typeof r === 'object' ? r.v : null;
  };

  function forgetMemory() {
    key = null;
    cred = null;
    machineId = null;
    checked = null;
    revoked = false;
    rotated = null;
    epoch = null;
    epochMoved = false;
    netInst = null;
    gateCache = null;
  }

  /** Reads everything first, then sets it at once (two loads at the same time never mix). */
  async function doLoad() {
    const my = ++loadGen;
    const p = await probe(e);
    if (my !== loadGen) return;
    if (!p.ok || !flagOn()) {
      forgetMemory();
      missing = p.ok ? [] : p.missing;
      return;
    }
    const d = await getDb();
    const k = await d.get('key', 'current');
    const c = await d.get('cred', origin());
    const mid = await metaGet(d, 'machineId');
    const rev = await metaGet(d, 'revoked');
    const rot = await metaGet(d, 'rotated');
    const ep = await metaGet(d, 'epoch');
    const moved = await metaGet(d, 'epochMoved');
    let wk = null;
    try {
      wk = k ? keyFromParts(k) : null;
    } catch {
      wk = null;
    }
    if (my !== loadGen) return;
    forgetMemory();
    missing = [];
    key = wk;
    checked = wk && k.checked && typeof k.checked === 'object' ? k.checked : null;
    cred = validCred(c) ? c : null;
    machineId = WEB_ID_RE.test(String(mid)) ? mid : null;
    revoked = !!rev;
    rotated = rot && typeof rot === 'object' ? rot : null;
    epoch = EPOCH_RE.test(String(ep)) ? ep : null;
    epochMoved = !!moved;
  }

  function ready() {
    if (!loading) {
      loading = doLoad()
        .catch((err) => { console.error('[termpocket] server copy: could not read this browser\'s store', err); })
        .finally(() => { loadedOnce = true; });
    }
    return loading;
  }

  function reload() {
    loading = null;
    ready().then(emit);
  }

  function snapshot() {
    let state = 'ready';
    if (missing.length) state = 'unsupported';
    else if (!key || !cred) state = 'none';
    else if (revoked) state = 'revoked';
    else if (rotated) state = 'rotated';
    return {
      state,
      kid: key ? key.kid : null,
      machineId: (cred && cred.machineId) || machineId || null,
      checked: checked ? { ...checked } : null,
      by: cred && cred.by ? { ...cred.by } : null,
      theirKid: rotated && rotated.kid ? rotated.kid : null,
      missing: [...missing],
      loading: !loadedOnce,
    };
  }

  function emit() {
    const s = snapshot();
    for (const fn of [...subs]) { try { fn(s); } catch (err) { console.error(err); } }
  }

  function post(msg) {
    if (!ch || typeof ch.postMessage !== 'function') return;
    try { ch.postMessage(msg); } catch { /* closed */ }
  }

  /** One enroll / rekey / forget at a time. */
  function serial(fn) {
    const run = chain.then(fn, fn);
    chain = run.then(() => {}, () => {});
    return run;
  }

  function bareNet() {
    if (!bare) bare = mk(null, {});
    return bare;
  }

  async function currentNet() {
    await ready();
    if (!netInst) netInst = mk(cred, { onAuthFailed });
    return netInst;
  }

  const proxy = {};
  for (const m of NET_METHODS) {
    proxy[m] = async (...args) => {
      if (m === 'healthz') return bareNet().healthz(...args);
      await ready();
      if (revoked) throw keyError('E_AUTH', TEXTS.revoked);
      if (!cred) throw keyError('E_AUTH', TEXTS.needSetup, { nocred: true });
      const n = await currentNet();
      return n[m](...args);
    };
  }
  Object.freeze(proxy);

  /** /healthz at this origin → {ok, why?, relay?}: why 'origin' (not a relay), 'old', 'off', 'net'. */
  async function healthGate() {
    let h;
    try {
      h = await bareNet().healthz();
    } catch {
      return { ok: false, why: 'net' };
    }
    if (!h || typeof h !== 'object' || typeof h.relay !== 'string') return { ok: false, why: 'origin' };
    if (!versionAtLeast(h.relay, RELAY_MIN)) return { ok: false, why: 'old', relay: h.relay };
    if (h.sync === 0) return { ok: false, why: 'off', relay: h.relay };
    return { ok: true, relay: h.relay };
  }

  function gateError(g) {
    if (g.why === 'origin') return keyError('E_ORIGIN', TEXTS.origin);
    if (g.why === 'old') return keyError('E_RELAY_OLD', TEXTS.oldRelay, { relay: g.relay });
    if (g.why === 'off') return keyError('E_SYNC_OFF', TEXTS.syncOff);
    return keyError('E_NET', TEXTS.net);
  }

  async function gate({ force = false } = {}) {
    await ready();
    if (gateCache && !force && now() - gateCache.at < GATE_TTL_MS) {
      const { at, ...rest } = gateCache;
      return rest;
    }
    let out;
    if (!cred || revoked) {
      out = await healthGate();
    } else {
      try {
        const r = await proxy.vault({});
        if (r && r.body) await observe(r.body);
        out = r && r.body && r.body.web === 1 ? { ok: true } : { ok: false, why: 'old' };
      } catch (err) {
        out = { ok: false, why: err && err.code === 'E_AUTH' ? 'revoked' : 'net' };
      }
    }
    if (out.why !== 'net') gateCache = { ...out, at: now() };
    return out;
  }

  async function setChecked(how) {
    if (!key) return;
    const at = now();
    checked = { how, at };
    try {
      const d = await getDb();
      const rec = await d.get('key', 'current');
      if (rec && rec.kid === key.kid) await d.put('key', { ...rec, checked: { how, at } });
    } catch { /* memory only */ }
  }

  async function setRotated(kid) {
    rotated = { kid: typeof kid === 'string' && KID_RE.test(kid) ? kid : null, at: now() };
    try { await (await getDb()).put('meta', { k: 'rotated', v: rotated }); } catch { /* memory only */ }
  }

  async function clearRotated() {
    rotated = null;
    epochMoved = false;
    try {
      const d = await getDb();
      await d.del('meta', 'rotated');
      await d.del('meta', 'epochMoved');
    } catch { /* memory only */ }
  }

  /** The machines of a GET /vault body that have a `dev`, online ones first. */
  function machinesOf(body) {
    const list = Array.isArray(body && body.machines) ? body.machines : [];
    return list
      .filter((m) => m && typeof m.machineId === 'string' && typeof m.dev === 'string' && DEV_RE.test(m.dev))
      .sort((a, b) => Number(!!b.online) - Number(!!a.online));
  }

  /** tag → ref entry of a GET /vault body. */
  const refsOf = (body) => new Map((Array.isArray(body && body.refs) ? body.refs : [])
    .filter((r) => r && typeof r.tag === 'string')
    .map((r) => [r.tag, r]));

  /**
   * Opens a computer's webidx with `k` (at most 3 machines): {ok, theirKid}. A ref is used only when
   * its dev is that machine's computer device and its body names the machine.
   */
  async function findWebidx(k, body, net) {
    const refs = refsOf(body);
    let theirKid = null;
    let tries = 0;
    for (const m of machinesOf(body)) {
      if (tries >= WEBIDX_TRIES) break;
      const tag = await vaultTag(k, `webidx\n${m.machineId}`);
      const entry = refs.get(tag);
      if (!entry || entry.dev !== m.dev) continue;
      tries++;
      try {
        const ref = parseRef(tag, await net.ref(tag));
        if (!ref || ref.dev !== m.dev) continue;
        const idx = await openVaultJson(k, ref);
        if (idx.kind === 'webidx' && idx.machine && idx.machine.id === m.machineId) return { ok: true, theirKid: null };
      } catch (err) {
        if (err && err.code === 'E_SYNC_KEY' && err.data && KID_RE.test(String(err.data.kid))) theirKid = err.data.kid;
        if (err && err.code === 'E_AUTH') throw err;
      }
    }
    return { ok: false, theirKid };
  }

  /**
   * After an epoch change: does a computer that writes refs write any at this key's webidx, catalog or
   * shelfidx tags? 'yes' | 'no' | 'unknown' (no computer wrote anything yet).
   */
  async function ourTags(body) {
    const refs = Array.isArray(body && body.refs) ? body.refs : [];
    let wrote = false;
    for (const m of machinesOf(body)) {
      const mine = refs.filter((r) => r && r.dev === m.dev);
      if (!mine.length) continue;
      wrote = true;
      const tags = new Set(await Promise.all(['webidx', 'catalog', 'shelfidx'].map((l) => vaultTag(key, `${l}\n${m.machineId}`))));
      if (mine.some((r) => tags.has(r.tag))) return 'yes';
    }
    return wrote ? 'no' : 'unknown';
  }

  async function observe(body, { webidx } = {}) {
    await ready();
    if (!body || typeof body !== 'object' || !key || !cred) return snapshot();
    let changed = false;
    gateCache = body.web === 1 ? { ok: true, at: now() } : { ok: false, why: 'old', at: now() };
    let d = null;
    try { d = await getDb(); } catch { d = null; }
    if (typeof body.epoch === 'string' && EPOCH_RE.test(body.epoch) && body.epoch !== epoch) {
      if (epoch && d) {
        await d.clear(['refs', 'objs', 'seen']);
        await d.del('meta', 'etag');
        await d.del('meta', 'gen');
        await d.put('meta', { k: 'epochMoved', v: true });
        epochMoved = true;
      }
      epoch = body.epoch;
      if (d) await d.put('meta', { k: 'epoch', v: epoch });
      changed = true;
    }
    // Only a real change emits: S calls observe() after every GET /vault 200, and a listener that
    // refreshes on a change must not start a loop of vault reads.
    for (const n of Array.isArray(webidx) ? webidx : []) {
      if (!n || typeof n !== 'object') continue;
      if (n.error && n.error.code === 'E_SYNC_KEY') {
        const kid = n.error.data && KID_RE.test(String(n.error.data.kid)) ? n.error.data.kid : null;
        if (!rotated || rotated.kid !== kid) {
          await setRotated(kid);
          changed = true;
        }
      } else if (n.ok) {
        if (rotated || epochMoved) {
          await clearRotated();
          changed = true;
        }
        if (!checked || checked.how !== 'vault') {
          await setChecked('vault');
          changed = true;
        }
      }
    }
    if (epochMoved || rotated) {
      const v = await ourTags(body);
      if (v === 'yes') {
        await clearRotated();
        changed = true;
      } else if (v === 'no' && !rotated) {
        await setRotated(null);
        changed = true;
      }
    }
    if (changed) emit();
    return snapshot();
  }

  /** The first vault read after an enrolment: open a computer's webidx (checked.how = 'vault'). */
  async function firstRead() {
    const r = await proxy.vault({});
    if (!r || r.status !== 200 || !r.body) return;
    await observe(r.body);
    const found = await findWebidx(key, r.body, proxy);
    if (found.ok) {
      await setChecked('vault');
      emit();
    }
  }

  async function askComputer(conn, params) {
    try {
      return await conn.request('syncnet.enrollWeb', params, { timeout: ENROLL_TIMEOUT_MS });
    } catch (err) {
      if (err && typeof err.code === 'string' && err.code) throw keyError(err.code, errorText(err), err.data);
      // No answer in time while still connected (the computer may wait for its keychain): try again.
      const late = err && err.name === 'ConnError' && /timed out/i.test(String(err.message));
      if (late && conn.online !== false) throw keyError('E_NONCE', TEXTS.nonce);
      throw keyError(/unknown method/i.test(String(err && err.message)) ? 'E_OLDPC' : 'E_NOCONN', errorText(err));
    }
  }

  async function checkBrowser() {
    const p = await probe(e);
    if (!p.ok) throw keyError('E_UNSUPPORTED', TEXTS.unsupported(unsupportedReason(p.missing)), { missing: p.missing });
  }

  async function typedKey(text) {
    const parts = codeParts(text);
    if (parts.error) throw keyError('E_BADPARAM', FMT[parts.error], { why: parts.error });
    try {
      return await keyFromCode(text);
    } catch (err) {
      throw keyError((err && err.code) || 'E_BADPARAM', errorText(err), err && err.data);
    }
  }

  function enroll(conn, text, { name } = {}) {
    return serial(async () => {
      await checkBrowser();
      const k = await typedKey(text);
      const g = await healthGate();
      if (!g.ok) throw gateError(g);
      if (!conn || typeof conn.request !== 'function' || conn.online === false) throw keyError('E_NOCONN', TEXTS.needComputer);
      if (typeof conn.has === 'function' && conn.info && !conn.has('syncWeb')) throw keyError('E_OLDPC', TEXTS.oldComputer);
      const d = await getDb();
      let mid = await metaGet(d, 'machineId');
      if (!WEB_ID_RE.test(String(mid))) {
        mid = newWebMachineId(e.crypto);
        await d.put('meta', { k: 'machineId', v: mid });
      }
      machineId = mid;
      const nm = typeof name === 'string' && name.trim() ? name.trim().slice(0, 64) : null;
      const ask = nm ? { machineId: mid, name: nm } : { machineId: mid };
      const first = await askComputer(conn, ask);
      const nonce = first && first.nonce;
      if (typeof nonce !== 'string' || !NONCE_RE.test(nonce)) throw keyError('E_NET', TEXTS.badAnswer);
      const proof = await vaultTag(k, `web-enroll\n${nonce}\n${mid}`);
      const r = await askComputer(conn, { ...ask, nonce, proof });
      if (!r || typeof r !== 'object' || !DEV_RE.test(String(r.id)) || !SECRET_RE.test(String(r.secret))) throw keyError('E_NET', TEXTS.badAnswer);
      if (httpOrigin(r.url) !== origin()) throw keyError('E_ORIGIN', TEXTS.origin);
      if (typeof r.kid === 'string' && KID_RE.test(r.kid) && r.kid !== k.kid) throw keyError('E_SYNC_KEY', TEXTS.wrongKey(r.kid), { kid: r.kid });

      const at = now();
      const info = conn.info && typeof conn.info === 'object' ? conn.info : {};
      const newCred = {
        origin: origin(),
        v: 1,
        id: r.id,
        secret: r.secret,
        machineId: mid,
        name: nm || '',
        by: { machineId: typeof info.machineId === 'string' ? info.machineId : null, name: typeof info.hostname === 'string' ? info.hostname : null },
        at,
        epoch: EPOCH_RE.test(String(r.epoch)) ? r.epoch : null,
      };
      const old = await d.get('key', 'current');
      const oldEpoch = await metaGet(d, 'epoch');
      const fresh = (old && old.kid !== k.kid) || (oldEpoch && newCred.epoch && oldEpoch !== newCred.epoch);
      if (fresh) await d.clear(['refs', 'objs', 'seen']);
      await d.tx(['key', 'cred', 'meta'], async (x) => {
        await x.put('key', { slot: 'current', v: 1, kid: k.kid, k: k.k, index: k.index, added: at, checked: { how: 'proof', at } });
        await x.put('cred', newCred);
        await x.del('meta', 'revoked');
        await x.del('meta', 'rotated');
        await x.del('meta', 'epochMoved');
        if (newCred.epoch) await x.put('meta', { k: 'epoch', v: newCred.epoch });
        if (fresh) {
          await x.del('meta', 'etag');
          await x.del('meta', 'gen');
        }
      });
      setFlag(true);
      loadGen++;
      forgetMemory();
      missing = [];
      key = k;
      cred = newCred;
      machineId = mid;
      checked = { how: 'proof', at };
      epoch = newCred.epoch;
      loading = Promise.resolve();
      loadedOnce = true;
      emit();
      post({ t: 'key' });
      post({ t: 'cred' });
      try {
        const nav = e.navigator;
        if (nav && nav.storage && typeof nav.storage.persist === 'function') await nav.storage.persist();
      } catch { /* the browser decides */ }
      try {
        await proxy.self({ kid: k.kid });
      } catch (err) {
        if (err && err.code === 'E_AUTH') throw keyError('E_AUTH', TEXTS.revoked);
      }
      try {
        await firstRead();
      } catch { /* the server copy reads it again */ }
      return { kid: k.kid, id: r.id };
    });
  }

  function rekey(text) {
    return serial(async () => {
      await checkBrowser();
      const k = await typedKey(text);
      await ready();
      if (!cred) throw keyError('E_AUTH', TEXTS.needSetup, { nocred: true });
      if (revoked) throw keyError('E_AUTH', TEXTS.revoked);
      let r;
      try {
        r = await proxy.vault({});
      } catch (err) {
        throw keyError((err && err.code) || 'E_NET', errorText(err), err && err.data);
      }
      if (!r || !r.body || r.body.web !== 1) throw keyError('E_RELAY_OLD', TEXTS.oldRelay);
      const found = await findWebidx(k, r.body, proxy);
      if (!found.ok) {
        const theirs = found.theirKid || (rotated && rotated.kid) || null;
        throw keyError('E_SYNC_KEY', TEXTS.wrongKey(theirs), theirs ? { kid: theirs } : undefined);
      }
      const d = await getDb();
      const at = now();
      const ep = EPOCH_RE.test(String(r.body.epoch)) ? r.body.epoch : epoch;
      await d.clear(['refs', 'objs', 'seen']);
      await d.tx(['key', 'cred', 'meta'], async (x) => {
        await x.put('key', { slot: 'current', v: 1, kid: k.kid, k: k.k, index: k.index, added: at, checked: { how: 'vault', at } });
        await x.put('cred', { ...cred, epoch: ep || null });
        await x.del('meta', 'rotated');
        await x.del('meta', 'epochMoved');
        await x.del('meta', 'etag');
        await x.del('meta', 'gen');
        if (ep) await x.put('meta', { k: 'epoch', v: ep });
      });
      loadGen++;
      key = k;
      checked = { how: 'vault', at };
      rotated = null;
      epochMoved = false;
      epoch = ep || null;
      cred = { ...cred, epoch: ep || null };
      gateCache = { ok: true, at };
      emit();
      post({ t: 'key' });
      try { await proxy.self({ kid: k.kid }); } catch { /* the computers know the kid already */ }
      return { kid: k.kid };
    });
  }

  /** Edits made here that have not reached a computer (an empty folder is never sent: not counted). */
  async function countPending(d) {
    if (!d) return 0;
    const edits = await d.all('edits');
    return edits.filter((x) => x && x.op !== 'dir' && x.state !== 'done').length;
  }

  async function pendingCount() {
    await ready();
    if (!flagOn()) return 0;
    try { return await countPending(await getDb()); } catch { return 0; }
  }

  function forget({ force = false } = {}) {
    return serial(async () => {
      await ready();
      let d = null;
      try { d = await getDb(); } catch { d = null; }
      const pending = await countPending(d);
      if (pending && !force) throw keyError('E_PENDING', TEXTS.forgetPending(pending), { n: pending });
      if (cred && !revoked) {
        try { await proxy.removeSelf(); } catch { /* the computer can remove it (Welcome › Server copy) */ }
      }
      if (d) {
        try {
          await d.drop();
        } catch (err) {
          // Never say "Forgotten" while the key, the credential or the files are still here: empty every
          // store instead; if that fails too, Forget fails (the panel shows it) and can be tried again.
          console.error(err);
          await d.clear(Object.keys(STORES));
        }
      }
      setFlag(false);
      loadGen++;
      forgetMemory();
      loading = Promise.resolve();
      loadedOnce = true;
      emit();
      post({ t: 'key' });
      post({ t: 'cred' });
      return { lost: pending };
    });
  }

  function onAuthFailed() {
    if (revoked) return;
    revoked = true;
    gateCache = null;
    emit();
    // Stored before the other tabs hear of it: a tab that reloads first would try the dead credential
    // again, and every 401 counts towards the relay's lockout of this address (the computers' too).
    getDb()
      .then((d) => d.put('meta', { k: 'revoked', v: true }))
      .catch(() => {})
      .then(() => post({ t: 'cred' }));
  }

  function state() {
    const s = snapshot();
    // `await keys.state()` waits for the first load (the snapshot itself stays a plain object).
    Object.defineProperty(s, 'then', {
      value: (resolve, reject) => ready().then(() => snapshot()).then(resolve, reject),
      enumerable: false,
    });
    return s;
  }

  return {
    state,
    ready: () => ready().then(() => snapshot()),
    enroll,
    rekey,
    async key() {
      await ready();
      return key;
    },
    async credential() {
      await ready();
      return cred ? { ...cred, by: cred.by ? { ...cred.by } : null } : null;
    },
    net: () => proxy,
    gate,
    observe,
    onAuthFailed,
    forget,
    /** How many edits made here have not reached a computer yet (for the Forget dialog). */
    pending: pendingCount,
    onChange(fn) {
      if (typeof fn !== 'function') return () => {};
      subs.add(fn);
      return () => subs.delete(fn);
    },
    post,
    onMessage(fn) {
      if (typeof fn !== 'function') return () => {};
      msgSubs.add(fn);
      return () => msgSubs.delete(fn);
    },
    dispose() {
      subs.clear();
      msgSubs.clear();
      if (ch) {
        if (typeof ch.removeEventListener === 'function') ch.removeEventListener('message', onMsg);
        if (ownChannel && typeof ch.close === 'function') { try { ch.close(); } catch { /* closed */ } }
      }
    },
  };
}
