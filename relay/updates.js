// TermPocket relay 1.5 (TermPocket 2.4): updates through your own server. The relay mirrors the desktop app's
// update packages from the project's update feed (by default GitHub's desktop-updates/latest.json) into
// RELAY_DATA/updates/<version>/, serves them to the desktops that present the relay key (Tauri's dynamic update
// server format), and tells every connected desktop at once on its control socket: {t:"update", version}.
//
// The packages are signed with the project's minisign key, and the desktop checks that signature (and the
// version signed in it) before it installs anything. The relay copies each signature from the feed as it is: it
// never needs the private key and cannot make an update that a desktop accepts.
//
// Layout under RELAY_DATA/updates/ (folders 0700, files 0600):
//
//   manifest.json          {v:1, version, notes, pub_date?, feed, at, platforms:{<key>:{file, size, sha256,
//                          signature}}}; written (tmp + rename) once every package of the version is complete
//   <version>/<file>       the packages of a version
//   <version>/.sizes.json  the packages already complete in that folder (a failed download goes on from there)
//   <version>/<file>.part  a package being downloaded: never served, removed at start
//
// At most two version folders exist: the mirrored one and one being downloaded. Only the version of the manifest
// is served, and only the file names the manifest lists.
//
// Routes (PROTOCOL.md §10.17), only when the mirror is on, with Authorization: Bearer <RELAY_KEY>:
//
//   GET|HEAD /updates/v1/<target>/<arch>/<current_version>   204, or 200 {version, notes, pub_date?, url, signature}
//   GET|HEAD /updates/v1/files/<version>/<file>              the package
//
// server.js calls createUpdates() (which touches no file), routes /updates/v1* to handle(), and calls start() once
// the port is ours. Node built-ins only.
//
// Config (env / relay/.env): UPDATES (0 = off), UPDATES_FEED, UPDATES_POLL_MIN (10), UPDATES_MAX_MB (150), and
// SYNC_MIN_FREE_MB (500, shared with sync.js). UPDATES_TEST_POLL_MS is for tests only. See docs/relay.md.

import fs from 'node:fs';
import fsp from 'node:fs/promises';
import path from 'node:path';
import crypto from 'node:crypto';
import http from 'node:http';
import https from 'node:https';
import { Transform } from 'node:stream';
import { pipeline } from 'node:stream/promises';

const MiB = 1024 * 1024;
const DEFAULT_FEED = 'https://github.com/ehabmansour1/TermPocket/releases/download/desktop-updates/latest.json';
/** The platforms the desktop app is built for: the feed's keys (Tauri's `<target>-<arch>`). */
const PLATFORMS = ['windows-x86_64', 'darwin-aarch64', 'darwin-x86_64'];
const VERSION_RE = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z.-]+))?(?:\+([0-9A-Za-z.-]+))?$/;
const PUB_DATE_RE = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/;
const SIGNATURE_RE = /^[A-Za-z0-9+/=]{1,4096}$/;
const FILE_RE = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
/** Names the relay uses for its own work files: never a package name (start() removes them). */
const WORK_RE = /\.(?:part|tmp)$/i;
const SHA256_RE = /^[0-9a-f]{64}$/;
const PLATFORM_PART_RE = /^[a-z0-9_]{1,16}$/;
const HOST_RE = /^(?:[A-Za-z0-9-]{1,63}\.)*[A-Za-z0-9-]{1,63}(?::\d{1,5})?$/;
const HOST6_RE = /^\[[0-9A-Fa-f:.]{2,45}\](?::\d{1,5})?$/;
const LOOPBACK_HOSTS = new Set(['127.0.0.1', '[::1]', 'localhost']);
const REDIRECTS = new Set([301, 302, 303, 307, 308]);
const MAX_VERSION = 64;
const MAX_NOTES = 8000;
const MAX_FEED = MiB;
const MAX_REDIRECTS = 5;
const FIRST_POLL_MS = 20_000;
const HEADERS_MS = 30_000;
const IDLE_MS = 60_000;
const FEED_MS = 30_000;
const PACKAGE_MS = 30 * 60_000;
const FAIL_RATE = { windowMs: 600_000, max: 10 };

// ------------------------------------------------------------------------------------------- versions and feed

/** Semver MAJOR.MINOR.PATCH with an optional -pre and +build, at most 64 characters (no leading "v"). */
export function validVersion(s) {
  return typeof s === 'string' && s.length <= MAX_VERSION && VERSION_RE.test(s);
}

