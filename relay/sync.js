// TermPocket relay 1.5: /sync/v1, the encrypted storage behind Upload / Get and the vault (PROTOCOL.md §10.16).
//
// Computers upload ciphertext objects (≤ SYNC_MAX_OBJ bytes each) and small records whose readable header
// holds only repository tags, the device id, a per-device counter (dseq) and object ids. Everything is
// encrypted on the computers with a key the relay never sees; the relay only stores, indexes, expires and
// announces. Layout under RELAY_DATA/sync/ (folders 0700, files 0600):
//
//   meta.json            {v, epoch, created, used, head, gen, pinned}   tmp + rename; epoch changes only on reset
//   devices.json         {v, devices:[{id, machineId, name, kind, kid, secretHash, createdAt, createdBy, lastSeen,
//                          last:{dseq, seqs}, acks}]}
//   log/<YYYYMMDD>.jsonl one record per line, append-only (UTC day); expired by unlinking whole days
//   idx/<tag>.idx        "<seq> <YYYYMMDD> <offset> <len>\n", append-only; compacted by the sweep
//   obj/<id[0:2]>/<id>   immutable ciphertext; mtime = last time a record referred to it (the TTL clock)
//   tmp/                 *.part uploads and *.tmp atomic writes; emptied at start and in each sweep
//
// Relay 1.3 adds the vault: mutable named refs, changed by compare-and-set on their version, whose objects
// are kept as long as a kept version of the ref lists them (directly or through a pin set):
//
//   vault/refs/<tag>.json        the current version of a ref, one JSON line; tmp + rename
//   vault/refs/<tag>.hist.jsonl  its superseded versions, append-only; the newest VAULT_HIST - 1 are kept
//   vault/pins/<id>              a pin set: sorted object ids, each followed by "\n"; id = sha256 of the file;
//                                mtime = when its objects were last proven present (its TTL clock)
//
// Relay 1.4 adds browser devices (kind "browser", machineId "web_" + 20 hex), which a computer registers for
// the website's server copy. A browser may read objects and the vault, store objects (at most WEB_UPLOAD_MB a
// UTC day, counted in memory) and write only the vault refs it made itself (no pin sets, at most 64 refs and
// WEB_DEVICE_MB, never while the vault is more than 85% full). It cannot list or register devices, use the
// Upload/Get log, acks or reset, or delete another device. A computer may delete any browser device, and a
// computer's PUT of a ref a browser owns makes the computer its owner. GET /vault adds `web:1` and each
// machine's computer device id (`dev`); hello.sync adds `web:1`.
//
// Relay 1.5 adds short refs (TermPocket 2.4 marks its conversation, hand-over and terminal refs; a client marks
// only refs whose objects no log record lists). A computer's PUT may say `short: true`, stored in the version's
// line. When a version marked short leaves the kept ones (VAULT_HIST), or a short ref is removed, the object and
// pin set ids it listed that no kept version of the ref lists go on the short list:
//
//   vault/short.ids              one id + "\n" each, at most MAX_SHORT_IDS (more follow the normal rule); tmp +
//                                rename, written lazily (60 s), after each sweep, and at once when a log record
//                                lists one of its objects
//
// The sweep removes a short-listed object or pin set that no kept version lists once nothing has refreshed it for
// SHORT_GRACE_MS (1 day) instead of TTL + 1 day; when it removes such a pin set, the objects that only the set kept
// go on the list. An id leaves the list when a ref version or a log record lists it again (under the log mutex,
// as the sweep checks it), when a sweep finds a kept version listing it, or when it is no longer stored. GET
// /vault and hello.sync add `short:1`; GET /vault/:tag answers `short:true` for a version marked short. Clients
// of 1.4 send no `short` and see no change; a 1.4 relay ignores the flag. As a short-listed object of a pin set that
// no kept version lists may now go a day after its last use, a pin set counts as proven for PIN_TRUST_MS (1 day)
// after its proof instead of the TTL, and PUT /pins proves it again once it is half that old.
//
// No index is held in memory (the vault keeps one small header per ref), no child process, no dependency.
// server.js calls createSync() (which touches no file), routes /sync/v1/* to handle(), and calls start() once
// the port is ours.
//
// Config (env / relay/.env): SYNC (0 = off), SYNC_QUOTA_MB (512), SYNC_TTL_DAYS (30), SYNC_MIN_FREE_MB (500),
// SYNC_MAX_OBJ (1048576), SYNC_SWEEP_MS (21600000), SYNC_MAX_DEVICES (32), VAULT_QUOTA_MB (256, a share of
// SYNC_QUOTA_MB), WEB_DEVICE_MB (32), WEB_UPLOAD_MB (128), SYNC_MAX_BROWSERS (8). See docs/relay.md.

import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';
import crypto from 'node:crypto';
import readline from 'node:readline';

const OBJ_RE = /^[0-9a-f]{64}$/;
const STAG_RE = /^[0-9a-f]{32}$/;
const DEV_RE = /^s_[0-9a-f]{24}$/;
const KID_RE = /^[0-9a-f]{16}$/;
const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;
const WEB_ID_RE = /^web_[0-9a-f]{20}$/;                       // the machineId of a browser device (relay 1.4)
const B64URL_RE = /^[A-Za-z0-9_-]+$/;
const SECRET_RE = /^[A-Za-z0-9_-]{43}$/;
const EPOCH_RE = /^[0-9a-f]{16}$/;
const SEG_RE = /^(\d{8})\.jsonl$/;
const IDX_FILE_RE = /^([0-9a-f]{32})\.idx$/;
const IDX_LINE_RE = /^(\d{1,16}) (\d{8}) (\d{1,15}) (\d{1,9})$/;
const SHARD_RE = /^[0-9a-f]{2}$/;
const REF_FILE_RE = /^([0-9a-f]{32})\.json$/;
const HIST_FILE_RE = /^([0-9a-f]{32})\.hist\.jsonl$/;
const CONTROL_RE = /[\u0000-\u001f\u007f-\u009f]/g;

const MiB = 1024 * 1024;
const DAY_MS = 86_400_000;
const MAX_BODY = 65_536;
const MAX_RECORDS = 64;
const MAX_OBJS = 256;
const MAX_HAVE = 1024;
const MAX_TAGS_QUERY = 16;
const MAX_ACKS = 64;
const MAX_ACK_TAGS = 512;
const MAX_LAST_SEQS = 64;
const MAX_LIMIT = 500;
const RESPONSE_CAP = MiB;
const UPLOADS_GLOBAL = 6;
const UPLOADS_PER_DEVICE = 3;
const GETS_PER_DEVICE = 8;
const PARALLEL_STAT = 16;
const FLUSH_MS = 60_000;
const STATFS_MS = 30_000;
const PUSH_MS = 1000;
const TMP_MAX_AGE_MS = 3_600_000;
// The vault (relay 1.3).
const MAX_VAULT_BODY = 65_536;                                // sealed bytes of one ref body
const MAX_VAULT_CHARS = Math.ceil((MAX_VAULT_BODY * 4) / 3);  // the same as base64url: 87,382 characters
const MAX_REF_PINS = 16;
const MAX_PIN_IDS = 65_536;
const PIN_LINE = 65;                                          // 64 hex + "\n"
const MAX_REFS_PER_DEVICE = 256;
const VAULT_HIST = 10;                                        // versions kept per ref, the current one included
const MAX_MISSING = 1024;                                     // ids listed in one E_MISSING answer of PUT /pins
const PIN_BATCH = 1024;                                       // pin set objects refreshed per hold of the log mutex
const RECOUNT_MS = 600_000;                                   // a full vault is counted again at most this often
                                                              // (a count is a sweep: it walks the whole store)
// Browser devices (relay 1.4).
const MAX_WEB_REFS = 64;                                      // vault refs one browser device may own
const GONE_BROWSERS = 256;                                    // removed browser devices whose id is kept
const WEB_VAULT_SHARE = 0.85;                                 // browsers write nothing above this part of the vault
// Short refs (relay 1.5).
const MAX_SHORT_IDS = 262_144;                                // ids on the short list (17 MB of vault/short.ids)
const SHORT_GRACE_MS = DAY_MS;                                // a short-listed id nothing refreshed for this long goes
const SHORT_WARN_AGAIN = 0.9;                                 // "the short list is full" is logged again below this part
// A pin set proven (all its objects refreshed) this recently is complete: none of its objects can have gone, not
// even by the short rule (relay 1.4 trusted it for the TTL). PUT /pins proves it again when it is older than half.
const PIN_TRUST_MS = SHORT_GRACE_MS;
const PIN_RENEW_MS = PIN_TRUST_MS / 2;
const BODY_CAP = { devices: 4096, self: 4096, have: 80 * 1024, log: MiB, ack: 16 * 1024, reset: 4096, vault: 128 * 1024, vdel: 4096 };

/** An answer other than 2xx: {ok:false, code, e, ...data}. */
class HttpError extends Error {
  constructor(status, code, message, data = {}, headers = {}) {
    super(message);
    this.status = status;
    this.code = code;
    this.data = data;
    this.headers = headers;
  }
}
const badRequest = (what) => new HttpError(400, 'E_BADREQ', `bad request: ${what}`);

/** Serialises async sections: run(fn) waits for every earlier fn. */
function makeMutex() {
  let tail = Promise.resolve();
  return (fn) => {
    const run = tail.then(() => fn());
    tail = run.then(() => {}, () => {});
    return run;
  };
}

/** `YYYYMMDD` (UTC) of a time in ms. */
const dayOf = (ms) => new Date(ms).toISOString().slice(0, 10).replace(/-/g, '');

const hashSecret = (secret) => crypto.createHash('sha256').update(String(secret), 'utf8').digest('base64url');

/** Runs fn over items, at most n at a time. */
async function mapLimit(items, n, fn) {
  const out = new Array(items.length);
  let next = 0;
  const worker = async () => {
    while (next < items.length) {
      const i = next++;
      out[i] = await fn(items[i], i);
    }
  };
  await Promise.all(Array.from({ length: Math.min(n, items.length) }, worker));
  return out;
}

async function statOrNull(p) {
  try {
    return await fsp.stat(p);
  } catch (e) {
    if (e.code === 'ENOENT' || e.code === 'ENOTDIR') return null;
    throw e;
  }
}

async function readdirOrEmpty(dir) {
  try {
    return await fsp.readdir(dir);
  } catch (e) {
    if (e.code === 'ENOENT') return [];
    throw e;
  }
}

/** Writes all of buf (append mode: position null). A write that makes no progress is a full disk. */
async function writeAll(fh, buf) {
  let off = 0;
  while (off < buf.length) {
    const { bytesWritten } = await fh.write(buf, off, buf.length - off, null);
    if (!(bytesWritten > 0)) throw Object.assign(new Error('short write'), { code: 'ENOSPC' });
    off += bytesWritten;
  }
}

/**
 * Feeds every chunk of `req` to `onChunk` (awaited, in order, with the stream paused meanwhile). Resolves with
 * the byte count once the body ended; rejects with what onChunk throws (the rest of the body is left unread, the
 * request is not destroyed here so an answer can still be sent) or when the client went away.
 */
function consume(req, onChunk) {
  return new Promise((resolve, reject) => {
    let n = 0;
    let busy = false;
    let ended = false;
    let done = false;
    const cleanup = () => {
      req.off('data', onData);
      req.off('end', onEnd);
      req.off('error', onGone);
      req.off('close', onGone);
    };
    const finish = (err) => {
      if (done) return;
      done = true;
      cleanup();
      if (err) {
        req.pause();
        reject(err);
      } else {
        resolve(n);
      }
    };
    const onData = (c) => {
      n += c.length;
      busy = true;
      req.pause();
      Promise.resolve()
        .then(() => onChunk(c, n))
        .then(() => {
          busy = false;
          if (done) return;
          if (ended) finish(null);
          else req.resume();
        }, finish);
    };
    const onEnd = () => {
      ended = true;
      if (!busy) finish(null);
    };
    const onGone = () => {
      if (!ended) finish(new HttpError(400, 'E_BADREQ', 'the request was interrupted'));
    };
    // The client may have gone while the caller awaited something (statfs, open): its 'close' has fired
    // already and would never come again, leaving this promise (and the caller's upload slots) hanging.
    if (req.destroyed) {
      finish(new HttpError(400, 'E_BADREQ', 'the request was interrupted'));
      return;
    }
    req.on('data', onData);
    req.once('end', onEnd);
    req.once('error', onGone);
    req.once('close', onGone);
  });
}

/** A whole-number setting from the environment, or `def` (with a WARN) when it is out of range. */
function intSetting(env, name, def, min, max, log) {
  const raw = String(env[name] ?? '').trim();
  if (!raw) return def;
  const n = Number(raw);
  if (!/^\d+$/.test(raw) || !Number.isSafeInteger(n) || n < min || n > max) {
    log('WARN', `sync: ${name}=${raw} is not a whole number from ${min} to ${max}; using ${def}`);
    return def;
  }
  return n;
}

/**
 * @param {{dataDir: string|null, env: object, keyMatches: (k: string) => boolean, clientIp: (req) => string,
 *          makeLimiter: (o: {windowMs: number, max: number}) => {blocked(k): boolean, hit(k): void},
 *          log: (lvl: string, ...a: any[]) => void, notify: (msg: object, exceptMachine: string|null) => void,
 *          isOnline?: (machineId: string) => boolean, lastSeen?: (machineId: string) => number|null}} o
 *          isOnline / lastSeen: the relay's view of a PC's control socket (GET /sync/v1/vault `machines`).
 * @returns {{readonly enabled: boolean, handle(req, res): Promise<void>, hello(): object|null, start(): Promise<void>,
 *            flush(): Promise<void>}}
 */