function versionParts(s) {
  const m = typeof s === 'string' && s.length <= MAX_VERSION ? VERSION_RE.exec(s) : null;
  if (!m) throw new TypeError(`not a version: ${String(s).slice(0, 80)}`);
  return { nums: [m[1], m[2], m[3]], pre: m[4] === undefined ? null : m[4].split('.') };
}

/** Compares two runs of digits as numbers (any length). */
function compareDigits(a, b) {
  const x = a.replace(/^0+(?=\d)/, '');
  const y = b.replace(/^0+(?=\d)/, '');
  if (x.length !== y.length) return x.length < y.length ? -1 : 1;
  return x < y ? -1 : x > y ? 1 : 0;
}

/** Semver precedence: -1, 0 or 1 (a prerelease is older than its release; build metadata is ignored). */
export function compareVersions(a, b) {
  const x = versionParts(a);
  const y = versionParts(b);
  for (let i = 0; i < 3; i++) {
    const c = compareDigits(x.nums[i], y.nums[i]);
    if (c) return c;
  }
  if (x.pre === null || y.pre === null) {
    if (x.pre === y.pre) return 0;
    return x.pre === null ? 1 : -1;
  }
  const n = Math.min(x.pre.length, y.pre.length);
  for (let i = 0; i < n; i++) {
    const p = x.pre[i];
    const q = y.pre[i];
    const pNum = /^\d+$/.test(p);
    const qNum = /^\d+$/.test(q);
    let c;
    if (pNum && qNum) c = compareDigits(p, q);
    else if (pNum !== qNum) c = pNum ? -1 : 1;
    else c = p < q ? -1 : p > q ? 1 : 0;
    if (c) return c;
  }
  if (x.pre.length === y.pre.length) return 0;
  return x.pre.length < y.pre.length ? -1 : 1;
}

/** At most `n` UTF-16 units, never ending in half a surrogate pair. */
function cut(s, n) {
  if (s.length <= n) return s;
  const t = s.slice(0, n);
  return /[\uD800-\uDBFF]$/.test(t) ? t.slice(0, -1) : t;
}

/** https, or (tests only) http to this computer. */
function allowedUrl(u, allowHttp) {
  if (u.protocol === 'https:') return true;
  return allowHttp && u.protocol === 'http:' && LOOPBACK_HOSTS.has(u.hostname);
}

const isObject = (v) => !!v && typeof v === 'object' && !Array.isArray(v);

/** One platform entry of the feed: {url, signature, file}, or the reason it cannot be used. */
function feedEntry(e, allowHttp) {
  if (!isObject(e)) return 'not an object';
  if (typeof e.url !== 'string') return 'no url';
  let u;
  try {
    u = new URL(e.url);
  } catch {
    return 'bad url';
  }
  if (!allowedUrl(u, allowHttp)) return 'the url is not https';
  if (typeof e.signature !== 'string' || !SIGNATURE_RE.test(e.signature)) return 'bad signature';
  let file = '';
  try {
    file = decodeURIComponent(u.pathname.slice(u.pathname.lastIndexOf('/') + 1));
  } catch {
    file = '';
  }
  if (!FILE_RE.test(file) || WORK_RE.test(file)) return 'bad file name';
  return { url: u.href, signature: e.signature, file };
}

/**
 * The update feed (Tauri's static latest.json) as the mirror uses it: {version, notes, pub_date?, platforms:
 * {<key>: {url, signature, file}}}. Only the desktop app's three platforms are read; a bad entry is skipped
 * (`warn(key, reason)`). Throws an Error with a short reason when the feed cannot be used.
 * @param {unknown} json
 * @param {{allowHttp?: boolean, warn?: (key: string, reason: string) => void}} [o]
 */
export function parseFeed(json, { allowHttp = false, warn = () => {} } = {}) {
  if (!isObject(json)) throw new Error('feed: not a JSON object');
  let version = typeof json.version === 'string' ? json.version : '';
  if (version.startsWith('v')) version = version.slice(1);
  if (!validVersion(version)) throw new Error('feed: bad version');
  const out = { version, notes: typeof json.notes === 'string' ? cut(json.notes, MAX_NOTES) : '' };
  if (typeof json.pub_date === 'string' && PUB_DATE_RE.test(json.pub_date)) out.pub_date = json.pub_date;
  const src = isObject(json.platforms) ? json.platforms : {};
  const platforms = {};
  const urlOf = new Map(); // file name → url: two platforms may share one package, never one name
  for (const key of PLATFORMS) {
    if (!Object.hasOwn(src, key)) continue;
    const r = feedEntry(src[key], allowHttp);
    if (typeof r === 'string') {
      warn(key, r);
      continue;
    }
    if (urlOf.has(r.file) && urlOf.get(r.file) !== r.url) {
      warn(key, 'another platform has a different package of that name');
      continue;
    }
    urlOf.set(r.file, r.url);
    platforms[key] = r;
  }
  if (!Object.keys(platforms).length) throw new Error('feed: no usable platform');
  out.platforms = platforms;
  return out;
}

/** manifest.json as the mirror uses it ({version, notes, pub_date?, platforms}), or null when it is not valid. */
function checkManifest(m) {
  if (!isObject(m) || m.v !== 1 || !validVersion(m.version) || !isObject(m.platforms)) return null;
  const platforms = {};
  for (const [key, e] of Object.entries(m.platforms)) {
    if (!PLATFORMS.includes(key) || !isObject(e)) return null;
    if (typeof e.file !== 'string' || !FILE_RE.test(e.file) || WORK_RE.test(e.file)) return null;
    if (!Number.isSafeInteger(e.size) || e.size <= 0) return null;
    if (typeof e.sha256 !== 'string' || !SHA256_RE.test(e.sha256)) return null;
    if (typeof e.signature !== 'string' || !SIGNATURE_RE.test(e.signature)) return null;
    platforms[key] = { file: e.file, size: e.size, sha256: e.sha256, signature: e.signature };
  }
  if (!Object.keys(platforms).length) return null;
  const out = { version: m.version, notes: typeof m.notes === 'string' ? cut(m.notes, MAX_NOTES) : '' };
  if (typeof m.pub_date === 'string' && PUB_DATE_RE.test(m.pub_date)) out.pub_date = m.pub_date;
  out.platforms = platforms;
  return out;
}

/** A whole-number setting from the environment, or `def` (with a WARN) when it is out of range. */
function intSetting(env, name, def, min, max, log) {
  const raw = String(env[name] ?? '').trim();
  if (!raw) return def;
  const n = Number(raw);
  if (!/^\d+$/.test(raw) || !Number.isSafeInteger(n) || n < min || n > max) {
    log('WARN', `updates: ${name}=${raw} is not a whole number from ${min} to ${max}; using ${def ?? 'none'}`);
    return def;
  }
  return n;
}

const rmQuiet = (p) => {
  try {
    fs.rmSync(p, { recursive: true, force: true });
  } catch {
    /* retried later */
  }
};

// ------------------------------------------------------------------------------------------- the mirror

/**
 * @param {{dataDir: string|null, env?: object, log: (level: string, ...msg: any[]) => void,
 *          notify: (msg: object) => void, keyMatches: (k: string) => boolean, clientIp: (req) => string,
 *          makeLimiter: (o: {windowMs: number, max: number}) => {blocked(k): boolean, hit(k): void},
 *          version: string}} opts
 *          dataDir: <RELAY_DATA>/updates, or null when RELAY_DATA is memory-only. notify: to every non-legacy
 *          open control socket. version: the relay's version (User-Agent).
 * @returns {{enabled: boolean, start(): void, stop(): void, current(): string|null, handle(req, res): void}}
 */