export function createSync({ dataDir, env = process.env, keyMatches, clientIp, makeLimiter, log, notify, isOnline = () => false, lastSeen: lastSeenOf = () => null }) {
  const switchedOff = String(env.SYNC ?? '').trim() === '0';
  let enabled = !!dataDir && !switchedOff;
  if (!enabled) {
    log('WARN', `sync: off: ${switchedOff ? 'SYNC=0' : 'RELAY_DATA is not usable (see the line above)'}; Upload/Get is turned off on this relay`);
  }

  const QUOTA = intSetting(env, 'SYNC_QUOTA_MB', 512, 1, 65_536, log) * MiB;
  const TTL_DAYS = intSetting(env, 'SYNC_TTL_DAYS', 30, 1, 365, log);
  const TTL_MS = TTL_DAYS * DAY_MS;
  const FLOOR = intSetting(env, 'SYNC_MIN_FREE_MB', 500, 0, 1_000_000_000_000, log) * MiB;
  const MAX_OBJ = intSetting(env, 'SYNC_MAX_OBJ', MiB, 65_536, MiB, log);
  const SWEEP_MS = intSetting(env, 'SYNC_SWEEP_MS', 21_600_000, 100, 7 * DAY_MS, log);
  const MAX_DEVICES = intSetting(env, 'SYNC_MAX_DEVICES', 32, 1, 256, log);
  // The vault's share of the store: its own files plus the objects its refs keep (they count in QUOTA too).
  const VAULT_SETTING = intSetting(env, 'VAULT_QUOTA_MB', 256, 1, 65_536, log) * MiB;
  const VAULT_QUOTA = Math.min(VAULT_SETTING, QUOTA);
  if (String(env.VAULT_QUOTA_MB ?? '').trim() && VAULT_SETTING > QUOTA) {
    log('WARN', `sync: VAULT_QUOTA_MB is a share of SYNC_QUOTA_MB; using ${QUOTA / MiB}`);
  }
  // Relay 1.4: what one browser device may keep in the vault (its refs, their histories and the objects they
  // list), store in one UTC day, and how many browser devices there may be (they count in SYNC_MAX_DEVICES too).
  const WEB_DEVICE = intSetting(env, 'WEB_DEVICE_MB', 32, 1, 65_536, log) * MiB;
  const WEB_UPLOAD = intSetting(env, 'WEB_UPLOAD_MB', 128, 1, 65_536, log) * MiB;
  const MAX_BROWSERS = intSetting(env, 'SYNC_MAX_BROWSERS', 8, 0, 256, log);
  const LIMITS = { obj: MAX_OBJ, log: MAX_BODY, have: MAX_HAVE, records: MAX_RECORDS, objs: MAX_OBJS };

  const root = dataDir ? path.resolve(dataDir) : '';
  const D = {
    log: path.join(root, 'log'),
    idx: path.join(root, 'idx'),
    obj: path.join(root, 'obj'),
    tmp: path.join(root, 'tmp'),
    vault: path.join(root, 'vault'),
    refs: path.join(root, 'vault', 'refs'),
    pins: path.join(root, 'vault', 'pins'),
    short: path.join(root, 'vault', 'short.ids'),
    meta: path.join(root, 'meta.json'),
    devices: path.join(root, 'devices.json'),
  };

  let started = false;
  let starting = false;
  let meta = { v: 1, epoch: '', created: 0, used: 0, head: 0, gen: 0, pinned: 0 };
  /** Last seq written; `committed` = last seq whose idx lines are written (GET /log never returns newer). */
  let head = 0;
  let committed = 0;
  let used = 0;
  /** Bytes of PUTs in progress (counted against the quota before they are read). */
  let reserved = 0;
  /** id → device (see devices.json). */
  const devices = new Map();
  /**
   * Relay 1.4: machineId → id of the removed browser devices (the last GONE_BROWSERS). The same browser set up
   * again gets its id back, with a new secret: the refs it made are its own again (it can send its edits on).
   */
  const goneBrowsers = new Map();
  const shards = new Set();
  let segment = null; // {day, fh, size}
  let dirty = false;
  let flushTimer = null;
  let sweepTimer = null;
  /** While a sweep counts objects: ids stored meanwhile → size (counted once, skipped by the walk). */
  let sweepStored = null;
  let uploadsGlobal = 0;
  const uploadsPer = new Map();
  const getsPer = new Map();
  let freeCache = { at: 0, value: null };
  const pushes = new Map(); // author dev id → {machine, tags: Set}
  let pushTimer = null;

  // The vault (relay 1.3). `gen` moves with every change of a ref, at the moment the change becomes visible
  // (GET /vault's ETag); a new version takes its number from `verClock` (above every earlier one, ≥ now in ms).
  let gen = 0;
  let verClock = 0;
  /** tag → {ver, prev, at, dev, own, bytes, size, histSize, histLines (null = not counted yet), short} */
  const refs = new Map();
  /** Bytes of the vault's own files (refs, their histories, pin sets); in `used` too. */
  let vaultFiles = 0;
  /** Bytes of the objects kept by kept ref versions: exact after each sweep, estimated (never less) between. */
  let vaultPinned = 0;
  /** While a sweep counts the vault: pinned bytes added meanwhile. */
  let sweepPinned = null;
  /** When the vault was last counted (the time its kept set was read), when a ref was last removed, and when a
   *  ref version was last written (a count that nothing changed since cannot free anything). */
  let countedAt = 0;
  let shrunkAt = 0;
  let changedAt = 0;
  let sweeping = false;
  /** pin set id → bytes of its objects, as PUT /pins found them (since the start). */
  const pinSizes = new Map();
  const vpushes = new Map(); // tag → {ver, dev, machine}
  let vpushTimer = null;
  /** Vault operations in progress; a reset waits for them (vaultHold keeps new ones out meanwhile). */
  let vaultBusy = 0;
  let vaultHold = null;
  let vaultIdle = null;
  /** Browser device id → {day, bytes, pending}: bytes stored that UTC day, and PUTs in progress (relay 1.4; in
   *  memory only, so it starts again after a restart). */
  const webUploads = new Map();
  /** Relay 1.5: the short list (vault/short.ids), the ids put on it while a sweep runs (null otherwise), whether
   *  it changed since it was written, and whether "the short list is full" was logged. */
  const shortIds = new Set();
  let shortAdded = null;
  let shortDirty = false;
  let shortFull = false;

  const logLock = makeMutex();     // POST /log, idx compaction, reset; the vault's proofs that objects exist
  const maintLock = makeMutex();   // sweep and reset (never both)
  const writeLock = makeMutex();   // meta.json / devices.json, one at a time
  const objLocks = new Map();      // id → tail promise (finalising one object at a time)
  const refLocks = new Map();      // vault tag → tail promise (one change or read of a ref at a time)
  const webWriteLock = makeMutex(); // relay 1.4: the browsers' ref writes, one at a time (see putRef)

  const syncFailLimiter = makeLimiter({ windowMs: 600_000, max: 10 });
  const deviceLimiter = makeLimiter({ windowMs: 60_000, max: 600 });
  const DUMMY_HASH = hashSecret(crypto.randomBytes(32).toString('base64url'));

  const objPath = (id) => path.join(D.obj, id.slice(0, 2), id);
  const segPath = (day) => path.join(D.log, `${day}.jsonl`);
  const idxPath = (tag) => path.join(D.idx, `${tag}.idx`);
  const tmpName = (base) => path.join(D.tmp, `${base}.${crypto.randomBytes(6).toString('hex')}.tmp`);
  const refPath = (tag) => path.join(D.refs, `${tag}.json`);
  const histPath = (tag) => path.join(D.refs, `${tag}.hist.jsonl`);
  const pinPath = (id) => path.join(D.pins, id);
  const short = (id) => `…${String(id).slice(-6)}`;

  /** Serialises fn per key of `locks` (key → tail promise). */
  function keyedLock(locks, key, fn) {
    const prev = locks.get(key) ?? Promise.resolve();
    const run = prev.then(() => fn());
    const tail = run.then(() => {}, () => {});
    locks.set(key, tail);
    tail.then(() => {
      if (locks.get(key) === tail) locks.delete(key);
    });
    return run;
  }
  const withObjLock = (id, fn) => keyedLock(objLocks, id, fn);
  const withRefLock = (tag, fn) => keyedLock(refLocks, tag, fn);

  /** A vault operation: waits while a reset empties the vault. */
  async function vaultOp(fn) {
    while (vaultHold) await vaultHold;
    vaultBusy++;
    try {
      return await fn();
    } finally {
      vaultBusy--;
      if (vaultBusy === 0 && vaultIdle) {
        const idle = vaultIdle;
        vaultIdle = null;
        idle();
      }
    }
  }

  /** Runs fn with no vault operation under way: the running ones finish first, new ones wait for fn. */
  async function vaultExclusive(fn) {
    while (vaultHold) await vaultHold;
    let open;
    vaultHold = new Promise((r) => { open = r; });
    try {
      if (vaultBusy > 0) await new Promise((r) => { vaultIdle = r; });
      return await fn();
    } finally {
      vaultHold = null;
      open();
    }
  }

  // ------------------------------------------------------------------------------------------- answers

  function reply(req, res, status, obj, headers = {}) {
    if (res.headersSent || res.writableEnded || res.destroyed) return;
    const body = JSON.stringify(obj);
    const h = {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Content-Length': Buffer.byteLength(body),
      ...headers,
    };
    // A request without a body is not `complete` yet while its handler runs synchronously (a GET answered at
    // once): only a body left unread closes the connection.
    if (!req.complete && hasBody(req)) {
      // The body was not (fully) read: never drain it. Answer, then drop the connection.
      h.Connection = 'close';
      res.once('finish', () => req.socket?.destroy());
    }
    res.writeHead(status, h);
    res.end(body);
  }

  const fail = (req, res, err) => reply(req, res, err.status, { ok: false, code: err.code, e: err.message, ...err.data }, err.headers);

  /** ENOSPC / EDQUOT → 507; an HttpError passes; anything else is rethrown as is. */
  function diskError(e) {
    if (e instanceof HttpError) return e;
    if (e && (e.code === 'ENOSPC' || e.code === 'EDQUOT')) return fullError(true);
    return e;
  }

  function fullError(disk) {
    const mb = (n) => Math.round(n / MiB);
    const e = disk
      ? "the relay's disk is almost full"
      : `the relay's sync space is full (${mb(used)} of ${mb(QUOTA)} MB): uploads older than ${TTL_DAYS} days are removed automatically`;
    return new HttpError(507, 'E_FULL', e, { used, quota: QUOTA, ttlDays: TTL_DAYS, ...(disk ? { disk: true } : {}) });
  }

  // ------------------------------------------------------------------------------------------- disk space

  async function freeBytes() {
    if (Date.now() - freeCache.at < STATFS_MS) return freeCache.value;
    let value = null;
    try {
      const s = await fsp.statfs(root);
      value = Number(s.bavail) * Number(s.bsize);
      if (!Number.isFinite(value)) value = null;
    } catch {
      value = null; // unknown: the floor is not checked (ENOSPC / EDQUOT still map to 507)
    }
    freeCache = { at: Date.now(), value };
    return value;
  }

  /** 507 unless `len` more bytes fit the quota and the free-disk floor (reserved uploads included). */
  async function checkSpace(len) {
    if (used + reserved + len > QUOTA) throw fullError(false);
    const free = await freeBytes();
    if (free !== null && free < FLOOR + reserved + len) throw fullError(true);
  }

  // ------------------------------------------------------------------------------------------- state files

  /** rename(2), tried again a few times while Windows says the target is in use. */
  async function renameRetry(from, to) {
    for (let i = 0; ; i++) {
      try {
        await fsp.rename(from, to);
        return;
      } catch (e) {
        if (i >= 4 || !['EPERM', 'EBUSY', 'EACCES'].includes(e.code)) throw e;
        await new Promise((r) => setTimeout(r, 25 * (i + 1)));
      }
    }
  }

  /** Atomic write of a string (UTF-8) or a Buffer: tmp + fsync + rename, 0600. */
  async function atomicWrite(file, data) {
    const tmp = tmpName(path.basename(file));
    let fh = null;
    try {
      fh = await fsp.open(tmp, 'wx', 0o600);
      await fh.writeFile(data);
      await fh.sync();
      await fh.close();
      fh = null;
      await renameRetry(tmp, file);
    } catch (e) {
      if (fh) await fh.close().catch(() => {});
      await fsp.rm(tmp, { force: true }).catch(() => {});
      throw e;
    }
  }

  /** Atomic JSON write (tmp + fsync + rename, 0600); writes never overlap. */
  function writeJson(file, obj) {
    return writeLock(() => atomicWrite(file, `${JSON.stringify(obj, null, 1)}\n`));
  }

  const devicesDoc = () => ({ v: 1, devices: [...devices.values()], goneBrowsers: [...goneBrowsers] });
  const metaDoc = () => ({ v: 1, epoch: meta.epoch, created: meta.created, used, head, gen, pinned: vaultPinned });

  async function saveDevices() {
    await writeJson(D.devices, devicesDoc());
  }

  async function saveMeta() {
    await writeJson(D.meta, metaDoc());
  }

  /** lastSeen, last and acks are written lazily (60 s), and by flush(). */
  function markDirty() {
    dirty = true;
    scheduleFlush();
  }

  /** flushState() within FLUSH_MS (devices.json when dirty, the short list when it changed, meta.json). */
  function scheduleFlush() {
    if (flushTimer || !started) return;
    flushTimer = setTimeout(() => {
      flushTimer = null;
      flushState().catch((e) => log('WARN', `sync: cannot save the sync state (${e.code || e.message})`));
    }, FLUSH_MS);
    flushTimer.unref();
  }

  async function flushState() {
    if (!started) return;
    const wasDirty = dirty;
    dirty = false;
    if (wasDirty) {
      try {
        await saveDevices();
      } catch (e) {
        dirty = true; // written by the next flush
        throw e;
      }
    }
    let shortError = null;
    if (shortDirty) {
      try {
        await saveShort();
      } catch (e) {
        shortError = e; // written by the next flush (saveShort keeps it dirty)
      }
    }
    await saveMeta();
    if (shortError) throw shortError;
  }

  // ------------------------------------------------------------------------------------------- the short list

  /** Relay 1.5: vault/short.ids (one id + "\n" each), written whole: tmp + fsync + rename, 0600. */
  async function saveShort() {
    shortDirty = false;
    try {
      await writeLock(() => atomicWrite(D.short, [...shortIds].map((id) => `${id}\n`).join('')));
    } catch (e) {
      shortDirty = true;
      throw e;
    }
  }

  function markShort() {
    shortDirty = true;
    scheduleFlush();
  }

  /** Writes the short list now (a log record listed one of its objects: a crash must not put it back on the
   *  list, the record needs it for TTL + 1 day); a failure is logged, the next flush tries again. */
  function saveShortSoon() {
    return saveShort().catch((e) => log('WARN', `sync: cannot save vault/short.ids (${e.code || e.message}); trying again later`));
  }

  /**
   * Puts an object or pin set id on the short list (the sweep removes it once nothing kept and nothing refreshed
   * it for SHORT_GRACE_MS). False when the list is full: the id follows the normal rule (TTL + 1 day).
   */
  function addShort(id) {
    if (shortIds.has(id)) return true;
    if (shortIds.size >= MAX_SHORT_IDS) {
      if (!shortFull) {
        shortFull = true;
        log('WARN', `sync: the short list is full (${MAX_SHORT_IDS} ids): more pieces of short refs are kept for SYNC_TTL_DAYS + 1 day, as other pieces`);
      }
      return false;
    }
    shortIds.add(id);
    if (shortAdded) shortAdded.add(id);
    markShort();
    return true;
  }

  /** Takes an id off the short list (it follows the normal rule again) → whether it was on it. */
  function takeShort(id) {
    if (!shortIds.delete(id)) return false;
    if (shortFull && shortIds.size < MAX_SHORT_IDS * SHORT_WARN_AGAIN) shortFull = false;
    markShort();
    return true;
  }

  /**
   * The ids that the versions of `gone` marked short list and no version of `keep` lists go on the short list.
   * (Other refs may list them too: the sweep never removes what a kept version of any ref lists.)
   */
  function toShort(gone, keep) {
    const kept = new Set();
    for (const r of keep) {
      for (const id of r.objs) kept.add(id);
      for (const id of r.pins) kept.add(id);
    }
    for (const r of gone) {
      if (!r.short) continue;
      for (const id of [...r.objs, ...r.pins]) if (!kept.has(id)) addShort(id);
    }
  }

  /** Reads vault/short.ids at the start; a damaged line is skipped, an unreadable file leaves the list empty. */
  async function loadShort() {
    let text;
    try {
      text = await fsp.readFile(D.short, 'latin1');
    } catch (e) {
      if (e.code !== 'ENOENT') log('WARN', `sync: cannot read vault/short.ids (${e.code || e.message}); its pieces are kept for SYNC_TTL_DAYS + 1 day`);
      return;
    }
    let over = 0;
    for (const raw of text.split('\n')) {
      const id = raw.endsWith('\r') ? raw.slice(0, -1) : raw;
      if (!OBJ_RE.test(id) || shortIds.has(id)) continue;
      if (shortIds.size >= MAX_SHORT_IDS) over++;
      else shortIds.add(id);
    }
    if (over) {
      markShort(); // written again without them
      log('WARN', `sync: vault/short.ids lists more than ${MAX_SHORT_IDS} ids; the other ${over} are kept for SYNC_TTL_DAYS + 1 day, as other pieces`);
    }
  }

  function readJsonFile(file) {
    let text;
    try {
      text = fs.readFileSync(file, 'utf8');
    } catch (e) {
      if (e.code === 'ENOENT') return null;
      throw e;
    }
    try {
      return JSON.parse(text.replace(/^\uFEFF/, ''));
    } catch {
      return undefined;
    }
  }

  function setAside(file, why) {
    const bad = `${file}.corrupt`;
    try {
      fs.renameSync(file, bad);
    } catch { /* best effort */ }
    log('WARN', `sync: ${path.basename(file)} ${why}; moved it to ${path.basename(bad)}`);
  }

  function loadMeta() {
    const raw = readJsonFile(D.meta);
    const now = Date.now();
    const okNum = (v) => (Number.isSafeInteger(v) && v >= 0 ? v : 0);
    if (raw && typeof raw === 'object' && EPOCH_RE.test(raw.epoch)) {
      meta = { v: 1, epoch: raw.epoch, created: okNum(raw.created) || now, used: okNum(raw.used), head: okNum(raw.head), gen: okNum(raw.gen), pinned: okNum(raw.pinned) };
      return false;
    }
    if (raw !== null) setAside(D.meta, 'is not valid (a new epoch makes every computer fetch again)');
    meta = { v: 1, epoch: crypto.randomBytes(8).toString('hex'), created: now, used: 0, head: 0, gen: 0, pinned: 0 };
    return true;
  }

  function cleanDevice(d) {
    if (!d || typeof d !== 'object' || !DEV_RE.test(d.id) || !MACHINE_RE.test(d.machineId)) return null;
    if (typeof d.secretHash !== 'string' || d.secretHash.length !== 43) return null;
    const num = (v) => (Number.isSafeInteger(v) && v >= 0 ? v : 0);
    const seqs = Array.isArray(d.last?.seqs)
      ? d.last.seqs.filter((p) => Array.isArray(p) && p.length === 2 && Number.isSafeInteger(p[0]) && Number.isSafeInteger(p[1])).slice(-MAX_LAST_SEQS)
      : [];
    const acks = {};
    if (d.acks && typeof d.acks === 'object') {
      for (const [tag, seq] of Object.entries(d.acks)) if (STAG_RE.test(tag) && Number.isSafeInteger(seq) && seq >= 0) acks[tag] = seq;
    }
    return {
      id: d.id,
      machineId: d.machineId,
      name: typeof d.name === 'string' ? cleanName(d.name) || d.machineId : d.machineId,
      kind: d.kind === 'browser' ? 'browser' : 'computer', // a device of relay 1.2 is a computer
      kid: typeof d.kid === 'string' && KID_RE.test(d.kid) ? d.kid : null,
      secretHash: d.secretHash,
      createdAt: num(d.createdAt),
      createdBy: d.createdBy === 'key' || DEV_RE.test(d.createdBy) ? d.createdBy : 'key',
      lastSeen: num(d.lastSeen) || null,
      last: { dseq: num(d.last?.dseq), seqs },
      acks,
    };
  }

  function loadDevices() {
    const raw = readJsonFile(D.devices);
    if (raw === null) return;
    if (!raw || typeof raw !== 'object' || !Array.isArray(raw.devices)) {
      setAside(D.devices, 'is not valid: every computer registers again');
      return;
    }
    for (const d of raw.devices) {
      const c = cleanDevice(d);
      if (c && !devices.has(c.id)) devices.set(c.id, c);
    }
    const gone = Array.isArray(raw.goneBrowsers) ? raw.goneBrowsers.slice(-GONE_BROWSERS) : [];
    for (const g of gone) {
      if (Array.isArray(g) && WEB_ID_RE.test(g[0]) && DEV_RE.test(g[1]) && !devices.has(g[1])) goneBrowsers.set(g[0], g[1]);
    }
  }

  /** True: `id` is a browser device's, or a removed browser's that is kept (it comes back when that browser is set up again). */
  function browserId(id) {
    const d = devices.get(id);
    if (d) return d.kind === 'browser';
    for (const g of goneBrowsers.values()) if (g === id) return true;
    return false;
  }

  /** A removed browser device: its id is kept for its machineId (the newest GONE_BROWSERS). */
  function rememberGone(d) {
    if (d.kind !== 'browser' || !WEB_ID_RE.test(d.machineId)) return;
    goneBrowsers.delete(d.machineId);
    goneBrowsers.set(d.machineId, d.id);
    while (goneBrowsers.size > GONE_BROWSERS) goneBrowsers.delete(goneBrowsers.keys().next().value);
  }

  /** A ref version as stored (vault/refs), checked; null when it is not one. */
  function cleanRef(r, tag) {
    if (!r || typeof r !== 'object' || r.tag !== tag) return null;
    const ids = (a, max) => (Array.isArray(a) && a.length <= max && a.every((x) => typeof x === 'string' && OBJ_RE.test(x)) ? a : null);
    const objs = ids(r.objs, MAX_OBJS);
    const pins = ids(r.pins, MAX_REF_PINS);
    const num = (v, min) => Number.isSafeInteger(v) && v >= min;
    if (!objs || !pins || !num(r.ver, 1) || !num(r.prev, 0) || !num(r.at, 0) || !DEV_RE.test(r.dev)) return null;
    if (typeof r.body !== 'string' || r.body.length > MAX_VAULT_CHARS || !B64URL_RE.test(r.body)) return null;
    return {
      tag,
      ver: r.ver,
      prev: r.prev,
      at: r.at,
      dev: r.dev,
      own: typeof r.own === 'string' && DEV_RE.test(r.own) ? r.own : r.dev,
      bytes: num(r.bytes, 0) ? r.bytes : 0,
      objs,
      pins,
      body: r.body,
      short: r.short === true, // relay 1.5: a version marked short (absent: not)
    };
  }

  /** The header of a ref kept in memory. */
  const headOf = (rec, size, histSize, histLines) => ({
    ver: rec.ver, prev: rec.prev, at: rec.at, dev: rec.dev, own: rec.own, bytes: rec.bytes, size, histSize, histLines, short: rec.short,
  });

  /** Reads the refs' headers, drops histories without a ref and counts the vault's files. */
  async function loadVault() {
    const names = await readdirOrEmpty(D.refs);
    const present = new Set(names);
    let files = 0;
    let top = 0;
    for (const name of names) {
      const tag = REF_FILE_RE.exec(name)?.[1];
      if (!tag) {
        const orphan = HIST_FILE_RE.exec(name)?.[1];
        if (orphan && !present.has(`${orphan}.json`)) await fsp.rm(path.join(D.refs, name), { force: true }).catch(() => {});
        continue;
      }
      const file = path.join(D.refs, name);
      let rec = null;
      let size = 0;
      try {
        const text = await fsp.readFile(file, 'utf8');
        size = Buffer.byteLength(text, 'utf8');
        rec = cleanRef(JSON.parse(text), tag);
      } catch {
        rec = null;
      }
      if (!rec) {
        setAside(file, 'is not a valid vault ref');
        continue;
      }
      const hist = await statOrNull(histPath(tag));
      refs.set(tag, headOf(rec, size, hist ? hist.size : 0, null));
      files += size + (hist ? hist.size : 0);
      top = Math.max(top, rec.ver);
    }
    for (const name of await readdirOrEmpty(D.pins)) {
      if (!OBJ_RE.test(name)) continue;
      const st = await statOrNull(path.join(D.pins, name));
      if (st) files += st.size;
    }
    vaultFiles = files;
    vaultPinned = meta.pinned;
    // Never below an earlier gen or version, and new after every start (a change just before a crash may
    // not be in meta.json): pollers read the list once more.
    gen = Math.max(meta.gen, top, Date.now());
    verClock = gen;
  }

  /** Cuts a crash-torn last line (no "\n") off `file`; returns the file's size afterwards. */
  async function repairTail(file) {
    const fh = await fsp.open(file, 'r+');
    try {
      const { size } = await fh.stat();
      if (size === 0) return 0;
      const one = Buffer.alloc(1);
      await fh.read(one, 0, 1, size - 1);
      if (one[0] === 0x0a) return size;
      const span = Math.min(size, 256 * 1024);
      const buf = Buffer.alloc(span);
      await fh.read(buf, 0, span, size - span);
      const nl = buf.lastIndexOf(0x0a);
      if (nl < 0 && span < size) return size; // no line end in 256 KiB: not ours to judge
      const keep = nl < 0 ? 0 : size - span + nl + 1;
      await fh.truncate(keep);
      log('WARN', `sync: cut an unfinished line off ${path.relative(root, file)} (an interrupted write)`);
      return keep;
    } finally {
      await fh.close();
    }
  }

  /** The highest seq in the newest log segments (their tails); 0 when there is none. */
  async function recoverHead() {
    const days = (await readdirOrEmpty(D.log)).map((n) => SEG_RE.exec(n)?.[1]).filter(Boolean).sort().reverse();
    for (const day of days.slice(0, 3)) {
      const file = segPath(day);
      const size = await repairTail(file);
      if (size === 0) continue;
      const span = Math.min(size, 256 * 1024);
      const fh = await fsp.open(file, 'r');
      try {
        const buf = Buffer.alloc(span);
        await fh.read(buf, 0, span, size - span);
        const lines = buf.toString('utf8').split('\n');
        for (let i = lines.length - 1; i >= 0; i--) {
          const m = /^\{"seq":(\d{1,16}),/.exec(lines[i]);
          if (m) return Number(m[1]);
        }
      } finally {
        await fh.close();
      }
    }
    return 0;
  }

  // ------------------------------------------------------------------------------------------- start / flush

  async function start() {
    if (!enabled || started || starting) return;
    starting = true;
    try {
      for (const d of [root, D.log, D.idx, D.obj, D.tmp, D.vault, D.refs, D.pins]) await fsp.mkdir(d, { recursive: true, mode: 0o700 });
      await fsp.access(root, fs.constants.W_OK);
      for (const n of await readdirOrEmpty(D.tmp)) await fsp.rm(path.join(D.tmp, n), { recursive: true, force: true });
      const fresh = loadMeta();
      loadDevices();
      await loadVault();
      await loadShort();
      used = meta.used;
      for (const n of await readdirOrEmpty(D.idx)) if (IDX_FILE_RE.test(n)) await repairTail(path.join(D.idx, n));
      head = Math.max(meta.head, await recoverHead());
      committed = head;
      for (const n of await readdirOrEmpty(D.obj)) if (SHARD_RE.test(n)) shards.add(n);
      started = true;
      if (fresh) await saveMeta();
      scheduleSweep(Math.min(30_000, SWEEP_MS));
      log('INFO', `sync: ready (epoch ${meta.epoch.slice(0, 6)}…, ${devices.size} device(s), quota ${QUOTA / MiB} MB, uploads kept ${TTL_DAYS} days, objects ≤ ${MAX_OBJ} bytes, vault ${refs.size} ref(s), ≤ ${VAULT_QUOTA / MiB} MB)`);
      // A PC that connected while the store was starting got `hello.sync: null`: it fetches now.
      try {
        notify({ t: 'sync', seq: committed, tags: null, epoch: meta.epoch }, null);
      } catch (e) {
        log('WARN', `sync: push failed (${e.message})`);
      }
    } catch (e) {
      started = false;
      enabled = false;
      log('WARN', `sync: off: cannot use ${root} (${e.code || e.message}); Upload/Get is turned off on this relay`);
    } finally {
      starting = false;
    }
  }

  async function flush() {
    if (!started) return;
    if (flushTimer) {
      clearTimeout(flushTimer);
      flushTimer = null;
    }
    if (pushTimer) {
      clearTimeout(pushTimer);
      firePush();
    }
    if (vpushTimer) {
      clearTimeout(vpushTimer);
      fireVaultPush();
    }
    try {
      await flushState();
    } catch (e) {
      log('WARN', `sync: cannot save the sync state (${e.code || e.message})`);
    }
    await logLock(async () => {
      if (segment) {
        const s = segment;
        segment = null;
        await s.fh.close().catch(() => {});
      }
    });
  }

  function hello() {
    return enabled && started ? { api: 1, epoch: meta.epoch, head: committed, vault: gen, web: 1, short: 1 } : null;
  }

  // ------------------------------------------------------------------------------------------- routing

  const hasBody = (req) => req.headers['transfer-encoding'] !== undefined || (req.headers['content-length'] !== undefined && req.headers['content-length'] !== '0');

  /** {name, methods, auth: 'device'|'any', cap, id?} for a path below /sync/v1/, or an HttpError. */
  function routeOf(rest) {
    const [a, b] = rest;
    if (rest.length === 1 && a === 'devices') return { name: 'devices', methods: ['POST', 'GET'] };
    if (rest.length === 2 && a === 'devices' && b === 'self') return { name: 'self', methods: ['POST'] };
    if (rest.length === 2 && a === 'devices') {
      if (!DEV_RE.test(b)) throw new HttpError(404, 'E_NOTFOUND', 'no such device');
      return { name: 'device', methods: ['DELETE'], id: b };
    }
    if (rest.length === 2 && a === 'obj' && b === 'have') return { name: 'have', methods: ['POST'] };
    if (rest.length === 2 && a === 'obj') {
      if (!OBJ_RE.test(b)) throw badRequest('object ids are 64 lowercase hex characters');
      return { name: 'obj', methods: ['PUT', 'GET'], id: b };
    }
    if (rest.length === 1 && a === 'log') return { name: 'log', methods: ['POST', 'GET'] };
    if (rest.length === 1 && a === 'ack') return { name: 'ack', methods: ['POST'] };
    if (rest.length === 1 && a === 'usage') return { name: 'usage', methods: ['GET'] };
    if (rest.length === 1 && a === 'reset') return { name: 'reset', methods: ['POST'] };
    if (rest.length === 1 && a === 'vault') return { name: 'vault', methods: ['GET'] };
    if (rest.length === 2 && a === 'vault') {
      if (!STAG_RE.test(b)) throw badRequest('vault tags are 32 lowercase hex characters');
      return { name: 'vref', methods: ['GET', 'PUT', 'DELETE'], id: b };
    }
    if (rest.length === 2 && a === 'pins') {
      if (!OBJ_RE.test(b)) throw badRequest('pin set ids are 64 lowercase hex characters');
      return { name: 'pins', methods: ['PUT'], id: b };
    }
    throw new HttpError(404, 'E_NOTFOUND', 'not found');
  }

  /** Which calls the relay key may make (everything else needs a device credential). */
  const KEY_ALLOWED = new Set(['devices:POST', 'devices:GET', 'device:DELETE', 'reset:POST']);

  /** What a browser device may not do (relay 1.4): list or register devices, Upload/Get's log, acks and reset,
   *  pin sets. (DELETE /devices/:id, PUT and DELETE /vault/:tag have their own rules for browsers.) */
  const BROWSER_DENIED = new Set(['devices:POST', 'devices:GET', 'log:POST', 'log:GET', 'ack:POST', 'reset:POST', 'pins:PUT']);
  const isBrowser = (dev) => !!dev && dev.kind === 'browser';
  const browserRefused = (what) => new HttpError(403, 'E_FORBIDDEN', `a browser may not ${what}`, { web: true });

  /** From the headers only: {kind:'device', dev} | {kind:'key'}; 401 (counted per address) or 403. */
  function authenticate(req, ip, keyAllowed) {
    const h = req.headers.authorization;
    if (typeof h === 'string' && h.startsWith('TP-Sync ')) {
      const cred = h.slice(8).trim();
      const dot = cred.indexOf('.');
      const id = dot > 0 ? cred.slice(0, dot) : '';
      const secret = dot > 0 ? cred.slice(dot + 1) : '';
      const dev = DEV_RE.test(id) ? devices.get(id) : undefined;
      const given = Buffer.from(hashSecret(secret), 'utf8');
      const want = Buffer.from(dev ? dev.secretHash : DUMMY_HASH, 'utf8');
      const same = given.length === want.length && crypto.timingSafeEqual(given, want);
      if (same && dev && SECRET_RE.test(secret)) return { kind: 'device', dev };
    } else if (typeof h === 'string' && h.startsWith('Bearer ')) {
      if (keyMatches(h.slice(7))) {
        if (keyAllowed) return { kind: 'key', dev: null };
        throw new HttpError(403, 'E_FORBIDDEN', 'this call needs a device credential (TP-Sync), not the relay key');
      }
    }
    syncFailLimiter.hit(ip);
    log('WARN', `sync: bad credential from ${ip}`);
    throw new HttpError(401, 'E_AUTH', 'not authorized: the credential is wrong or this computer was removed from Upload/Get');
  }

  async function readJson(req, cap) {
    const cl = req.headers['content-length'];
    if (cl !== undefined) {
      if (!/^\d{1,12}$/.test(cl)) throw badRequest('Content-Length');
      if (Number(cl) > cap) throw new HttpError(413, 'E_TOOBIG', `request too large (limit ${cap} bytes)`);
    }
    const chunks = [];
    await consume(req, (c, total) => {
      if (total > cap) throw new HttpError(413, 'E_TOOBIG', `request too large (limit ${cap} bytes)`);
      chunks.push(c);
    });
    let v;
    try {
      v = JSON.parse(Buffer.concat(chunks).toString('utf8'));
    } catch {
      throw badRequest('the body is not JSON');
    }
    if (!v || typeof v !== 'object' || Array.isArray(v)) throw badRequest('the body must be a JSON object');
    return v;
  }

  async function handle(req, res) {
    try {
      await dispatch(req, res);
    } catch (err) {
      if (res.headersSent) {
        // A streamed answer (GET /log, GET /obj) failed half-way: no error body can follow, so end it hard
        // rather than leave the client waiting for the rest.
        if (!(err instanceof HttpError)) log('WARN', `sync: ${req.method} answer cut off (${(err && (err.code || err.message)) || err})`);
        res.destroy();
        return;
      }
      if (err instanceof HttpError) {
        fail(req, res, err);
        return;
      }
      const he = diskError(err);
      if (he instanceof HttpError) {
        fail(req, res, he);
        return;
      }
      log('ERROR', `sync: ${req.method} ${String(req.url).replace(/[0-9a-f]{64}/g, (m) => `${m.slice(0, 8)}…`).slice(0, 120)}: ${(err && err.stack) || err}`);
      fail(req, res, new HttpError(500, 'E_INTERNAL', 'internal error on the relay'));
    }
  }

  async function dispatch(req, res) {
    if (!enabled) throw new HttpError(503, 'E_SYNC_OFF', 'Upload/Get is turned off on this relay');
    if (!started) throw new HttpError(503, 'E_BUSY', 'the relay is starting: try again in a moment', {}, { 'Retry-After': '2' });
    const ip = clientIp(req);
    if (syncFailLimiter.blocked(ip)) throw new HttpError(429, 'E_RATE', 'too many failed attempts from this address: wait 10 minutes');
    let pathname;
    try {
      pathname = new URL(req.url, 'http://x').pathname;
    } catch {
      throw badRequest('path');
    }
    const parts = pathname.split('/');
    if (parts[1] !== 'sync' || parts[2] !== 'v1') throw new HttpError(404, 'E_NOTFOUND', 'not found');
    const r = routeOf(parts.slice(3));
    if (!r.methods.includes(req.method)) {
      throw new HttpError(405, 'E_METHOD', `${req.method} is not allowed here`, {}, { Allow: r.methods.join(', ') });
    }
    // DELETE /vault/<tag> carries {expect} (or ?expect=); no other GET or DELETE has a body.
    if ((req.method === 'GET' || (req.method === 'DELETE' && r.name !== 'vref')) && hasBody(req)) {
      throw new HttpError(405, 'E_METHOD', `a ${req.method} request has no body`, {}, { Allow: r.methods.join(', ') });
    }
    const auth = authenticate(req, ip, KEY_ALLOWED.has(`${r.name}:${req.method}`));
    if (auth.dev) {
      if (deviceLimiter.blocked(auth.dev.id)) throw new HttpError(429, 'E_RATE', 'too many requests from this computer: wait a minute');
      deviceLimiter.hit(auth.dev.id);
      auth.dev.lastSeen = Date.now();
      markDirty();
      if (isBrowser(auth.dev) && BROWSER_DENIED.has(`${r.name}:${req.method}`)) throw browserRefused('do this');
    }
    switch (`${r.name}:${req.method}`) {
      case 'devices:POST': return postDevice(req, res, auth);
      case 'devices:GET': return listDevices(req, res, auth);
      case 'self:POST': return postSelf(req, res, auth);
      case 'device:DELETE': return deleteDevice(req, res, auth, r.id);
      case 'have:POST': return postHave(req, res);
      case 'obj:PUT': return putObj(req, res, auth, r.id);
      case 'obj:GET': return getObj(req, res, auth, r.id);
      case 'log:POST': return postLog(req, res, auth);
      case 'log:GET': return getLog(req, res);
      case 'ack:POST': return postAck(req, res, auth);
      case 'usage:GET': return getUsage(req, res, auth);
      case 'reset:POST': return postReset(req, res, auth);
      case 'vault:GET': return listVault(req, res);
      case 'vref:GET': return getRef(req, res, r.id);
      case 'vref:PUT': return putRef(req, res, auth, r.id);
      case 'vref:DELETE': return deleteRef(req, res, auth, r.id);
      case 'pins:PUT': return putPins(req, res, auth, r.id);
      default: throw new HttpError(404, 'E_NOTFOUND', 'not found');
    }
  }

  // ------------------------------------------------------------------------------------------- devices

  function cleanName(s) {
    return Array.from(String(s).replace(CONTROL_RE, '').trim()).slice(0, 64).join('');
  }

  function publicDevice(d) {
    return { id: d.id, machineId: d.machineId, name: d.name, kind: d.kind, kid: d.kid, createdAt: d.createdAt, createdBy: d.createdBy, lastSeen: d.lastSeen };
  }

  function newDeviceId() {
    for (;;) {
      const id = `s_${crypto.randomBytes(12).toString('hex')}`;
      if (!devices.has(id)) return id;
    }
  }

  async function postDevice(req, res, auth) {
    const b = await readJson(req, BODY_CAP.devices);
    if (typeof b.machineId !== 'string' || !MACHINE_RE.test(b.machineId)) throw badRequest('machineId');
    if (typeof b.name !== 'string') throw badRequest('name');
    const name = cleanName(b.name);
    if (!name) throw badRequest('name');
    if (b.kid !== undefined && b.kid !== null && !(typeof b.kid === 'string' && KID_RE.test(b.kid))) throw badRequest('kid');
    // Relay 1.3: what the device is (absent: unchanged, a new device is a computer).
    if (b.kind !== undefined && b.kind !== null && b.kind !== 'computer' && b.kind !== 'browser') throw badRequest('kind (computer or browser)');
    const existing = [...devices.values()].find((d) => d.machineId === b.machineId) ?? null;
    // Relay 1.4: any computer may register a browser device again (it may delete any of them, too).
    if (auth.kind === 'device' && existing && existing.id !== auth.dev.id && existing.createdBy !== auth.dev.id && existing.kind !== 'browser') {
      throw new HttpError(403, 'E_FORBIDDEN', 'only the relay key can change that device');
    }
    // Relay 1.4: what a device is changes only with the relay key; a browser has a "web_" id, a computer never.
    if (auth.kind === 'device' && existing && b.kind && b.kind !== existing.kind) {
      throw new HttpError(403, 'E_FORBIDDEN', 'only the relay key can change what a device is');
    }
    const kind = b.kind || (existing ? existing.kind : 'computer');
    if (kind === 'browser' && !WEB_ID_RE.test(b.machineId)) throw badRequest('machineId (a browser\'s is "web_" and 20 lowercase hex digits)');
    if (kind !== 'browser' && b.machineId.startsWith('web_')) throw badRequest('machineId ("web_" ids are for browsers)');
    if (kind === 'browser' && !(existing && existing.kind === 'browser')) {
      let browsers = 0;
      for (const d of devices.values()) if (d.kind === 'browser') browsers++;
      if (browsers >= MAX_BROWSERS) {
        throw new HttpError(409, 'E_TOOMANY', `this relay already has ${MAX_BROWSERS} browser devices (SYNC_MAX_BROWSERS): remove one first`, { web: true });
      }
    }
    if (!existing && devices.size >= MAX_DEVICES) {
      throw new HttpError(409, 'E_LIMIT', `this relay already has ${MAX_DEVICES} sync devices (SYNC_MAX_DEVICES): remove one first`);
    }
    const secret = crypto.randomBytes(32).toString('base64url');
    const now = Date.now();
    let dev = existing;
    if (dev) {
      dev.secretHash = hashSecret(secret);
      dev.name = name;
      if (b.kid !== undefined) dev.kid = b.kid;
      dev.kind = kind;
      dev.lastSeen = now;
    } else {
      // Relay 1.4: a browser removed before and set up again gets its id back (goneBrowsers).
      const back = kind === 'browser' ? goneBrowsers.get(b.machineId) : undefined;
      goneBrowsers.delete(b.machineId);
      dev = {
        id: back && !devices.has(back) ? back : newDeviceId(),
        machineId: b.machineId,
        name,
        kind,
        kid: b.kid ?? null,
        secretHash: hashSecret(secret),
        createdAt: now,
        createdBy: auth.kind === 'key' ? 'key' : auth.dev.id,
        lastSeen: now,
        last: { dseq: 0, seqs: [] },
        acks: {},
      };
      devices.set(dev.id, dev);
    }
    await saveDevices();
    log('INFO', `sync: device ${short(dev.id)} ${existing ? 'registered again' : 'created'} (by ${auth.kind === 'key' ? 'the relay key' : `device ${short(auth.dev.id)}`})`);
    reply(req, res, 201, { ok: true, id: dev.id, secret, epoch: meta.epoch, limits: LIMITS });
  }

  function listDevices(req, res, auth) {
    const out = { ok: true, devices: [...devices.values()].map(publicDevice) };
    if (auth.dev) out.you = auth.dev.id;
    reply(req, res, 200, out);
  }

  async function postSelf(req, res, auth) {
    const b = await readJson(req, BODY_CAP.self);
    if (b.kid !== undefined && b.kid !== null && !(typeof b.kid === 'string' && KID_RE.test(b.kid))) throw badRequest('kid');
    let name;
    if (b.name !== undefined) {
      if (typeof b.name !== 'string' || !(name = cleanName(b.name))) throw badRequest('name');
    }
    if (b.kid !== undefined) auth.dev.kid = b.kid;
    if (name !== undefined) auth.dev.name = name;
    await saveDevices();
    reply(req, res, 200, { ok: true });
  }

  async function deleteDevice(req, res, auth, id) {
    // Relay 1.4: a browser removes only itself; a computer also any browser device.
    if (isBrowser(auth.dev) && id !== auth.dev.id) throw browserRefused('remove another device');
    const target = devices.get(id);
    if (!target) throw new HttpError(404, 'E_NOTFOUND', 'no such device');
    if (auth.kind === 'device' && target.id !== auth.dev.id) {
      if (target.createdBy !== auth.dev.id && target.kind !== 'browser') {
        throw new HttpError(403, 'E_FORBIDDEN', 'only the relay key can change that device');
      }
    }
    devices.delete(id);
    webUploads.delete(id);
    rememberGone(target);
    await saveDevices();
    log('INFO', `sync: device ${short(id)} removed (by ${auth.kind === 'key' ? 'the relay key' : `device ${short(auth.dev.id)}`})`);
    reply(req, res, 200, { ok: true });
  }

  // ------------------------------------------------------------------------------------------- objects

  async function postHave(req, res) {
    const b = await readJson(req, BODY_CAP.have);
    if (!Array.isArray(b.ids) || b.ids.length > MAX_HAVE || !b.ids.every((id) => typeof id === 'string' && OBJ_RE.test(id))) throw badRequest('ids');
    const found = await mapLimit(b.ids, PARALLEL_STAT, async (id) => (await statOrNull(objPath(id))) !== null);
    reply(req, res, 200, { ok: true, missing: b.ids.filter((_, i) => !found[i]) });
  }

  async function ensureShard(shard, again = false) {
    if (shards.has(shard) && !again) return;
    await fsp.mkdir(path.join(D.obj, shard), { recursive: true, mode: 0o700 });
    shards.add(shard);
  }

  /** A counter of webUploads, moved to today (UTC) when it is from an earlier day. */
  function rollDay(u) {
    const day = dayOf(Date.now());
    if (u.day !== day) {
      u.day = day;
      u.bytes = 0;
    }
    return u;
  }

  /** Bytes a browser device stored today (UTC). */
  function webToday(devId) {
    const u = webUploads.get(devId);
    return u ? rollDay(u).bytes : 0;
  }

  /** Seconds until the next UTC day begins (at least 1). */
  function secondsToTomorrow() {
    const now = Date.now();
    return Math.max(1, Math.ceil(((Math.floor(now / DAY_MS) + 1) * DAY_MS - now) / 1000));
  }

  async function putObj(req, res, auth, id) {
    const cl = req.headers['content-length'];
    if (cl === undefined || !/^\d{1,12}$/.test(cl)) throw new HttpError(411, 'E_LENGTH', 'Content-Length is required');
    const len = Number(cl);
    if (len > MAX_OBJ) throw new HttpError(413, 'E_TOOBIG', `objects are at most ${MAX_OBJ} bytes on this relay (SYNC_MAX_OBJ)`);
    if (len === 0) throw badRequest('an empty object');
    const devId = auth.dev.id;
    // Relay 1.4: a browser stores at most WEB_UPLOAD_MB a UTC day (uploads in progress count already).
    let web = null;
    if (isBrowser(auth.dev)) {
      web = webUploads.get(devId) ?? { day: '', bytes: 0, pending: 0 };
      webUploads.set(devId, rollDay(web));
      if (web.bytes + web.pending + len > WEB_UPLOAD) {
        throw new HttpError(429, 'E_RATE', `this browser stored ${Math.round(WEB_UPLOAD / MiB)} MB today (WEB_UPLOAD_MB): try again tomorrow`, { web: true }, { 'Retry-After': String(secondsToTomorrow()) });
      }
    }
    if (uploadsGlobal >= UPLOADS_GLOBAL || (uploadsPer.get(devId) || 0) >= UPLOADS_PER_DEVICE) {
      throw new HttpError(503, 'E_BUSY', 'too many uploads at once: try again in a moment', {}, { 'Retry-After': '2' });
    }
    if (used + reserved + len > QUOTA) throw fullError(false);
    // Reserved before anything is read (synchronously after the check), so parallel uploads cannot
    // overshoot the quota together.
    uploadsGlobal++;
    uploadsPer.set(devId, (uploadsPer.get(devId) || 0) + 1);
    reserved += len;
    if (web) web.pending += len;
    req.setTimeout(60_000, () => req.destroy());
    const part = path.join(D.tmp, `${crypto.randomBytes(8).toString('hex')}.part`);
    let fh = null;
    let stored = null;
    try {
      await checkSpace(0); // the free-disk floor (reserved already includes this upload)
      fh = await fsp.open(part, 'wx', 0o600);
      const got = await consume(req, async (c, total) => {
        if (total > len) throw badRequest('more bytes than Content-Length');
        await writeAll(fh, c);
      });
      if (got !== len) throw badRequest('fewer bytes than Content-Length');
      await fh.sync();
      await fh.close();
      fh = null;
      stored = await withObjLock(id, async () => {
        const final = objPath(id);
        // Never rename over a file a GET may be reading: the first copy wins.
        if ((await statOrNull(final)) !== null) return false;
        await ensureShard(id.slice(0, 2));
        try {
          await fsp.rename(part, final);
        } catch (e) {
          if (e.code !== 'ENOENT') throw e;
          await ensureShard(id.slice(0, 2), true); // the shard went away (reset): once more
          await fsp.rename(part, final);
        }
        used += len;
        if (sweepStored) sweepStored.set(id, len);
        return true;
      });
    } catch (e) {
      throw diskError(e);
    } finally {
      if (fh) await fh.close().catch(() => {});
      if (stored !== true) await fsp.rm(part, { force: true }).catch(() => {});
      uploadsGlobal--;
      const n = (uploadsPer.get(devId) || 1) - 1;
      if (n > 0) uploadsPer.set(devId, n);
      else uploadsPer.delete(devId);
      reserved -= len;
      if (web) {
        web.pending -= len;
        if (stored === true) rollDay(web).bytes += len;
      }
    }
    reply(req, res, stored ? 201 : 200, { ok: true, stored });
  }

  async function getObj(req, res, auth, id) {
    const devId = auth.dev.id;
    if ((getsPer.get(devId) || 0) >= GETS_PER_DEVICE) {
      throw new HttpError(503, 'E_BUSY', 'too many downloads at once: try again in a moment', {}, { 'Retry-After': '2' });
    }
    // The slot is taken before the first await, so parallel requests cannot all pass the check above.
    getsPer.set(devId, (getsPer.get(devId) || 0) + 1);
    let released = false;
    const release = () => {
      if (released) return;
      released = true;
      const n = (getsPer.get(devId) || 1) - 1;
      if (n > 0) getsPer.set(devId, n);
      else getsPer.delete(devId);
    };
    let fh;
    try {
      fh = await fsp.open(objPath(id), 'r');
    } catch (e) {
      release();
      if (e.code === 'ENOENT' || e.code === 'ENOTDIR') throw new HttpError(404, 'E_NOTFOUND', 'no such object (it may have expired)');
      throw e;
    }
    let size;
    try {
      ({ size } = await fh.stat());
    } catch (e) {
      release();
      await fh.close().catch(() => {});
      throw e;
    }
    if (res.destroyed || req.socket?.destroyed) {
      // The client went away meanwhile: its 'close' has already fired, so nothing below would release.
      release();
      await fh.close().catch(() => {});
      return;
    }
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': size, 'Cache-Control': 'no-store' });
    const stream = fh.createReadStream({ start: 0, end: Math.max(0, size - 1), autoClose: true });
    stream.once('error', () => res.destroy());
    stream.once('close', release);
    res.once('close', () => {
      release();
      if (!stream.destroyed) stream.destroy();
    });
    if (size === 0) {
      stream.destroy();
      res.end();
      return;
    }
    stream.pipe(res);
  }

  // ------------------------------------------------------------------------------------------- log

  function validRecords(b) {
    if (!Array.isArray(b.records) || b.records.length < 1 || b.records.length > MAX_RECORDS) throw badRequest(`records (1 to ${MAX_RECORDS})`);
    let prev = 0;
    return b.records.map((r) => {
      if (!r || typeof r !== 'object' || Array.isArray(r)) throw badRequest('record');
      if (!Number.isSafeInteger(r.dseq) || r.dseq <= 0) throw badRequest('dseq');
      if (r.dseq <= prev) throw badRequest('dseq must increase within a batch');
      prev = r.dseq;
      if (!Array.isArray(r.tags) || r.tags.length < 1 || r.tags.length > 2 || !r.tags.every((t) => typeof t === 'string' && STAG_RE.test(t))) throw badRequest('tags');
      if (r.tags.length === 2 && r.tags[0] === r.tags[1]) throw badRequest('tags');
      if (!Array.isArray(r.objs) || r.objs.length > MAX_OBJS || !r.objs.every((o) => typeof o === 'string' && OBJ_RE.test(o))) throw badRequest('objs');
      if (typeof r.body !== 'string' || r.body.length < 1 || r.body.length > MAX_BODY || !B64URL_RE.test(r.body)) throw badRequest('body');
      return { dseq: r.dseq, tags: [...r.tags], objs: [...r.objs], body: r.body };
    });
  }

  async function openSegment(day) {
    if (segment && segment.day === day) return segment;
    if (segment) {
      const old = segment;
      segment = null;
      await old.fh.close().catch(() => {});
    }
    const fh = await fsp.open(segPath(day), 'a', 0o600);
    try {
      const { size } = await fh.stat();
      segment = { day, fh, size };
    } catch (e) {
      await fh.close().catch(() => {});
      throw e;
    }
    return segment;
  }

  /** Appends `text` to `file` (then datasync when `sync`); returns {file, size before} so the caller can roll it back. */
  async function appendTo(file, text, sync = false) {
    const fh = await fsp.open(file, 'a', 0o600);
    let before = 0;
    try {
      ({ size: before } = await fh.stat());
      try {
        await writeAll(fh, Buffer.from(text, 'utf8'));
        if (sync) await fh.datasync();
      } catch (e) {
        await fh.truncate(before).catch(() => {});
        throw e;
      }
    } finally {
      await fh.close().catch(() => {});
    }
    return { file, size: before };
  }

  /** Appends `text` to idx/<tag>.idx; returns {file, size before} so the caller can roll it back. */
  const appendIdx = (tag, text) => appendTo(idxPath(tag), text);

  async function truncateTo(file, size) {
    try {
      const fh = await fsp.open(file, 'r+');
      try {
        await fh.truncate(size);
      } finally {
        await fh.close();
      }
    } catch { /* best effort */ }
  }

  async function postLog(req, res, auth) {
    const b = await readJson(req, BODY_CAP.log);
    const recs = validRecords(b);
    const dev = auth.dev;
    let shortTaken = false;
    const result = await logLock(async () => {
      // A retry of exactly the last batch (the answer was lost): the stored seqs again.
      const last = dev.last;
      if (last.seqs.length === recs.length && last.seqs.every(([d], i) => d === recs[i].dseq)) {
        return { dup: true, seqs: last.seqs.map(([, s]) => s) };
      }
      if (recs[0].dseq <= last.dseq) {
        throw new HttpError(409, 'E_STALE', `dseq ${recs[0].dseq} is not newer than this device's last (${last.dseq})`, { lastDseq: last.dseq });
      }
      // Every object must exist: refresh its TTL clock first, then prove it is there and read its size.
      const ids = [...new Set(recs.flatMap((r) => r.objs))];
      const now = new Date();
      const sizes = new Map();
      const missing = [];
      await mapLimit(ids, PARALLEL_STAT, async (id) => {
        const p = objPath(id);
        try {
          await fsp.utimes(p, now, now);
          sizes.set(id, (await fsp.stat(p)).size);
        } catch (e) {
          if (e.code === 'ENOENT' || e.code === 'ENOTDIR') missing.push(id);
          else throw e;
        }
      });
      // Relay 1.5: an object a record lists is kept for TTL + 1 day like every upload, even when only dropped
      // versions of short refs listed it before (under this mutex, which the sweep holds to remove one).
      for (const id of ids) if (takeShort(id)) shortTaken = true;
      if (missing.length) throw new HttpError(409, 'E_MISSING', `${missing.length} object(s) are not on the relay`, { missing });

      const at = now.getTime();
      const day = dayOf(at);
      let seq = Math.max(head + 1, at);
      const lines = recs.map((r) => {
        const bytes = r.body.length + r.objs.reduce((n, id) => n + (sizes.get(id) || 0), 0);
        const s = seq++;
        const text = `${JSON.stringify({ seq: s, at, dev: dev.id, dseq: r.dseq, tags: r.tags, objs: r.objs, bytes, body: r.body })}\n`;
        return { seq: s, tags: r.tags, text, len: Buffer.byteLength(text, 'utf8') };
      });
      const buf = Buffer.from(lines.map((l) => l.text).join(''), 'utf8');
      await checkSpace(buf.length);

      const seg = await openSegment(day);
      const offset = seg.size;
      try {
        await writeAll(seg.fh, buf);
        await seg.fh.datasync();
      } catch (e) {
        await seg.fh.truncate(offset).catch(() => {});
        throw diskError(e);
      }
      seg.size = offset + buf.length;

      // Index lines, one append per tag; on failure every line of this batch is taken back.
      const byTag = new Map();
      let off = offset;
      for (const l of lines) {
        for (const t of l.tags) byTag.set(t, `${byTag.get(t) ?? ''}${l.seq} ${day} ${off} ${l.len}\n`);
        off += l.len;
      }
      const done = [];
      try {
        for (const [tag, text] of byTag) done.push(await appendIdx(tag, text));
      } catch (e) {
        for (const d of done) await truncateTo(d.file, d.size);
        await seg.fh.truncate(offset).catch(() => {});
        seg.size = offset;
        throw diskError(e);
      }
      head = lines[lines.length - 1].seq;
      committed = head;
      used += buf.length;
      dev.last = { dseq: recs[recs.length - 1].dseq, seqs: lines.map((l, i) => [recs[i].dseq, l.seq]).slice(-MAX_LAST_SEQS) };
      markDirty();
      return { dup: false, seqs: lines.map((l) => l.seq), tags: [...byTag.keys()] };
    }).finally(() => (shortTaken ? saveShortSoon() : undefined));
    if (!result.dup) schedulePush(dev, result.tags);
    reply(req, res, 200, { ok: true, seqs: result.seqs, head: committed, ...(result.dup ? { dup: true } : {}) });
  }

  /**
   * The idx entries of `tag` with since < seq ≤ top, at most `cap` (the file is in seq order).
   * → {list: [{seq, day, off, len}], truncated}
   */
  async function scanIdx(tag, since, top, cap) {
    let fh;
    try {
      fh = await fsp.open(idxPath(tag), 'r');
    } catch (e) {
      if (e.code === 'ENOENT') return { list: [], truncated: false };
      throw e;
    }
    const input = fh.createReadStream({ encoding: 'utf8', autoClose: true });
    const rl = readline.createInterface({ input, crlfDelay: Infinity });
    const list = [];
    let truncated = false;
    try {
      for await (const line of rl) {
        const m = IDX_LINE_RE.exec(line);
        if (!m) continue;
        const seq = Number(m[1]);
        if (seq <= since || seq > top) continue;
        list.push({ seq, day: m[2], off: Number(m[3]), len: Number(m[4]) });
        if (list.length >= cap) {
          truncated = true;
          break;
        }
      }
    } finally {
      rl.close();
      input.destroy();
    }
    return { list, truncated };
  }

  async function getLog(req, res) {
    const q = new URL(req.url, 'http://x').searchParams;
    const tags = [...new Set(q.getAll('tag'))];
    if (tags.length < 1 || tags.length > MAX_TAGS_QUERY || !tags.every((t) => STAG_RE.test(t))) throw badRequest(`tag (1 to ${MAX_TAGS_QUERY})`);
    const sinceRaw = q.get('since') ?? '0';
    const limitRaw = q.get('limit') ?? String(MAX_LIMIT);
    if (!/^\d{1,16}$/.test(sinceRaw) || !Number.isSafeInteger(Number(sinceRaw))) throw badRequest('since');
    if (!/^\d{1,3}$/.test(limitRaw) || Number(limitRaw) < 1 || Number(limitRaw) > MAX_LIMIT) throw badRequest(`limit (1 to ${MAX_LIMIT})`);
    const since = Number(sinceRaw);
    const limit = Number(limitRaw);
    const top = committed;
    const epoch = meta.epoch;

    const entries = new Map();
    let cut = Infinity; // a truncated tag scan: nothing past its last entry is known to be complete
    for (const tag of tags) {
      const { list, truncated } = await scanIdx(tag, since, top, limit + 1);
      for (const e of list) if (!entries.has(e.seq)) entries.set(e.seq, e);
      if (truncated && list.length) cut = Math.min(cut, list[list.length - 1].seq);
    }
    const sorted = [...entries.values()].filter((e) => e.seq <= cut).sort((a, b) => a.seq - b.seq);
    const seen = {};
    for (const d of devices.values()) {
      let best = -1;
      for (const t of tags) if (Number.isSafeInteger(d.acks[t]) && d.acks[t] > best) best = d.acks[t];
      if (best >= 0) seen[d.id] = best;
    }

    res.writeHead(200, { 'Content-Type': 'application/json; charset=utf-8', 'Cache-Control': 'no-store' });
    res.write(`{"ok":true,"epoch":${JSON.stringify(epoch)},"head":${top},"records":[`);
    const files = new Map(); // day → FileHandle | null
    let count = 0;
    let bytes = 0;
    let next = since;
    let more = cut !== Infinity;
    try {
      for (const e of sorted) {
        if (count >= limit || bytes >= RESPONSE_CAP) {
          more = true;
          break;
        }
        if (res.destroyed) return;
        const line = await readRecordLine(files, e);
        next = e.seq;
        if (line === null) continue;
        res.write(count ? `,${line}` : line);
        count++;
        bytes += line.length;
      }
    } finally {
      for (const fh of files.values()) if (fh) await fh.close().catch(() => {});
    }
    res.end(`],"next":${next},"more":${more},"seen":${JSON.stringify(seen)}}`);
  }

  /** The stored line for an idx entry, without its "\n"; null when it is gone or not a whole record. */
  async function readRecordLine(files, e) {
    if (e.len < 10 || e.len > MAX_BODY + 64 * 1024) return null;
    if (!files.has(e.day)) {
      let fh = null;
      try {
        fh = await fsp.open(segPath(e.day), 'r');
      } catch {
        fh = null; // expired or never there
      }
      files.set(e.day, fh);
    }
    const fh = files.get(e.day);
    if (!fh) return null;
    const buf = Buffer.alloc(e.len);
    let n = 0;
    try {
      ({ bytesRead: n } = await fh.read(buf, 0, e.len, e.off));
    } catch {
      return null;
    }
    if (n !== e.len || buf[e.len - 1] !== 0x0a) return null;
    const text = buf.toString('utf8', 0, e.len - 1);
    if (!text.startsWith(`{"seq":${e.seq},`)) return null;
    return text;
  }

  async function postAck(req, res, auth) {
    const b = await readJson(req, BODY_CAP.ack);
    if (!Array.isArray(b.acks) || b.acks.length > MAX_ACKS) throw badRequest(`acks (at most ${MAX_ACKS})`);
    for (const a of b.acks) {
      if (!a || typeof a !== 'object' || typeof a.tag !== 'string' || !STAG_RE.test(a.tag) || !Number.isSafeInteger(a.seq) || a.seq < 0) throw badRequest('ack');
    }
    const acks = auth.dev.acks;
    for (const a of b.acks) if (!(acks[a.tag] >= a.seq)) acks[a.tag] = a.seq;
    const keys = Object.keys(acks);
    if (keys.length > MAX_ACK_TAGS) {
      keys.sort((x, y) => acks[x] - acks[y]);
      for (const k of keys.slice(0, keys.length - MAX_ACK_TAGS)) delete acks[k];
    }
    markDirty();
    reply(req, res, 200, { ok: true });
  }

  async function oldestDay() {
    const days = (await readdirOrEmpty(D.log)).map((n) => SEG_RE.exec(n)?.[1]).filter(Boolean).sort();
    return days[0] ?? null;
  }

  async function getUsage(req, res, auth) {
    const free = await freeBytes();
    reply(req, res, 200, {
      ok: true,
      epoch: meta.epoch,
      you: auth.dev.id,
      used,
      quota: QUOTA,
      free,
      floor: FLOOR,
      full: used >= QUOTA || (free !== null && free < FLOOR),
      ttlDays: TTL_DAYS,
      oldestDay: await oldestDay(),
      limits: LIMITS,
      vault: { used: vaultFiles + vaultPinned, quota: VAULT_QUOTA, refs: refs.size },
      ...(isBrowser(auth.dev) ? { web: webUsage(auth.dev.id) } : {}),
    });
  }

  /** A browser device's share (relay 1.4): the refs it owns and what they keep (size + histSize + bytes). */
  function webShare(devId) {
    let n = 0;
    let bytes = 0;
    for (const r of refs.values()) {
      if (r.own !== devId) continue;
      n++;
      bytes += r.size + r.histSize + r.bytes;
    }
    return { refs: n, bytes };
  }

  /** GET /usage `web` for a browser device: {refs, bytes, limit, today, uploadLimit}. */
  function webUsage(devId) {
    const s = webShare(devId);
    return { refs: s.refs, bytes: s.bytes, limit: WEB_DEVICE, today: webToday(devId), uploadLimit: WEB_UPLOAD };
  }

  async function postReset(req, res, auth) {
    const b = await readJson(req, BODY_CAP.reset);
    if (typeof b.epoch !== 'string') throw badRequest('epoch');
    // The vault goes too (no vault operation runs meanwhile: the running ones finish first).
    const epoch = await vaultExclusive(() => maintLock(() => logLock(async () => {
      if (b.epoch !== meta.epoch) throw new HttpError(409, 'E_STALE', 'the relay was reset meanwhile: read the epoch again', { epoch: meta.epoch });
      if (segment) {
        const s = segment;
        segment = null;
        await s.fh.close().catch(() => {});
      }
      for (const d of [D.log, D.idx, D.obj, D.vault]) {
        await fsp.rm(d, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
        await fsp.mkdir(d, { recursive: true, mode: 0o700 });
      }
      for (const d of [D.refs, D.pins]) await fsp.mkdir(d, { recursive: true, mode: 0o700 });
      shards.clear();
      for (const d of devices.values()) {
        d.last = { dseq: 0, seqs: [] };
        d.acks = {};
      }
      used = 0;
      refs.clear();
      pinSizes.clear();
      vpushes.clear();
      shortIds.clear(); // vault/short.ids went with the vault
      shortDirty = false;
      shortFull = false;
      vaultFiles = 0;
      vaultPinned = 0;
      bumpGen();
      meta.epoch = crypto.randomBytes(8).toString('hex');
      dirty = false;
      await saveDevices();
      await saveMeta();
      return meta.epoch;
    })));
    log('INFO', `sync: reset by ${auth.kind === 'key' ? 'the relay key' : `device ${short(auth.dev.id)}`}; new epoch ${epoch.slice(0, 6)}…`);
    try {
      notify({ t: 'sync', reset: true, epoch }, auth.dev ? auth.dev.machineId : null);
    } catch { /* push is best effort */ }
    reply(req, res, 200, { ok: true, epoch });
  }

  // ------------------------------------------------------------------------------------------- vault

  /** A new ref version number: above every earlier version and every gen, at least the time in ms. */
  const newVer = () => (verClock = Math.max(verClock + 1, gen + 1, Date.now()));

  /** A change of the vault is visible from now on: GET /vault's ETag moves. */
  function bumpGen(ver = 0) {
    gen = Math.max(gen + 1, ver);
  }

  const staleRef = (ver) => new HttpError(409, 'E_STALE', `the ref is at version ${ver} now: read it again`, { ver });

  /** Does an If-None-Match header name `etag` (weak or strong), or `*`? */
  function etagMatches(h, etag) {
    if (typeof h !== 'string') return false;
    return h.split(',').some((t) => {
      const v = t.trim();
      return v === '*' || v.replace(/^W\//, '') === etag;
    });
  }

  /** A ref body: base64url of at most MAX_VAULT_BODY sealed bytes → {text, bytes}. */
  function vaultBody(v) {
    if (typeof v !== 'string' || v.length < 2 || v.length % 4 === 1 || !B64URL_RE.test(v)) throw badRequest('body (base64url of the sealed bytes)');
    if (v.length > MAX_VAULT_CHARS) throw new HttpError(413, 'E_TOOBIG', `a ref body is at most ${MAX_VAULT_BODY} bytes`);
    return { text: v, bytes: Math.floor((v.length * 3) / 4) };
  }

  /** A list of object or pin set ids (absent: none); duplicates are dropped. */
  function idList(v, max, what) {
    if (v === undefined || v === null) return [];
    if (!Array.isArray(v) || v.length > max || !v.every((id) => typeof id === 'string' && OBJ_RE.test(id))) {
      throw badRequest(`${what} (at most ${max} ids of 64 lowercase hex characters)`);
    }
    return [...new Set(v)];
  }

  /** The current version of a ref, from its file: {rec, text (its line)}. */
  async function readRef(tag) {
    const text = await fsp.readFile(refPath(tag), 'utf8');
    let rec = null;
    try {
      rec = cleanRef(JSON.parse(text), tag);
    } catch {
      rec = null;
    }
    if (!rec) throw new Error(`the vault ref ${short(tag)} is damaged`);
    return { rec, text: text.endsWith('\n') ? text : `${text}\n` };
  }

  /** The kept superseded versions of a ref, oldest first (at most VAULT_HIST - 1). */
  async function readHist(tag) {
    let text = '';
    try {
      text = await fsp.readFile(histPath(tag), 'utf8');
    } catch (e) {
      if (e.code !== 'ENOENT') throw e;
    }
    const out = [];
    for (const line of text.split('\n').filter(Boolean).slice(-(VAULT_HIST - 1))) {
      let r = null;
      try {
        r = cleanRef(JSON.parse(line), tag);
      } catch {
        r = null; // a torn line
      }
      if (r) out.push(r);
    }
    return out;
  }

  /**
   * Relay 1.5, right after a version went to the history: `gone` = the version that is no longer kept now (the
   * VAULT_HIST-th line from the end, when it is a whole version), `keep` = the kept ones (as readHist reads them).
   */
  async function histSplit(tag) {
    let text = '';
    try {
      text = await fsp.readFile(histPath(tag), 'utf8');
    } catch (e) {
      if (e.code !== 'ENOENT') throw e;
    }
    const parse = (line) => {
      try {
        return cleanRef(JSON.parse(line), tag);
      } catch {
        return null; // a torn line
      }
    };
    const lines = text.split('\n').filter(Boolean);
    const gone = lines.length >= VAULT_HIST ? parse(lines[lines.length - VAULT_HIST]) : null;
    return { gone: gone ? [gone] : [], keep: lines.slice(-(VAULT_HIST - 1)).map(parse).filter(Boolean) };
  }

  /** The number of lines of a file (0 when it is not there). */
  async function countLines(file) {
    let buf;
    try {
      buf = await fsp.readFile(file);
    } catch (e) {
      if (e.code === 'ENOENT') return 0;
      throw e;
    }
    let n = 0;
    for (let i = buf.indexOf(0x0a); i >= 0; i = buf.indexOf(0x0a, i + 1)) n++;
    return n;
  }

  /** Rewrites a ref's history with its newest VAULT_HIST - 1 lines → {size, lines}. */
  async function compactHist(tag) {
    const file = histPath(tag);
    const lines = (await fsp.readFile(file, 'utf8')).split('\n').filter(Boolean).slice(-(VAULT_HIST - 1));
    const text = lines.map((l) => `${l}\n`).join('');
    await atomicWrite(file, text);
    return { size: Buffer.byteLength(text, 'utf8'), lines: lines.length };
  }

  function vaultFullError(web = false) {
    const v = vaultFiles + vaultPinned;
    const mb = (n) => Math.round(n / MiB);
    if (web) {
      return new HttpError(507, 'E_FULL', `the relay's vault is too full for browsers (${mb(v)} of ${mb(VAULT_QUOTA)} MB, VAULT_QUOTA_MB; browsers stop at ${Math.round(WEB_VAULT_SHARE * 100)}%)`, { vault: true, web: true, used: v, quota: VAULT_QUOTA });
    }
    return new HttpError(507, 'E_FULL', `the relay's vault is full (${mb(v)} of ${mb(VAULT_QUOTA)} MB, VAULT_QUOTA_MB)`, { vault: true, used: v, quota: VAULT_QUOTA });
  }

  /**
   * 507 unless `files` more bytes of vault files and `pinned` more kept bytes fit the vault (and `files` the store).
   * `web`: a browser's write, which must leave the last 15% of the vault to the computers (relay 1.4).
   */
  async function checkVault(files, pinned, web = false) {
    const cap = web ? Math.floor(VAULT_QUOTA * WEB_VAULT_SHARE) : VAULT_QUOTA;
    if (vaultFiles + vaultPinned + files + pinned > cap) {
      // Between sweeps the kept bytes are an estimate that only grows: have them counted again (at once when
      // a ref was removed since the last count; else at most every RECOUNT_MS, and only when a ref changed
      // since: refusals in a row must not walk the whole store again and again).
      if (shrunkAt >= countedAt || (changedAt >= countedAt && Date.now() - countedAt > RECOUNT_MS)) sweepSoon();
      throw vaultFullError(web);
    }
    await checkSpace(files);
  }

  /** Runs the next sweep (which counts the vault) now, unless one is running or none is scheduled. */
  function sweepSoon() {
    if (sweeping || !sweepTimer) return;
    clearTimeout(sweepTimer);
    sweepTimer = null;
    scheduleSweep(0);
  }

  /**
   * Under the log mutex (the sweep deletes under it too): every object of `objs` is on the relay (its TTL clock
   * refreshed as by POST /log, its size read); every pin set of `pins` is there and either kept by the ref
   * already (`inherited`) or proven within PIN_TRUST_MS (its objects' clocks were refreshed then; relay 1.4 took
   * the TTL, but a short-listed object of a pin set no kept version lists may go a day after its last use, so an
   * older pin set must be proven again with PUT /pins). → {sizes, missing}
   * Relay 1.5: every id listed is taken off the short list here, under the mutex the sweep holds to remove a
   * short-listed piece (a pin set's clock is not refreshed here, so this is what keeps it from the sweep); an id
   * of a PUT that fails afterwards follows the normal rule (it costs space only).
   */
  function provePresent(objs, pins, inherited) {
    return logLock(async () => {
      const now = new Date();
      const sizes = new Map();
      const missing = [];
      await mapLimit(objs, PARALLEL_STAT, async (id) => {
        const p = objPath(id);
        try {
          await fsp.utimes(p, now, now);
          sizes.set(id, (await fsp.stat(p)).size);
        } catch (e) {
          if (e.code === 'ENOENT' || e.code === 'ENOTDIR') missing.push(id);
          else throw e;
        }
      });
      const keep = new Set(inherited);
      const fresh = now.getTime() - PIN_TRUST_MS;
      for (const id of pins) {
        const st = await statOrNull(pinPath(id));
        if (!st || (!keep.has(id) && st.mtimeMs < fresh)) missing.push(id);
      }
      for (const id of objs) takeShort(id);
      for (const id of pins) takeShort(id);
      return { sizes, missing };
    });
  }

  function listVault(req, res) {
    const etag = `"${gen}"`;
    if (etagMatches(req.headers['if-none-match'], etag)) {
      if (!res.headersSent) {
        res.writeHead(304, { ETag: etag, 'Cache-Control': 'no-store' });
        res.end();
      }
      return;
    }
    const list = [...refs.keys()].sort().map((tag) => {
      const r = refs.get(tag);
      return { tag, ver: r.ver, at: r.at, dev: r.dev, bytes: r.bytes };
    });
    // The computers that use this relay for sync, with the relay's view of their control socket and (relay 1.4)
    // their device id: a reader trusts a computer's refs only when `dev` wrote them.
    const seen = new Set();
    const machines = [];
    for (const d of devices.values()) {
      if (d.kind !== 'computer' || seen.has(d.machineId)) continue;
      seen.add(d.machineId);
      const online = !!isOnline(d.machineId);
      const last = lastSeenOf(d.machineId);
      machines.push({ machineId: d.machineId, online, lastSeen: Number.isFinite(last) ? last : null, dev: d.id });
    }
    reply(req, res, 200, { ok: true, epoch: meta.epoch, gen, web: 1, short: 1, refs: list, machines }, { ETag: etag });
  }

  async function getRef(req, res, tag) {
    const q = new URL(req.url, 'http://x').searchParams.get('ver');
    if (q !== null && (!/^\d{1,16}$/.test(q) || !Number.isSafeInteger(Number(q)))) throw badRequest('ver');
    const want = q === null ? null : Number(q);
    const rec = await vaultOp(() => withRefLock(tag, async () => {
      const head = refs.get(tag);
      if (!head || (want !== null && want > head.ver)) return null;
      if (want === null || want === head.ver) return (await readRef(tag)).rec;
      return (await readHist(tag)).find((r) => r.ver === want) ?? null;
    }));
    if (!rec) throw new HttpError(404, 'E_NOREF', want === null ? 'no such ref' : 'no such ref, or that version is not kept');
    reply(req, res, 200, { ok: true, tag, ver: rec.ver, prev: rec.prev, at: rec.at, dev: rec.dev, body: rec.body, objs: rec.objs, pins: rec.pins, ...(rec.short ? { short: true } : {}) });
  }

  async function putRef(req, res, auth, tag) {
    const b = await readJson(req, BODY_CAP.vault);
    if (!Number.isSafeInteger(b.expect) || b.expect < 0) throw badRequest('expect (the current ver; 0 for a new ref)');
    const body = vaultBody(b.body);
    const objs = idList(b.objs, MAX_OBJS, 'objs');
    const pins = idList(b.pins, MAX_REF_PINS, 'pins');
    const dev = auth.dev;
    const web = isBrowser(dev);
    if (web && pins.length) throw badRequest('pins (a browser lists no pin sets)');
    // Relay 1.5: a version marked short (absent or null: not). A browser's never is: what its dropped versions
    // listed (pieces it can read, of any computer) would then expire after a day.
    if (b.short !== undefined && b.short !== null && typeof b.short !== 'boolean') throw badRequest('short (true or false)');
    const isShort = b.short === true;
    if (web && isShort) throw badRequest('short (a browser marks no ref short)');
    // Relay 1.4: the browsers' ref writes run one at a time, so that parallel requests cannot pass the limits
    // below together (64 refs, WEB_DEVICE_MB, 85% of the vault): each check sees the writes before it.
    const write = () => vaultOp(() => withRefLock(tag, async () => {
      const head = refs.get(tag) ?? null;
      // Relay 1.4: a browser writes a new ref or one it owns, never another device's.
      if (web && head && head.own !== dev.id) throw browserRefused('change a ref another device made');
      const current = head ? head.ver : 0;
      if (b.expect !== current) throw staleRef(current);
      if (!head) {
        let mine = 0;
        for (const r of refs.values()) if (r.own === dev.id) mine++;
        if (web && mine >= MAX_WEB_REFS) throw new HttpError(409, 'E_TOOMANY', `this browser already made ${MAX_WEB_REFS} vault refs: remove one first`, { web: true });
        if (mine >= MAX_REFS_PER_DEVICE) throw new HttpError(409, 'E_TOOMANY', `this device already made ${MAX_REFS_PER_DEVICE} vault refs: remove one first`);
      }
      const old = head ? await readRef(tag) : null;
      const { sizes, missing } = await provePresent(objs, pins, old ? old.rec.pins : []);
      if (missing.length) throw new HttpError(409, 'E_MISSING', `${missing.length} object(s) or pin set(s) are not on the relay`, { missing });
      // The bytes this version keeps that the current one does not (pin sets: as PUT /pins found them).
      const oldObjs = new Set(old ? old.rec.objs : []);
      const oldPins = new Set(old ? old.rec.pins : []);
      let pinned = 0;
      for (const id of objs) if (!oldObjs.has(id)) pinned += sizes.get(id) || 0;
      for (const id of pins) if (!oldPins.has(id)) pinned += pinSizes.get(id) || 0;
      const bytes = body.bytes + objs.reduce((n, id) => n + (sizes.get(id) || 0), 0);
      // Relay 1.4: a computer that writes a ref a browser owns becomes its owner (the browser can no longer
      // change it), also when that browser was removed: set up again, it gets its id back (goneBrowsers).
      const own = !head ? dev.id : !web && head.own !== dev.id && browserId(head.own) ? dev.id : head.own;
      const line = (v, at) => `${JSON.stringify({ v: 1, tag, ver: v, prev: current, at, dev: dev.id, own, bytes, objs, pins, ...(isShort ? { short: true } : {}), body: body.text })}\n`;
      const lineBytes = Buffer.byteLength(line(Number.MAX_SAFE_INTEGER, Date.now()), 'utf8');
      if (web) {
        // What this browser keeps once the write is done (the version replaced goes to the history) ≤ WEB_DEVICE_MB.
        const share = webShare(dev.id).bytes;
        const before = head ? head.size + head.histSize + head.bytes : 0;
        const after = share - before + lineBytes + (head ? head.histSize + head.size : 0) + bytes;
        if (after > WEB_DEVICE) {
          throw new HttpError(507, 'E_FULL', `this browser keeps ${Math.round(share / MiB)} of ${Math.round(WEB_DEVICE / MiB)} MB in the vault (WEB_DEVICE_MB)`, { web: true, used: share, limit: WEB_DEVICE });
        }
      }
      await checkVault(lineBytes, pinned, web);

      // The superseded version goes to the history first, then the new one replaces the ref (atomically).
      const hist = histPath(tag);
      let histSize = 0;
      let histLines = 0;
      let appended = null;
      if (old) {
        histLines = head.histLines ?? (await countLines(hist));
        appended = await appendTo(hist, old.text, true);
        histSize = appended.size + Buffer.byteLength(old.text, 'utf8');
        histLines++;
      } else {
        await fsp.rm(hist, { force: true }); // left by a removed ref of this tag
      }
      const ver = newVer();
      const at = Date.now();
      const text = line(ver, at);
      try {
        await atomicWrite(refPath(tag), text);
      } catch (e) {
        if (appended) await truncateTo(hist, appended.size);
        throw e;
      }
      // Relay 1.5: the version that left the kept ones now (the VAULT_HIST-th superseded), when it was marked
      // short, puts what it listed and no kept version lists on the short list. Only read when this version or
      // the one it replaces is short (a ref that stopped being marked short gives its older short versions'
      // pieces the normal rule).
      if (old && (isShort || head.short) && histLines >= VAULT_HIST) {
        try {
          const { gone, keep } = await histSplit(tag);
          toShort(gone, [{ objs, pins }, ...keep]);
        } catch (e) {
          log('WARN', `sync: cannot read the history of vault ref ${short(tag)} (${e.code || e.message}); what its oldest version listed is kept for SYNC_TTL_DAYS + 1 day`);
        }
      }
      if (histLines > 2 * (VAULT_HIST - 1)) {
        try {
          ({ size: histSize, lines: histLines } = await compactHist(tag));
        } catch (e) {
          log('WARN', `sync: cannot shorten the history of vault ref ${short(tag)} (${e.code || e.message}); trying again with its next version`);
        }
      }
      const size = Buffer.byteLength(text, 'utf8');
      const delta = size - (head ? head.size : 0) + histSize - (head ? head.histSize : 0);
      vaultFiles += delta;
      used += delta;
      vaultPinned += pinned;
      if (sweepPinned !== null) sweepPinned += pinned;
      refs.set(tag, { ver, prev: current, at, dev: dev.id, own, bytes, size, histSize, histLines, short: isShort });
      changedAt = at;
      bumpGen(ver);
      scheduleVaultPush(tag, ver, dev);
      return ver;
    }));
    const ver = await (web ? webWriteLock(write) : write());
    reply(req, res, 200, { ok: true, ver });
  }

  async function deleteRef(req, res, auth, tag) {
    let expect;
    if (hasBody(req)) {
      expect = (await readJson(req, BODY_CAP.vdel)).expect;
    } else {
      const q = new URL(req.url, 'http://x').searchParams.get('expect');
      expect = q !== null && /^\d{1,16}$/.test(q) ? Number(q) : undefined;
    }
    if (!Number.isSafeInteger(expect) || expect < 0) throw badRequest('expect (the current ver)');
    await vaultOp(() => withRefLock(tag, async () => {
      const head = refs.get(tag) ?? null;
      // Relay 1.4: a browser removes only the refs it owns.
      if (isBrowser(auth.dev) && head && head.own !== auth.dev.id) throw browserRefused('remove a ref another device made');
      const current = head ? head.ver : 0;
      if (expect !== current) throw staleRef(current);
      if (!head) return; // not there, as the caller expected
      // Relay 1.5: a short ref's kept versions, read before they go (unreadable: their pieces get the normal rule).
      let versions = [];
      if (head.short) {
        try {
          versions = [(await readRef(tag)).rec, ...(await readHist(tag))];
        } catch (e) {
          log('WARN', `sync: cannot read vault ref ${short(tag)} before removing it (${e.code || e.message}); what it listed is kept for SYNC_TTL_DAYS + 1 day`);
        }
      }
      await fsp.rm(refPath(tag), { force: true, maxRetries: 3, retryDelay: 100 });
      refs.delete(tag);
      // What its versions marked short listed goes on the short list, unless a version not marked short lists it.
      toShort(versions, versions.filter((r) => !r.short));
      const freed = head.size + head.histSize;
      vaultFiles = Math.max(0, vaultFiles - freed);
      used = Math.max(0, used - freed);
      shrunkAt = Date.now(); // what it kept is counted at the next sweep
      bumpGen();
      scheduleVaultPush(tag, 0, auth.dev);
      // Its history too (when that fails, the next start or the next ref of this tag removes it).
      await fsp.rm(histPath(tag), { force: true, maxRetries: 3, retryDelay: 100 }).catch(() => {});
    }));
    reply(req, res, 200, { ok: true });
  }

  /** The ids of a pin set body: "<64 lowercase hex>\n" each, strictly increasing (one id per set of ids). */
  function parsePins(buf) {
    const text = buf.toString('latin1');
    const ids = [];
    let prev = '';
    for (let off = 0; off < text.length; off += PIN_LINE) {
      const id = text.slice(off, off + 64);
      if (text.charCodeAt(off + 64) !== 0x0a || !OBJ_RE.test(id) || id <= prev) {
        throw badRequest('a pin set is sorted unique object ids, each followed by "\\n"');
      }
      ids.push(id);
      prev = id;
    }
    return ids;
  }

  async function putPins(req, res, auth, id) {
    const cl = req.headers['content-length'];
    if (cl === undefined || !/^\d{1,12}$/.test(cl)) throw new HttpError(411, 'E_LENGTH', 'Content-Length is required');
    const len = Number(cl);
    if (len > MAX_PIN_IDS * PIN_LINE) throw new HttpError(413, 'E_TOOBIG', `a pin set lists at most ${MAX_PIN_IDS} object ids`);
    if (len === 0 || len % PIN_LINE !== 0) throw badRequest('a pin set is sorted unique object ids, each followed by "\\n"');
    const devId = auth.dev.id;
    if (uploadsGlobal >= UPLOADS_GLOBAL || (uploadsPer.get(devId) || 0) >= UPLOADS_PER_DEVICE) {
      throw new HttpError(503, 'E_BUSY', 'too many uploads at once: try again in a moment', {}, { 'Retry-After': '2' });
    }
    if (used + reserved + len > QUOTA) throw fullError(false);
    if (vaultFiles + vaultPinned + len > VAULT_QUOTA) throw vaultFullError();
    // Reserved before anything is read, as for objects.
    uploadsGlobal++;
    uploadsPer.set(devId, (uploadsPer.get(devId) || 0) + 1);
    reserved += len;
    req.setTimeout(60_000, () => req.destroy());
    let stored = false;
    try {
      await checkSpace(0);
      const chunks = [];
      const got = await consume(req, (c, total) => {
        if (total > len) throw badRequest('more bytes than Content-Length');
        chunks.push(c);
      });
      if (got !== len) throw badRequest('fewer bytes than Content-Length');
      const buf = Buffer.concat(chunks, len);
      if (crypto.createHash('sha256').update(buf).digest('hex') !== id) throw badRequest('a pin set id is the sha256 (hex) of its body');
      const ids = parsePins(buf);
      stored = await vaultOp(() => storePins(id, ids, buf));
    } catch (e) {
      throw diskError(e);
    } finally {
      uploadsGlobal--;
      const n = (uploadsPer.get(devId) || 1) - 1;
      if (n > 0) uploadsPer.set(devId, n);
      else uploadsPer.delete(devId);
      reserved -= len;
    }
    reply(req, res, 200, { ok: true, stored });
  }

  /** Stores (or renews) a pin set once all its objects are proven present → stored (false: it was there). */
  async function storePins(id, ids, buf) {
    const file = pinPath(id);
    // Proven within PIN_RENEW_MS: its objects' clocks were refreshed then, so none of them can have gone (and a
    // ref PUT soon after still finds it proven within PIN_TRUST_MS).
    const st = await statOrNull(file);
    if (st && st.mtimeMs >= Date.now() - PIN_RENEW_MS) return false;
    // Every object's TTL clock refreshed (as POST /log does), a batch at a time under the log mutex.
    let bytes = 0;
    const missing = [];
    for (let i = 0; i < ids.length; i += PIN_BATCH) {
      const batch = ids.slice(i, i + PIN_BATCH);
      await logLock(async () => {
        const now = new Date();
        await mapLimit(batch, PARALLEL_STAT, async (oid) => {
          const p = objPath(oid);
          try {
            await fsp.utimes(p, now, now);
            bytes += (await fsp.stat(p)).size;
          } catch (e) {
            if (e.code === 'ENOENT' || e.code === 'ENOTDIR') missing.push(oid);
            else throw e;
          }
        });
      });
    }
    if (missing.length) {
      missing.sort();
      throw new HttpError(409, 'E_MISSING', `${missing.length} object(s) are not on the relay`, { missing: missing.slice(0, MAX_MISSING), count: missing.length });
    }
    const stored = await logLock(async () => {
      if (await statOrNull(file)) {
        const now = new Date();
        await fsp.utimes(file, now, now);
        return false;
      }
      await atomicWrite(file, buf);
      used += buf.length;
      vaultFiles += buf.length;
      return true;
    });
    pinSizes.set(id, bytes);
    return stored;
  }

  /**
   * What the vault keeps: every object and pin set listed by a kept version of a ref (the current one and the
   * newest VAULT_HIST - 1 superseded ones), and every object those pin sets list. → {objs: Set, pins: Set}
   */
  async function vaultLive() {
    const objs = new Set();
    const pins = new Set();
    for (const tag of [...refs.keys()]) {
      await withRefLock(tag, async () => {
        if (!refs.has(tag)) return;
        let versions;
        try {
          versions = [(await readRef(tag)).rec, ...(await readHist(tag))];
        } catch (e) {
          if (e && typeof e.code === 'string' && e.code !== 'ENOENT') throw e; // not readable now: no deletions
          log('WARN', `sync: ${e.message || e}; its objects are not kept`);
          return;
        }
        for (const r of versions) {
          for (const id of r.objs) objs.add(id);
          for (const id of r.pins) pins.add(id);
        }
      });
    }
    for (const id of pins) {
      let text;
      try {
        text = await fsp.readFile(pinPath(id), 'latin1');
      } catch (e) {
        if (e.code === 'ENOENT') continue;
        throw e;
      }
      for (let off = 0; off + 64 <= text.length; off += PIN_LINE) objs.add(text.slice(off, off + 64));
    }
    return { objs, pins };
  }

  // ------------------------------------------------------------------------------------------- push

  function schedulePush(dev, tags) {
    let p = pushes.get(dev.id);
    if (!p) {
      p = { machine: dev.machineId, tags: new Set() };
      pushes.set(dev.id, p);
    }
    for (const t of tags) p.tags.add(t);
    if (pushTimer) return;
    pushTimer = setTimeout(firePush, PUSH_MS);
    pushTimer.unref();
  }

  function firePush() {
    pushTimer = null;
    const all = [...pushes.entries()];
    pushes.clear();
    for (const [dev, p] of all) {
      const tags = p.tags.size <= 64 ? [...p.tags] : null;
      try {
        notify({ t: 'sync', seq: committed, tags, dev }, p.machine);
      } catch (e) {
        log('WARN', `sync: push failed (${e.message})`);
      }
    }
  }

  /** After a ref PUT (ver) or DELETE (ver 0): one {t:'vault'} per tag, the newest change, 1 s later. */
  function scheduleVaultPush(tag, ver, dev) {
    vpushes.set(tag, { ver, dev: dev.id, machine: dev.machineId });
    if (vpushTimer) return;
    vpushTimer = setTimeout(fireVaultPush, PUSH_MS);
    vpushTimer.unref();
  }

  function fireVaultPush() {
    vpushTimer = null;
    const all = [...vpushes.entries()];
    vpushes.clear();
    for (const [tag, p] of all) {
      try {
        notify({ t: 'vault', tag, ver: p.ver, dev: p.dev }, p.machine);
      } catch (e) {
        log('WARN', `sync: push failed (${e.message})`);
      }
    }
  }

  // ------------------------------------------------------------------------------------------- sweep

  function scheduleSweep(ms) {
    sweepTimer = setTimeout(() => {
      sweepTimer = null;
      maintLock(async () => {
        sweeping = true;
        try {
          await sweep();
        } finally {
          sweeping = false;
        }
      })
        .catch((e) => log('WARN', `sync: sweep failed (${e.code || e.message})`))
        .finally(() => {
          if (enabled && started) scheduleSweep(SWEEP_MS);
        });
    }, ms);
    sweepTimer.unref();
  }

  /** The day of the first line of an idx file ('' when it is empty or the first line is broken). */
  async function firstIdxDay(file) {
    let fh;
    try {
      fh = await fsp.open(file, 'r');
    } catch {
      return null;
    }
    try {
      const buf = Buffer.alloc(64);
      const { bytesRead } = await fh.read(buf, 0, 64, 0);
      if (bytesRead === 0) return null;
      const first = buf.toString('utf8', 0, bytesRead).split('\n')[0];
      return IDX_LINE_RE.exec(first)?.[2] ?? '';
    } finally {
      await fh.close().catch(() => {});
    }
  }

  /** Drops the idx lines of expired days. Holds the log mutex so no append lands between read and rename. */
  async function compactIdx(tag, cutoff) {
    const file = idxPath(tag);
    const first = await firstIdxDay(file);
    if (first === null || (first !== '' && first >= cutoff)) return;
    await logLock(async () => {
      const tmp = tmpName(`${tag}.idx`);
      let kept = 0;
      let out = null;
      let fh = null;
      try {
        fh = await fsp.open(file, 'r');
      } catch (e) {
        if (e.code === 'ENOENT') return;
        throw e;
      }
      try {
        out = await fsp.open(tmp, 'wx', 0o600);
      } catch (e) {
        await fh.close().catch(() => {});
        throw e;
      }
      // No await between creating the interface and iterating it: lines (and 'close') would be missed.
      const input = fh.createReadStream({ encoding: 'utf8', autoClose: true });
      const rl = readline.createInterface({ input, crlfDelay: Infinity });
      try {
        let chunk = '';
        for await (const line of rl) {
          const m = IDX_LINE_RE.exec(line);
          if (!m || m[2] < cutoff) continue;
          chunk += `${line}\n`;
          kept++;
          if (chunk.length >= 64 * 1024) {
            await writeAll(out, Buffer.from(chunk, 'utf8'));
            chunk = '';
          }
        }
        if (chunk) await writeAll(out, Buffer.from(chunk, 'utf8'));
        await out.sync();
        await out.close();
        out = null;
      } catch (e) {
        if (out) await out.close().catch(() => {});
        await fsp.rm(tmp, { force: true }).catch(() => {});
        throw e;
      } finally {
        rl.close();
        input.destroy();
      }
      try {
        if (kept === 0) {
          await fsp.rm(tmp, { force: true });
          await fsp.rm(file, { force: true });
        } else {
          await fsp.rename(tmp, file);
        }
      } catch (e) {
        // Windows refuses to replace a file another request is reading: try again in the next sweep.
        await fsp.rm(tmp, { force: true }).catch(() => {});
        if (!['EPERM', 'EBUSY', 'EACCES'].includes(e.code)) throw e;
      }
    });
  }

  /** The object ids a stored pin set lists; null when it cannot be read (its objects then get the normal rule). */
  async function pinIdsOf(file) {
    let text;
    try {
      text = await fsp.readFile(file, 'latin1');
    } catch {
      return null;
    }
    const ids = [];
    for (let off = 0; off + 64 <= text.length; off += PIN_LINE) ids.push(text.slice(off, off + 64));
    return ids;
  }

  /** Unlinks a file; false when Windows refuses because it is in use (the next sweep tries again). */
  async function removeSoft(file) {
    try {
      await fsp.rm(file, { force: true });
      return true;
    } catch (e) {
      if (['EPERM', 'EBUSY', 'EACCES'].includes(e.code)) return false;
      throw e;
    }
  }

  async function sweep() {
    if (!started) return;
    const now = Date.now();
    const cutoff = dayOf(now - TTL_MS);
    const today = dayOf(now);

    // 1. whole expired days (never the segment POST holds open)
    let removedDays = 0;
    for (const name of await readdirOrEmpty(D.log)) {
      const day = SEG_RE.exec(name)?.[1];
      if (!day || day >= cutoff || day === today || day === segment?.day) continue;
      if (await removeSoft(path.join(D.log, name))) removedDays++;
    }

    // 2. index lines that point into removed days
    for (const name of await readdirOrEmpty(D.idx)) {
      const tag = IDX_FILE_RE.exec(name)?.[1];
      if (tag) await compactIdx(tag, cutoff);
    }

    // 3. objects nobody referred to for TTL + 1 day, unless the vault keeps them; count the rest. What the vault
    // keeps is read first: a ref version written meanwhile lists only objects whose TTL clocks it refreshed
    // and pin sets that are kept already or were proven within PIN_TRUST_MS (see provePresent).
    // Relay 1.5: a short-listed object or pin set goes once nothing refreshed it for SHORT_GRACE_MS (a ref
    // version or a log record that lists it takes it off the list first, under the log mutex); one that a kept
    // version lists leaves the list (unless it came on the list after `live` was read).
    const objCutoff = now - TTL_MS - DAY_MS;
    const shortCutoff = now - SHORT_GRACE_MS;
    const cutOf = (id) => (shortIds.has(id) ? shortCutoff : objCutoff);
    let objBytes = 0;
    let pinnedBytes = 0;
    let removedObjs = 0;
    let removedPins = 0;
    let removedShort = 0;
    sweepStored = new Map();
    sweepPinned = 0; // from here on (an object a ref began to keep meanwhile may be counted twice until next time)
    shortAdded = new Set();
    const unseen = new Set(shortIds); // short-listed ids found neither among the objects nor the pin sets leave it
    const liveAt = Date.now();
    try {
      const live = await vaultLive();
      for (const shard of await readdirOrEmpty(D.obj)) {
        if (!SHARD_RE.test(shard)) continue;
        let dir;
        try {
          dir = await fsp.opendir(path.join(D.obj, shard));
        } catch (e) {
          if (e.code === 'ENOENT' || e.code === 'ENOTDIR') continue;
          throw e;
        }
        for await (const ent of dir) {
          if (!OBJ_RE.test(ent.name)) continue;
          unseen.delete(ent.name);
          if (sweepStored.has(ent.name)) continue;
          const file = path.join(D.obj, shard, ent.name);
          const st = await statOrNull(file);
          if (!st) continue;
          if (live.objs.has(ent.name)) {
            if (!shortAdded.has(ent.name)) takeShort(ent.name);
            pinnedBytes += st.size;
            objBytes += st.size;
            continue;
          }
          if (st.mtimeMs < cutOf(ent.name)) {
            // Checked again and removed under the log mutex: POST /log refreshes (utimes + stat) the objects a
            // record refers to under that mutex, so an object proven present for a record that is being
            // stored can never be deleted under it.
            const kept = await logLock(async () => {
              const again = await statOrNull(file);
              if (!again) return 0;
              const wasShort = shortIds.has(ent.name);
              if (again.mtimeMs >= cutOf(ent.name)) return again.size;
              if (!(await removeSoft(file))) return again.size; // Windows: still open; the next sweep
              removedObjs++;
              if (wasShort) {
                removedShort++;
                takeShort(ent.name);
              }
              return 0;
            });
            objBytes += kept;
            continue;
          }
          objBytes += st.size;
        }
      }

      // 3b. pin sets no kept ref version lists, not proven for TTL + 1 day (checked again under the log mutex,
      // which PUT /pins and the ref checks hold while they look at a pin set)
      let pinFiles = 0;
      for (const name of await readdirOrEmpty(D.pins)) {
        if (!OBJ_RE.test(name)) continue;
        unseen.delete(name);
        const file = path.join(D.pins, name);
        const st = await statOrNull(file);
        if (!st) continue;
        if (live.pins.has(name)) {
          if (!shortAdded.has(name)) takeShort(name);
          pinFiles += st.size;
          continue;
        }
        if (st.mtimeMs >= cutOf(name)) {
          pinFiles += st.size;
          continue;
        }
        // A short-listed pin set: the objects that only it kept go on the list once it is removed (read before
        // the mutex is taken; a pin set never changes).
        const inner = shortIds.has(name) ? await pinIdsOf(file) : null;
        pinFiles += await logLock(async () => {
          const again = await statOrNull(file);
          if (!again) return 0;
          const wasShort = shortIds.has(name);
          if (again.mtimeMs >= cutOf(name) || !(await removeSoft(file))) return again.size;
          removedPins++;
          pinSizes.delete(name);
          if (wasShort) {
            removedShort++;
            takeShort(name);
            for (const id of inner ?? []) if (!live.objs.has(id)) addShort(id);
          }
          return 0;
        });
      }
      // What is no longer stored leaves the short list.
      for (const id of unseen) takeShort(id);
      let refFiles = 0;
      for (const name of await readdirOrEmpty(D.refs)) {
        const st = await statOrNull(path.join(D.refs, name));
        if (st && st.isFile()) refFiles += st.size;
      }

      // 4. leftovers in tmp/
      for (const name of await readdirOrEmpty(D.tmp)) {
        const file = path.join(D.tmp, name);
        const st = await statOrNull(file);
        if (st && now - st.mtimeMs > TMP_MAX_AGE_MS) await fsp.rm(file, { recursive: true, force: true }).catch(() => {});
      }

      // 5. `used` from scratch: objects walked + objects stored meanwhile + every log segment now + the vault's
      // files; the vault's share: its files + the objects it keeps (+ what refs began to keep meanwhile)
      await logLock(async () => {
        let logBytes = 0;
        for (const name of await readdirOrEmpty(D.log)) {
          if (!SEG_RE.test(name)) continue;
          const st = await statOrNull(path.join(D.log, name));
          if (st) logBytes += st.size;
        }
        let storedMeanwhile = 0;
        for (const n of sweepStored.values()) storedMeanwhile += n;
        vaultFiles = refFiles + pinFiles;
        vaultPinned = pinnedBytes + sweepPinned;
        used = objBytes + storedMeanwhile + logBytes + vaultFiles;
        countedAt = liveAt;
      });
    } finally {
      sweepStored = null;
      sweepPinned = null;
      shortAdded = null;
    }
    if (removedDays || removedObjs || removedPins) {
      const shortly = removedShort ? `, ${removedShort} of them short-lived (no kept version listed them and nothing used them for a day)` : '';
      log('INFO', `sync: sweep removed ${removedDays} day(s) of records, ${removedObjs} object(s) and ${removedPins} pin set(s) older than ${TTL_DAYS} days${shortly}`);
    }
    await flushState();
  }

  return {
    get enabled() {
      return enabled;
    },
    handle,
    hello,
    start,
    flush,
  };
}