export function createUpdates({ dataDir, env = process.env, log, notify, keyMatches, clientIp, makeLimiter, version }) {
  const switchedOff = String(env.UPDATES ?? '').trim() === '0';
  const testMs = intSetting(env, 'UPDATES_TEST_POLL_MS', null, 50, 600_000, log);
  const testMode = testMs !== null;
  const POLL_MIN = intSetting(env, 'UPDATES_POLL_MIN', 10, 1, 1440, log);
  const MAX_BYTES = intSetting(env, 'UPDATES_MAX_MB', 150, 1, 2048, log) * MiB;
  const FLOOR = intSetting(env, 'SYNC_MIN_FREE_MB', 500, 0, 1_000_000_000_000, log) * MiB;
  let feedUrl = null;
  try {
    const u = new URL(String(env.UPDATES_FEED ?? '').trim() || DEFAULT_FEED);
    if (allowedUrl(u, testMode)) feedUrl = u.href;
  } catch {
    feedUrl = null;
  }
  const enabled = !!dataDir && !switchedOff && feedUrl !== null;
  const everyMs = testMode ? testMs : POLL_MIN * 60_000;
  const again = testMode ? `${testMs} ms` : `${POLL_MIN} min`;
  const userAgent = `termpocket-relay/${version}`;
  const manifestFile = dataDir ? path.join(dataDir, 'manifest.json') : null;
  const limiter = makeLimiter(FAIL_RATE);

  /** The complete mirror {version, notes, pub_date?, platforms:{<key>:{file, size, sha256, signature}}}, or null. */
  let mirror = null;
  let started = false;
  let stopped = false;
  let polling = false;
  let firstTimer = null;
  let everyTimer = null;
  /** The feed version last reported as older than the mirror (one WARN per feed version). */
  let warnedOlder = null;
  /** Requests in flight: stop() ends them. */
  const active = new Set();

  const current = () => (mirror ? mirror.version : null);

  function start() {
    if (started) return;
    started = true;
    if (!enabled) {
      if (switchedOff) log('INFO', 'updates: off (UPDATES=0)');
      else if (!dataDir) log('INFO', 'updates: off (RELAY_DATA is memory-only)');
      else log('WARN', 'updates: off (UPDATES_FEED must be an https URL)');
      return;
    }
    log('INFO', `updates: on (feed ${feedUrl}, every ${POLL_MIN} min)`);
    if (testMode) log('WARN', 'updates: test mode (UPDATES_TEST_POLL_MS)');
    try {
      fs.mkdirSync(dataDir, { recursive: true, mode: 0o700 });
    } catch (e) {
      log('WARN', `updates: cannot make ${dataDir} (${e.code || e.message}); trying again in ${again}`);
    }
    const { kept, keep } = loadManifest();
    mirror = kept;
    tidyAtStart(keep);
    if (mirror) log('INFO', `updates: serving ${mirror.version} (mirrored before)`);
    firstTimer = setTimeout(() => {
      firstTimer = null;
      if (stopped) return;
      everyTimer = setInterval(poll, everyMs);
      everyTimer.unref();
      poll();
    }, testMode ? testMs : FIRST_POLL_MS);
    firstTimer.unref();
  }

  function stop() {
    stopped = true;
    if (firstTimer) clearTimeout(firstTimer);
    if (everyTimer) clearInterval(everyTimer);
    firstTimer = null;
    everyTimer = null;
    for (const req of active) req.destroy(new Error('the relay is stopping'));
    active.clear();
  }

  /**
   * manifest.json at start: {kept} is the mirror when every file it lists is there with its size; {keep} is the
   * version folder to keep (also when the mirror is dropped: its complete files are not downloaded again).
   */
  function loadManifest() {
    let text;
    try {
      text = fs.readFileSync(manifestFile, 'utf8');
    } catch (e) {
      if (e.code !== 'ENOENT') log('WARN', `updates: cannot read ${manifestFile} (${e.code || e.message})`);
      return { kept: null, keep: null };
    }
    let m = null;
    try {
      m = checkManifest(JSON.parse(text.replace(/^\uFEFF/, '')));
    } catch {
      m = null;
    }
    if (!m) {
      log('WARN', 'updates: manifest.json is not valid: the update is downloaded again');
      rmQuiet(manifestFile);
      return { kept: null, keep: null };
    }
    for (const e of Object.values(m.platforms)) {
      let st = null;
      try {
        st = fs.statSync(path.join(dataDir, m.version, e.file));
      } catch {
        st = null;
      }
      if (!st || !st.isFile() || st.size !== e.size) {
        log('WARN', `updates: ${e.file} is missing or changed; it is downloaded again`);
        rmQuiet(manifestFile);
        return { kept: null, keep: m.version };
      }
    }
    return { kept: m, keep: m.version };
  }

  /** Removes every folder under dataDir but `keep`, and every *.part and *.tmp (at start nothing downloads). */
  function tidyAtStart(keep) {
    let entries = [];
    try {
      entries = fs.readdirSync(dataDir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const p = path.join(dataDir, e.name);
      if (e.isDirectory()) {
        if (e.name !== keep) {
          rmQuiet(p);
          continue;
        }
        let inner = [];
        try {
          inner = fs.readdirSync(p, { withFileTypes: true });
        } catch {
          inner = [];
        }
        for (const f of inner) if (f.isFile() && WORK_RE.test(f.name)) rmQuiet(path.join(p, f.name));
      } else if (e.isFile() && WORK_RE.test(e.name)) {
        rmQuiet(p);
      }
    }
  }

  async function removeOtherDirs(keep) {
    let entries = [];
    try {
      entries = await fsp.readdir(dataDir, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      if (!e.isDirectory() || keep.includes(e.name)) continue;
      // On Windows an open file cannot be removed: the next poll tries again.
      await fsp.rm(path.join(dataDir, e.name), { recursive: true, force: true }).catch(() => {});
    }
  }

  async function writeJsonAtomic(file, obj, pretty = false) {
    const tmp = `${file}.tmp`;
    try {
      await fsp.writeFile(tmp, `${JSON.stringify(obj, null, pretty ? 2 : 0)}\n`, { encoding: 'utf8', mode: 0o600 });
      await fsp.rename(tmp, file);
    } catch (e) {
      await fsp.rm(tmp, { force: true }).catch(() => {});
      throw e;
    }
  }

  async function freeBytes() {
    if (typeof fsp.statfs !== 'function') return null;
    try {
      const s = await fsp.statfs(dataDir);
      const v = Number(s.bavail) * Number(s.bsize);
      return Number.isFinite(v) ? v : null;
    } catch {
      return null; // unknown: not checked
    }
  }

  // ----------------------------------------------------------------------------------------- downloads

  /** One GET of `u` (no redirect handling): resolves with the response once its headers are in. */
  function getOnce(u, accept, job) {
    return new Promise((resolve, reject) => {
      const mod = u.protocol === 'https:' ? https : http;
      const req = mod.get(u, { headers: { 'User-Agent': userAgent, Accept: accept }, agent: false });
      job.req = req;
      active.add(req);
      const fail = (why) => {
        if (!job.why) job.why = why;
        req.destroy(new Error(why));
      };
      const headersTimer = setTimeout(() => fail(`no answer in ${HEADERS_MS / 1000} s`), HEADERS_MS);
      req.setTimeout(IDLE_MS, () => fail(`no data for ${IDLE_MS / 1000} s`));
      req.on('response', (res) => {
        clearTimeout(headersTimer);
        res.on('error', () => {}); // a cut body ends the reader below (or nobody reads it)
        resolve(res);
      });
      req.on('error', (e) => {
        clearTimeout(headersTimer);
        reject(new Error(job.why || e.code || e.message));
      });
      req.on('close', () => {
        clearTimeout(headersTimer);
        active.delete(req);
      });
      if (stopped) fail('the relay is stopping');
    });
  }

  /**
   * GET `url` (Accept `accept`), following at most MAX_REDIRECTS redirects; every hop must be https (or, in test
   * mode, http to this computer). Resolves {res, job} with the 200 answer; call job.done() when finished with it.
   * Errors are `<what>: <reason>`.
   */
  async function open(url, accept, totalMs, what) {
    const job = { req: null, why: null, timer: null };
    job.done = () => {
      clearTimeout(job.timer);
      if (job.req) job.req.destroy();
    };
    job.timer = setTimeout(() => {
      const why = `no complete answer in ${totalMs >= 60_000 ? `${totalMs / 60_000} min` : `${totalMs / 1000} s`}`;
      if (!job.why) job.why = why;
      if (job.req) job.req.destroy(new Error(why));
    }, totalMs);
    let u = new URL(url);
    try {
      for (let hop = 0; ; hop++) {
        if (!allowedUrl(u, testMode)) {
          throw new Error(hop ? `refused a redirect to ${u.protocol}//${u.host} (https only)` : 'the address is not https');
        }
        if (stopped) throw new Error('the relay is stopping');
        const res = await getOnce(u, accept, job);
        const status = res.statusCode;
        if (REDIRECTS.has(status)) {
          const loc = res.headers.location;
          res.destroy();
          if (hop >= MAX_REDIRECTS) throw new Error('too many redirects');
          if (typeof loc !== 'string' || !loc) throw new Error('a redirect without Location');
          try {
            u = new URL(loc, u);
          } catch {
            throw new Error('a redirect to a bad address');
          }
          continue;
        }
        if (status !== 200) {
          res.destroy();
          throw new Error(`HTTP ${status}`);
        }
        return { res, job };
      }
    } catch (e) {
      job.done();
      throw new Error(`${what}: ${job.why || e.message}`);
    }
  }

  /** The feed: {feed, skipped: [{key, why}]}. */
  async function readFeed() {
    const { res, job } = await open(feedUrl, 'application/json', FEED_MS, 'feed');
    let text;
    try {
      const cl = res.headers['content-length'];
      if (cl !== undefined && Number(cl) > MAX_FEED) throw new Error('feed: larger than 1 MiB');
      const chunks = [];
      let n = 0;
      try {
        for await (const c of res) {
          n += c.length;
          if (n > MAX_FEED) throw new Error('feed: larger than 1 MiB');
          chunks.push(c);
        }
      } catch (e) {
        if (String(e.message).startsWith('feed: ')) throw e;
        throw new Error(`feed: ${job.why || 'download incomplete'}`);
      }
      text = Buffer.concat(chunks).toString('utf8').replace(/^\uFEFF/, '');
    } finally {
      job.done();
    }
    let json;
    try {
      json = JSON.parse(text);
    } catch {
      throw new Error('feed: not JSON');
    }
    const skipped = [];
    const warnSkips = () => {
      for (const s of skipped) log('WARN', `updates: feed: ${s.key} skipped (${s.why})`);
    };
    try {
      return { feed: parseFeed(json, { allowHttp: testMode, warn: (key, why) => skipped.push({ key, why }) }), skipped, warnSkips };
    } catch (e) {
      warnSkips();
      throw e;
    }
  }

  /** Downloads one package into `dir`/<file> (through <file>.part): {size, sha256}. */
  async function fetchPackage(url, dir, file) {
    const { res, job } = await open(url, 'application/octet-stream', PACKAGE_MS, file);
    const part = path.join(dir, `${file}.part`);
    let wrote = false;
    try {
      const cl = res.headers['content-length'];
      if (typeof cl !== 'string' || !/^\d{1,15}$/.test(cl) || Number(cl) === 0) throw new Error(`${file}: no Content-Length`);
      const size = Number(cl);
      if (size > MAX_BYTES) throw new Error(`${file}: larger than UPDATES_MAX_MB`);
      const free = await freeBytes();
      if (free !== null && free < size + FLOOR) throw new Error(`${file}: not enough free disk space`);
      if (stopped) throw new Error(`${file}: the relay is stopping`);
      const hash = crypto.createHash('sha256');
      let n = 0;
      const meter = new Transform({
        transform(chunk, _enc, cb) {
          n += chunk.length;
          if (n > size) {
            cb(new Error(`${file}: more bytes than Content-Length`));
            return;
          }
          hash.update(chunk);
          cb(null, chunk);
        },
      });
      wrote = true;
      try {
        await pipeline(res, meter, fs.createWriteStream(part, { mode: 0o600 }));
      } catch (e) {
        if (String(e.message).startsWith(`${file}: `)) throw e;
        const why = job.why || (e.code && e.code !== 'ERR_STREAM_PREMATURE_CLOSE' ? e.code : null);
        throw new Error(`${file}: download incomplete${why ? ` (${why})` : ''}`);
      }
      if (n !== size) throw new Error(`${file}: download incomplete`);
      await fsp.rename(part, path.join(dir, file));
      wrote = false;
      return { size, sha256: hash.digest('hex') };
    } catch (e) {
      // A stopped relay leaves its .part (start() removes it); a failed download does not.
      if (wrote && !stopped) await fsp.rm(part, { force: true }).catch(() => {});
      throw e;
    } finally {
      job.done();
    }
  }

  async function readSizes(dir) {
    try {
      const v = JSON.parse(await fsp.readFile(path.join(dir, '.sizes.json'), 'utf8'));
      return isObject(v) ? v : {};
    } catch {
      return {};
    }
  }

  async function sizeIs(file, size) {
    try {
      const st = await fsp.stat(file);
      return st.isFile() && st.size === size;
    } catch {
      return false;
    }
  }

  /** Mirrors `feed` (newer than the mirror): every package, then the manifest, the switch and the push. */
  async function download(feed) {
    const dir = path.join(dataDir, feed.version);
    await removeOtherDirs([current(), feed.version]);
    await fsp.mkdir(dir, { recursive: true, mode: 0o700 });
    const done = await readSizes(dir);
    const files = new Map(); // file → {url, signature}, in the order of PLATFORMS
    for (const e of Object.values(feed.platforms)) if (!files.has(e.file)) files.set(e.file, { url: e.url, signature: e.signature });
    const got = new Map(); // file → {size, sha256}
    for (const [file, src] of files) {
      if (stopped) throw new Error('the relay is stopping');
      const prev = Object.hasOwn(done, file) && isObject(done[file]) ? done[file] : null;
      if (prev && prev.url === src.url && prev.signature === src.signature && SHA256_RE.test(String(prev.sha256))
        && Number.isSafeInteger(prev.size) && prev.size > 0 && await sizeIs(path.join(dir, file), prev.size)) {
        got.set(file, { size: prev.size, sha256: prev.sha256 });
        continue;
      }
      const r = await fetchPackage(src.url, dir, file);
      got.set(file, r);
      done[file] = { size: r.size, sha256: r.sha256, url: src.url, signature: src.signature };
      await writeJsonAtomic(path.join(dir, '.sizes.json'), done);
    }
    if (stopped) throw new Error('the relay is stopping');
    const platforms = {};
    for (const [key, e] of Object.entries(feed.platforms)) {
      const g = got.get(e.file);
      platforms[key] = { file: e.file, size: g.size, sha256: g.sha256, signature: e.signature };
    }
    const manifest = { v: 1, version: feed.version, notes: feed.notes };
    if (feed.pub_date) manifest.pub_date = feed.pub_date;
    Object.assign(manifest, { feed: feedUrl, at: Date.now(), platforms });
    await writeJsonAtomic(manifestFile, manifest, true);
    const next = { version: feed.version, notes: feed.notes };
    if (feed.pub_date) next.pub_date = feed.pub_date;
    next.platforms = platforms;
    mirror = next;
    warnedOlder = null;
    let total = 0;
    for (const g of got.values()) total += g.size;
    log('INFO', `updates: ${feed.version} is ready (${got.size} file${got.size === 1 ? '' : 's'}, ${(total / MiB).toFixed(1)} MB)`);
    try {
      notify({ t: 'update', version: feed.version });
    } catch (e) {
      log('WARN', `updates: could not tell the desktops (${e.message})`);
    }
    await removeOtherDirs([feed.version]);
  }

  async function pollOnce() {
    const { feed, warnSkips } = await readFeed();
    const cur = current();
    if (cur !== null) {
      const c = compareVersions(feed.version, cur);
      if (c === 0) {
        // Folders an earlier switch could not remove (Windows: a file was open) go now.
        await removeOtherDirs([cur]);
        return;
      }
      if (c < 0) {
        if (warnedOlder !== feed.version) {
          warnedOlder = feed.version;
          log('WARN', `updates: the feed has ${feed.version}, older than the mirrored ${cur}: keeping ${cur} (remove ${dataDir} to follow the feed back)`);
        }
        return;
      }
    }
    warnSkips();
    await download(feed);
  }

  async function poll() {
    if (polling || stopped) return;
    polling = true;
    try {
      await pollOnce();
    } catch (e) {
      if (!stopped) log('WARN', `updates: ${(e && e.message) || e}; trying again in ${again}`);
    } finally {
      polling = false;
    }
  }

  // ----------------------------------------------------------------------------------------- answers

  const hasBody = (req) => req.headers['transfer-encoding'] !== undefined || (req.headers['content-length'] !== undefined && req.headers['content-length'] !== '0');

  function reply(req, res, status, obj, headers = {}) {
    if (res.headersSent || res.writableEnded || res.destroyed) return;
    const body = JSON.stringify(obj);
    const h = {
      'Content-Type': 'application/json; charset=utf-8',
      'Cache-Control': 'no-store',
      'Content-Length': Buffer.byteLength(body),
      ...headers,
    };
    if (!req.complete && hasBody(req)) {
      // The body is never read: answer, then drop the connection.
      h.Connection = 'close';
      res.once('finish', () => req.socket?.destroy());
    }
    res.writeHead(status, h);
    res.end(body);
  }

  const fail = (req, res, status, code, e, headers) => reply(req, res, status, { ok: false, code, e }, headers);
  const notFound = (req, res) => fail(req, res, 404, 'E_NOTFOUND', 'not found');

  /** The host the desktop reached: X-Forwarded-Host (first value) from the proxy on loopback, else Host. */
  function publicHost(req) {
    const peer = (req.socket.remoteAddress || '').replace(/^::ffff:/, '');
    const loop = peer === '127.0.0.1' || peer === '::1';
    const xfh = req.headers['x-forwarded-host'];
    const h = loop && typeof xfh === 'string' && xfh.trim() ? xfh.split(',')[0].trim() : String(req.headers.host ?? '');
    return HOST_RE.test(h) || HOST6_RE.test(h) ? h : null;
  }

  /** GET /updates/v1/<target>/<arch>/<current_version> */
  function answerCheck(req, res, target, arch, rawCurrent) {
    if (!PLATFORM_PART_RE.test(target) || !PLATFORM_PART_RE.test(arch)) {
      fail(req, res, 400, 'E_BADREQ', 'bad request: platform');
      return;
    }
    let cur;
    try {
      cur = decodeURIComponent(rawCurrent);
    } catch {
      cur = null;
    }
    if (cur !== null && cur.startsWith('v')) cur = cur.slice(1);
    if (cur === null || !validVersion(cur)) {
      fail(req, res, 400, 'E_BADREQ', 'bad request: current_version');
      return;
    }
    const m = mirror;
    const key = `${target}-${arch}`;
    const entry = m && Object.hasOwn(m.platforms, key) ? m.platforms[key] : null;
    if (!entry || compareVersions(m.version, cur) <= 0) {
      res.writeHead(204, { 'Cache-Control': 'no-store' });
      res.end();
      return;
    }
    const host = publicHost(req);
    if (!host) {
      fail(req, res, 400, 'E_HOST', 'bad request: host');
      return;
    }
    const body = { version: m.version, notes: m.notes };
    if (m.pub_date) body.pub_date = m.pub_date;
    body.url = `https://${host}/updates/v1/files/${encodeURIComponent(m.version)}/${encodeURIComponent(entry.file)}`;
    body.signature = entry.signature;
    reply(req, res, 200, body);
  }

  /** GET /updates/v1/files/<version>/<file>: only the mirror's version and the file names its manifest lists. */
  async function serveFile(req, res, rawVersion, rawFile) {
    let v;
    let f;
    try {
      v = decodeURIComponent(rawVersion);
      f = decodeURIComponent(rawFile);
    } catch {
      notFound(req, res);
      return;
    }
    const m = mirror;
    const entry = m && v === m.version ? Object.values(m.platforms).find((e) => e.file === f) : null;
    if (!entry) {
      notFound(req, res);
      return;
    }
    const file = path.join(dataDir, m.version, entry.file);
    let fh = null;
    let size = -1;
    try {
      fh = await fsp.open(file, 'r');
      const st = await fh.stat();
      if (st.isFile()) size = st.size;
    } catch {
      size = -1;
    }
    if (size !== entry.size) {
      if (fh) await fh.close().catch(() => {});
      if (mirror === m) {
        log('WARN', `updates: ${entry.file} is missing or changed; it is downloaded again`);
        mirror = null;
        rmQuiet(manifestFile);
      }
      notFound(req, res);
      return;
    }
    if (res.destroyed) {
      await fh.close().catch(() => {});
      return;
    }
    res.writeHead(200, {
      'Content-Type': 'application/octet-stream',
      'Content-Length': size,
      'Cache-Control': 'private, no-transform',
      'Content-Disposition': `attachment; filename="${entry.file}"`,
    });
    if (req.method === 'HEAD') {
      await fh.close().catch(() => {});
      res.end();
      return;
    }
    // Range is not supported: always the whole file. A read error cuts the answer.
    pipeline(fh.createReadStream(), res).catch(() => res.destroy());
  }

  async function serve(req, res) {
    if (req.method !== 'GET' && req.method !== 'HEAD') {
      fail(req, res, 405, 'E_METHOD', `${req.method} is not allowed here`, { Allow: 'GET, HEAD' });
      return;
    }
    const ip = clientIp(req);
    if (limiter.blocked(ip)) {
      fail(req, res, 429, 'E_RATE', 'too many failed attempts from this address: wait 10 minutes');
      return;
    }
    const h = req.headers.authorization;
    if (!keyMatches(typeof h === 'string' && h.startsWith('Bearer ') ? h.slice(7) : null)) {
      limiter.hit(ip);
      log('WARN', `updates: bad relay key from ${ip}`);
      fail(req, res, 401, 'E_AUTH', 'not authorized', { 'WWW-Authenticate': 'Bearer' });
      return;
    }
    const url = req.url || '/';
    const q = url.indexOf('?');
    const parts = (q < 0 ? url : url.slice(0, q)).split('/');
    if (parts.length === 6 && parts[0] === '' && parts[1] === 'updates' && parts[2] === 'v1') {
      if (parts[3] === 'files') {
        await serveFile(req, res, parts[4], parts[5]);
        return;
      }
      answerCheck(req, res, parts[3], parts[4], parts[5]);
      return;
    }
    notFound(req, res);
  }

  function handle(req, res) {
    serve(req, res).catch((e) => {
      if (res.headersSent) {
        res.destroy();
        return;
      }
      log('ERROR', `updates: ${req.method} ${String(req.url).slice(0, 120)}: ${(e && e.stack) || e}`);
      fail(req, res, 500, 'E_INTERNAL', 'internal error on the relay');
    });
  }

  return { enabled, start, stop, current, handle };
}
