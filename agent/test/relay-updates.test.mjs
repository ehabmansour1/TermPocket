// Relay 1.5 (relay/updates.js + the hooks in relay/server.js): updates through your own server, the mirror of the
// desktop app's updates (/updates/v1, the {t:"update"} push, /healthz `updates`; PROTOCOL.md §10.20). The unit part
// imports relay/updates.js; the rest spawns the REAL relay like relay-sync.test.mjs (a temp RELAY_DATA, an explicit
// free PORT, every setting given so a developer's relay/.env cannot leak in) with UPDATES_TEST_POLL_MS=200 and a
// stand-in feed on 127.0.0.1 (node:http) that serves latest.json and synthetic packages (random bytes), and can
// stall, cut, redirect and change them. Never GitHub, never the user's relay.
// Run: node --test test/relay-updates.test.mjs
import { test, after, afterEach } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import path from 'node:path';
import fs from 'node:fs';
import os from 'node:os';
import crypto from 'node:crypto';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import WebSocket from 'ws';
import { compareVersions, validVersion, parseFeed } from '../../relay/updates.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RELAY_DIR = path.resolve(HERE, '..', '..', 'relay');
const SKIP = fs.existsSync(path.join(RELAY_DIR, 'node_modules', 'ws')) ? false : 'run npm ci in relay/';
const KEY = crypto.randomBytes(32).toString('base64url');
const KEY_AUTH = `Bearer ${KEY}`;
const KiB = 1024;
const MiB = 1024 * KiB;
const ID_A = '01UPDATESRELAY00000000000A';
const ID_B = '01UPDATESRELAY00000000000B';
const PLATFORMS = ['windows-x86_64', 'darwin-aarch64', 'darwin-x86_64'];
const STEP = { skip: SKIP, timeout: 90_000 };

// Each test's relays, feeds, sockets and folders go when it ends (a relay in test mode polls every 200 ms).
const cleanups = [];
async function runCleanups() {
  while (cleanups.length) {
    const c = cleanups.pop();
    try {
      await c();
    } catch {
      /* best effort */
    }
  }
}
afterEach(runCleanups);
after(runCleanups);

const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const sha256 = (b) => crypto.createHash('sha256').update(b).digest('hex');
const tmpDir = (prefix) => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  cleanups.push(() => fs.rmSync(d, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 }));
  return d;
};
const freePort = () => new Promise((resolve) => {
  const s = http.createServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)); });
});
async function waitFor(fn, ms = 15_000, what = 'condition') {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(25);
  }
}
const count = (text, re) => (text.match(new RegExp(re.source, 'g')) || []).length;

// ---------------------------------------------------------------------------------------- the stand-in feed

/**
 * A stand-in update feed on 127.0.0.1: GET /latest.json (404 until set), /files/<name> (the packages, with
 * Content-Length), /r/<n>/<name> (n redirects, then the package), /away/<name> (a redirect to http://pc.example.com).
 * A stalled package sends its headers and half its bytes, then waits for release(name); a cut one sends half and
 * drops the connection; a "no length" one is sent chunked.
 */
async function feedServer() {
  const files = new Map();
  const stalls = new Map();
  const cuts = new Set();
  const noLength = new Set();
  const hits = [];
  let feed = null;
  const server = http.createServer((req, res) => {
    res.on('error', () => {});
    const p = new URL(req.url, 'http://x').pathname;
    hits.push(p);
    if (p === '/latest.json') {
      if (!feed) {
        res.writeHead(404).end();
        return;
      }
      const b = Buffer.from(JSON.stringify(feed));
      res.writeHead(200, { 'Content-Type': 'application/json', 'Content-Length': b.length }).end(b);
      return;
    }
    let m = /^\/r\/(\d+)\/([^/]+)$/.exec(p);
    if (m) {
      const n = Number(m[1]);
      res.writeHead(302, { Location: n > 1 ? `/r/${n - 1}/${m[2]}` : `/files/${m[2]}`, 'Content-Length': 0 }).end();
      return;
    }
    if (p.startsWith('/away/')) {
      res.writeHead(302, { Location: 'http://pc.example.com/x', 'Content-Length': 0 }).end();
      return;
    }
    m = /^\/files\/([^/]+)$/.exec(p);
    const name = m ? decodeURIComponent(m[1]) : null;
    const buf = name !== null ? files.get(name) : undefined;
    if (!buf) {
      res.writeHead(404).end();
      return;
    }
    if (noLength.has(name)) {
      res.writeHead(200, { 'Content-Type': 'application/octet-stream' });
      res.end(buf);
      return;
    }
    res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': buf.length });
    const half = buf.length >> 1;
    if (cuts.has(name)) {
      res.write(buf.subarray(0, half), () => res.destroy());
      return;
    }
    const st = stalls.get(name);
    if (st) {
      st.started = true;
      res.write(buf.subarray(0, half));
      st.wait.then(() => {
        if (!res.destroyed) res.end(buf.subarray(half));
      });
      return;
    }
    res.end(buf);
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const port = server.address().port;
  const f = {
    port,
    base: `http://127.0.0.1:${port}`,
    hits,
    set: (obj) => { feed = obj; },
    file: (name, buf) => files.set(name, buf),
    stall(name) {
      let release;
      const wait = new Promise((r) => { release = r; });
      stalls.set(name, { wait, release, started: false });
    },
    stalled: (name) => stalls.get(name)?.started === true,
    release(name) {
      const st = stalls.get(name);
      stalls.delete(name);
      if (st) st.release();
    },
    cut: (name) => cuts.add(name),
    noLength: (name) => noLength.add(name),
    async close() {
      for (const st of stalls.values()) st.release();
      stalls.clear();
      server.closeAllConnections?.();
      await new Promise((r) => server.close(() => r()));
    },
  };
  cleanups.push(() => f.close());
  return f;
}

const NAMES = {
  'windows-x86_64': (v) => `TermPocket_${v}_x64-setup.exe`,
  'darwin-aarch64': (v) => `TermPocket_${v}_aarch64.app.tar.gz`,
  'darwin-x86_64': (v) => `TermPocket_${v}_x64.app.tar.gz`,
};
let sigSeq = 0;

/**
 * Puts a version on the stand-in feed: synthetic packages for `keys` (sizes in order) at `route(name)`.
 * Returns {version, notes, pub_date, files: {<key>: {name, buf, signature}}}.
 */
function publish(feed, version, { keys = PLATFORMS, sizes = [64 * KiB, 300 * KiB, MiB], route = (n) => `/files/${encodeURIComponent(n)}`, notes } = {}) {
  const files = {};
  const platforms = {};
  keys.forEach((key, i) => {
    const name = NAMES[key](version);
    const buf = crypto.randomBytes(sizes[i] ?? sizes[0]);
    sigSeq += 1;
    const signature = Buffer.from(`synthetic signature ${sigSeq} of ${name}`).toString('base64');
    feed.file(name, buf);
    files[key] = { name, buf, signature };
    platforms[key] = { signature, url: `${feed.base}${route(name)}` };
  });
  const rel = { version, notes: notes ?? `TermPocket ${version}: synthetic notes.\nA second line.`, pub_date: '2026-12-27T10:00:00Z', files };
  feed.set({ version, notes: rel.notes, pub_date: rel.pub_date, platforms });
  return rel;
}

// ---------------------------------------------------------------------------------------- the relay

/** Spawns relay/server.js reading `feed`'s latest.json; {url, port, data, updates, out(), exited, stop()}. */
async function startRelay({ feed, data, web, env = {} } = {}) {
  const p = await freePort();
  const dataDir = data ?? path.join(tmpDir('tp-relay-upd-'), 'data');
  let webRoot = web;
  if (!webRoot) {
    webRoot = tmpDir('tp-relay-upd-web-');
    fs.writeFileSync(path.join(webRoot, 'index.html'), '<!doctype html><title>t</title>');
  }
  const child = spawn(process.execPath, [path.join(RELAY_DIR, 'server.js')], {
    env: {
      ...process.env,
      RELAY_KEY: KEY,
      PORT: String(p),
      HOST: '127.0.0.1',
      WEB_ROOT: webRoot,
      RELAY_DATA: dataDir,
      RELAY_DEFAULT_MACHINE: '',
      RELAY_MAX_MACHINES: '',
      SYNC: '',
      SYNC_QUOTA_MB: '2',
      SYNC_TTL_DAYS: '',
      SYNC_MIN_FREE_MB: '0',
      SYNC_MAX_OBJ: '',
      SYNC_SWEEP_MS: '600000',
      SYNC_MAX_DEVICES: '',
      UPDATES: '',
      // Never GitHub: a relay without a stand-in feed gets an address nothing answers.
      UPDATES_FEED: feed ? `${feed.base}/latest.json` : 'http://127.0.0.1:9/latest.json',
      UPDATES_POLL_MIN: '',
      UPDATES_MAX_MB: '',
      UPDATES_TEST_POLL_MS: '200',
      ...env,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  let out = '';
  child.stdout.on('data', (d) => { out += d; });
  child.stderr.on('data', (d) => { out += d; });
  const exited = new Promise((r) => child.once('exit', (code) => r(code)));
  const relay = {
    port: p,
    url: `ws://127.0.0.1:${p}`,
    data: dataDir,
    updates: path.join(dataDir, 'updates'),
    out: () => out,
    exited,
    async stop() {
      if (child.exitCode === null && child.signalCode === null) {
        child.kill();
        await exited;
      }
    },
  };
  cleanups.push(() => relay.stop());
  await waitFor(() => {
    if (child.exitCode !== null) throw new Error(`relay exited (${child.exitCode}):\n${out}`);
    return /sync: (ready|off)/.test(out) && /updates: (on|off)/.test(out);
  }, 10_000, `the relay to start\n${out}`);
  return relay;
}

/**
 * One HTTP request on its own connection with an X-Forwarded-For (the relay trusts it from loopback, so the
 * per-address limits stay apart between tests): {status, headers, buf, json}.
 */
function request(relay, method, p, { auth, headers = {}, ip = '198.51.100.1' } = {}) {
  return new Promise((resolve, reject) => {
    const h = { 'X-Forwarded-For': ip, ...headers };
    if (auth) h.Authorization = auth;
    const r = http.request({ host: '127.0.0.1', port: relay.port, method, path: p, headers: h, agent: false }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => {
        const buf = Buffer.concat(chunks);
        let j = null;
        try {
          j = JSON.parse(buf.toString('utf8'));
        } catch {
          j = null;
        }
        resolve({ status: res.statusCode, headers: res.headers, buf, json: j });
      });
      res.on('error', reject);
    });
    r.on('error', reject);
    r.end();
  });
}
const get = (relay, p, opts = {}) => request(relay, 'GET', p, { auth: KEY_AUTH, ...opts });
const health = async (relay, q = '') => JSON.parse((await request(relay, 'GET', `/healthz${q}`)).buf.toString());
const mirrored = (relay, version) => waitFor(async () => (await health(relay)).updates === version, 20_000, `the mirror of ${version}\n${relay.out()}`);
const checkPath = (key, cur) => `/updates/v1/${key.replace('-', '/')}/${cur}`;

/** A stand-in agent's control socket on /agent[?m=<id>]: {ws, msgs, hello}. */
async function agent(relay, m, ip = '198.51.100.3') {
  const ws = new WebSocket(`${relay.url}/agent${m ? `?m=${m}` : ''}`, { headers: { Authorization: KEY_AUTH, 'X-Forwarded-For': ip } });
  ws.on('error', () => {});
  cleanups.push(() => ws.terminate());
  const msgs = [];
  ws.on('message', (d) => msgs.push(JSON.parse(String(d))));
  await new Promise((resolve, reject) => { ws.once('open', resolve); ws.once('error', reject); });
  const hello = await waitFor(() => msgs.find((x) => x.t === 'hello'), 5000, 'the hello');
  return { ws, msgs, hello };
}
const updatesOf = (msgs) => msgs.filter((x) => x.t === 'update');

/** Every entry under `dir` ("rel/" for folders), sorted. */
function listing(dir) {
  const outList = [];
  const walk = (d, rel) => {
    let entries = [];
    try {
      entries = fs.readdirSync(d, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const r = rel ? `${rel}/${e.name}` : e.name;
      if (e.isDirectory()) {
        outList.push(`${r}/`);
        walk(path.join(d, e.name), r);
      } else {
        outList.push(r);
      }
    }
  };
  walk(dir, '');
  return outList.sort();
}

// ---------------------------------------------------------------------------------------- unit

test('1 compareVersions and validVersion: semver precedence, build ignored, no "v", no leading zeros', () => {
  for (const v of ['0.0.0', '2.4.0', '2.4.1-preview', '2.4.1+b1', '1.0.0-alpha.1+x.y', '10.20.30', `1.0.0-${'a'.repeat(58)}`]) {
    assert.equal(validVersion(v), true, v);
  }
  for (const v of ['v2.4.0', '01.2.3', '1.02.3', '1.2.03', '2.4', '2.4.0.1', '', ' 2.4.0', '2.4.0 ', '2.4.0-', '2.4.0+', '2.4.0-a b',
    `1.0.0-${'a'.repeat(59)}`, 5, null, undefined]) {
    assert.equal(validVersion(v), false, String(v));
  }
  const table = [
    ['2.10.0', '2.9.9', 1],
    ['9.10.0', '9.9.9', 1],
    ['9.9.10', '9.9.9', 1],
    ['3.0.0', '2.99.99', 1],
    ['2.4.0', '2.4.0', 0],
    ['2.4.0+b1', '2.4.0+b2', 0],
    ['2.4.0+b1', '2.4.0', 0],
    ['2.4.0-preview', '2.4.0', -1],
    ['2.4.1-preview', '2.4.0', 1],
    ['1.0.0-alpha', '1.0.0-alpha.1', -1],
    ['1.0.0-alpha.1', '1.0.0-alpha.beta', -1],
    ['1.0.0-alpha.beta', '1.0.0-beta', -1],
    ['1.0.0-beta', '1.0.0-beta.2', -1],
    ['1.0.0-beta.2', '1.0.0-beta.11', -1],
    ['1.0.0-beta.11', '1.0.0-rc.1', -1],
    ['1.0.0-rc.1', '1.0.0', -1],
    ['123456789012345678901.0.0', '123456789012345678900.0.0', 1],
  ];
  for (const [a, b, want] of table) {
    assert.equal(compareVersions(a, b), want, `${a} vs ${b}`);
    assert.equal(compareVersions(b, a), want === 0 ? 0 : -want, `${b} vs ${a}`);
  }
  assert.throws(() => compareVersions('v2.4.0', '2.4.0'), TypeError);
  assert.throws(() => compareVersions('2.4.0', '2.4'), TypeError);
  assert.throws(() => compareVersions(null, '2.4.0'), TypeError);
});

test('2 parseFeed: the three platforms only, bad entries skipped with a reason, notes cut, pub_date checked', () => {
  const sig = (s) => Buffer.from(`synthetic signature ${s}`).toString('base64');
  const base = 'https://downloads.example/releases/desktop-v2.4.1';
  const good = {
    version: 'v2.4.1',
    notes: 'Fixes.\nMore fixes.',
    pub_date: '2026-12-27T10:00:00Z',
    platforms: {
      'windows-x86_64': { signature: sig('w'), url: `${base}/TermPocket_2.4.1_x64-setup.exe` },
      'darwin-aarch64': { signature: sig('a'), url: `${base}/TermPocket_2.4.1_aarch64.app.tar.gz` },
      'darwin-x86_64': { signature: sig('x'), url: `${base}/TermPocket_2.4.1_x64.app.tar.gz` },
      'linux-x86_64': { signature: sig('l'), url: `${base}/termpocket_2.4.1_amd64.AppImage` },
    },
  };
  const warns = [];
  const warn = (key, why) => warns.push(`${key}: ${why}`);
  const f = parseFeed(good, { warn });
  assert.deepEqual(Object.keys(f), ['version', 'notes', 'pub_date', 'platforms']);
  assert.deepEqual(f, {
    version: '2.4.1',
    notes: 'Fixes.\nMore fixes.',
    pub_date: '2026-12-27T10:00:00Z',
    platforms: {
      'windows-x86_64': { url: `${base}/TermPocket_2.4.1_x64-setup.exe`, signature: sig('w'), file: 'TermPocket_2.4.1_x64-setup.exe' },
      'darwin-aarch64': { url: `${base}/TermPocket_2.4.1_aarch64.app.tar.gz`, signature: sig('a'), file: 'TermPocket_2.4.1_aarch64.app.tar.gz' },
      'darwin-x86_64': { url: `${base}/TermPocket_2.4.1_x64.app.tar.gz`, signature: sig('x'), file: 'TermPocket_2.4.1_x64.app.tar.gz' },
    },
  });
  assert.deepEqual(warns, [], 'an unknown platform is ignored without a warning');

  // Bad versions.
  for (const version of ['2.4', '01.2.3', 'vv2.4.1', 5, undefined, `2.4.1-${'a'.repeat(60)}`]) {
    assert.throws(() => parseFeed({ ...good, version }), /^Error: feed: bad version$/, String(version));
  }
  assert.throws(() => parseFeed(null), /feed: not a JSON object/);
  assert.throws(() => parseFeed([good]), /feed: not a JSON object/);

  // Bad entries are skipped, each with its reason.
  const w = (entry) => {
    warns.length = 0;
    const r = parseFeed({ ...good, platforms: { ...good.platforms, 'windows-x86_64': entry } }, { warn });
    assert.equal(Object.hasOwn(r.platforms, 'windows-x86_64'), false);
    assert.deepEqual(Object.keys(r.platforms), ['darwin-aarch64', 'darwin-x86_64']);
    return warns.slice();
  };
  assert.deepEqual(w({ signature: sig('w'), url: `${base}/..%2Fx` }), ['windows-x86_64: bad file name']);
  assert.deepEqual(w({ signature: sig('w'), url: `${base}/%2E%2E` }), ['windows-x86_64: bad file name']);
  assert.deepEqual(w({ signature: sig('w'), url: `${base}/setup.exe.part` }), ['windows-x86_64: bad file name']);
  assert.deepEqual(w({ signature: sig('w'), url: `${base}/` }), ['windows-x86_64: bad file name']);
  assert.deepEqual(w({ signature: 'abc def', url: `${base}/a.exe` }), ['windows-x86_64: bad signature']);
  assert.deepEqual(w({ url: `${base}/a.exe` }), ['windows-x86_64: bad signature']);
  assert.deepEqual(w({ signature: sig('w'), url: 'http://127.0.0.1:1/a.exe' }), ['windows-x86_64: the url is not https']);
  assert.deepEqual(w({ signature: sig('w'), url: 'ftp://downloads.example/a.exe' }), ['windows-x86_64: the url is not https']);
  assert.deepEqual(w({ signature: sig('w'), url: 'not a url' }), ['windows-x86_64: bad url']);
  assert.deepEqual(w({ signature: sig('w') }), ['windows-x86_64: no url']);
  assert.deepEqual(w('a string'), ['windows-x86_64: not an object']);

  // Test mode allows http to this computer only.
  const loop = { ...good, platforms: { 'windows-x86_64': { signature: sig('w'), url: 'http://127.0.0.1:1/a.exe' }, 'darwin-aarch64': { signature: sig('a'), url: 'http://pc.example.com/b.tar.gz' } } };
  warns.length = 0;
  const t = parseFeed(loop, { allowHttp: true, warn });
  assert.deepEqual(Object.keys(t.platforms), ['windows-x86_64']);
  assert.equal(t.platforms['windows-x86_64'].file, 'a.exe');
  assert.deepEqual(warns, ['darwin-aarch64: the url is not https']);

  // Two platforms may share one package, never one name for two packages.
  warns.length = 0;
  const shared = parseFeed({ ...good, platforms: { 'darwin-aarch64': { signature: sig('u'), url: `${base}/TermPocket.app.tar.gz` }, 'darwin-x86_64': { signature: sig('u'), url: `${base}/TermPocket.app.tar.gz` } } }, { warn });
  assert.deepEqual(Object.keys(shared.platforms), ['darwin-aarch64', 'darwin-x86_64']);
  const clash = parseFeed({ ...good, platforms: { 'darwin-aarch64': { signature: sig('a'), url: `${base}/arm/TermPocket.app.tar.gz` }, 'darwin-x86_64': { signature: sig('x'), url: `${base}/x64/TermPocket.app.tar.gz` } } }, { warn });
  assert.deepEqual(Object.keys(clash.platforms), ['darwin-aarch64']);
  assert.deepEqual(warns, ['darwin-x86_64: another platform has a different package of that name']);

  // No usable platform.
  assert.throws(() => parseFeed({ ...good, platforms: { 'linux-x86_64': good.platforms['linux-x86_64'] } }), /^Error: feed: no usable platform$/);
  assert.throws(() => parseFeed({ ...good, platforms: [] }), /feed: no usable platform/);
  assert.throws(() => parseFeed({ version: '2.4.1' }), /feed: no usable platform/);

  // Notes: cut at 8000, anything else than a string is "". pub_date: kept only when RFC 3339.
  assert.equal(parseFeed({ ...good, notes: 'x'.repeat(9000) }).notes, 'x'.repeat(8000));
  assert.equal(parseFeed({ ...good, notes: `${'x'.repeat(7999)}\u{1F600}` }).notes, 'x'.repeat(7999), 'never half a surrogate pair');
  assert.equal(parseFeed({ ...good, notes: { text: 'x' } }).notes, '');
  for (const pub of ['2026-12-27', '2026-12-27 10:00:00Z', 'yesterday', 17]) {
    assert.equal('pub_date' in parseFeed({ ...good, pub_date: pub }), false, String(pub));
  }
  assert.equal(parseFeed({ ...good, pub_date: '2026-12-27T10:00:00.123+02:00' }).pub_date, '2026-12-27T10:00:00.123+02:00');
});

// ---------------------------------------------------------------------------------------- the real relay

test('3 the mirror: /healthz updates, the 200 answer, every package byte for byte, HEAD, manifest.json', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const relay = await startRelay({ feed });
  const h0 = await health(relay);
  assert.deepEqual(Object.keys(h0), ['ok', 'relay', 'multi', 'pcOnline', 'sync', 'updates'], 'updates is the last field');
  assert.deepEqual(Object.keys(await health(relay, `?m=${ID_A}`)).at(-1), 'updates');
  await mirrored(relay, '9.9.9');
  assert.equal((await health(relay, `?m=${ID_A}`)).updates, '9.9.9');
  assert.match(relay.out(), /INFO updates: on \(feed http:\/\/127\.0\.0\.1:\d+\/latest\.json, every 10 min\)/);
  assert.match(relay.out(), /WARN updates: test mode \(UPDATES_TEST_POLL_MS\)/);
  assert.match(relay.out(), /INFO updates: 9\.9\.9 is ready \(3 files, \d+\.\d MB\)/);

  for (const key of PLATFORMS) {
    const f = rel.files[key];
    const r = await get(relay, checkPath(key, '2.4.0'));
    assert.equal(r.status, 200, `${key}: ${r.buf}`);
    assert.equal(r.headers['cache-control'], 'no-store');
    assert.equal(r.headers['content-type'], 'application/json; charset=utf-8');
    const url = `https://127.0.0.1:${relay.port}/updates/v1/files/9.9.9/${f.name}`;
    assert.equal(r.buf.toString(), JSON.stringify({ version: '9.9.9', notes: rel.notes, pub_date: rel.pub_date, url, signature: f.signature }));

    const file = await get(relay, new URL(r.json.url).pathname);
    assert.equal(file.status, 200);
    assert.ok(file.buf.equals(f.buf), `${key}: the same bytes`);
    assert.equal(file.headers['content-length'], String(f.buf.length));
    assert.equal(file.headers['content-type'], 'application/octet-stream');
    assert.equal(file.headers['cache-control'], 'private, no-transform');
    assert.equal(file.headers['content-disposition'], `attachment; filename="${f.name}"`);
    const head = await request(relay, 'HEAD', new URL(r.json.url).pathname, { auth: KEY_AUTH });
    assert.equal(head.status, 200);
    assert.equal(head.headers['content-length'], String(f.buf.length));
    assert.equal(head.buf.length, 0);
    const headCheck = await request(relay, 'HEAD', checkPath(key, '2.4.0'), { auth: KEY_AUTH });
    assert.equal(headCheck.status, 200);
    assert.equal(headCheck.buf.length, 0);
  }

  const man = JSON.parse(fs.readFileSync(path.join(relay.updates, 'manifest.json'), 'utf8'));
  assert.deepEqual(Object.keys(man), ['v', 'version', 'notes', 'pub_date', 'feed', 'at', 'platforms']);
  assert.equal(man.v, 1);
  assert.equal(man.version, '9.9.9');
  assert.equal(man.feed, `${feed.base}/latest.json`);
  assert.ok(Number.isInteger(man.at) && Math.abs(Date.now() - man.at) < 600_000);
  for (const key of PLATFORMS) {
    const f = rel.files[key];
    assert.deepEqual(man.platforms[key], { file: f.name, size: f.buf.length, sha256: sha256(f.buf), signature: f.signature });
  }
  assert.deepEqual(listing(relay.updates).filter((e) => !e.endsWith('.sizes.json')),
    ['9.9.9/', ...PLATFORMS.map((k) => `9.9.9/${rel.files[k].name}`).sort(), 'manifest.json'].sort());
  // Later polls read the feed again and change nothing.
  const hits = feed.hits.filter((h) => h.startsWith('/files/')).length;
  await delay(700);
  assert.equal(feed.hits.filter((h) => h.startsWith('/files/')).length, hits, 'no package is fetched again');
  assert.equal(count(relay.out(), /is ready/), 1);
});

test('4 answers: 204 when not newer or no package, 400 for a bad platform or version, 405, 404 for anything else', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const relay = await startRelay({ feed });
  await mirrored(relay, '9.9.9');
  const win = rel.files['windows-x86_64'].name;

  for (const p of ['/updates/v1/windows/x86_64/9.9.9', '/updates/v1/windows/x86_64/9.9.9+b1', '/updates/v1/windows/x86_64/10.0.0',
    '/updates/v1/windows/x86_64/9.10.0-rc.1', '/updates/v1/linux/x86_64/2.4.0', '/updates/v1/windows/aarch64/2.4.0', '/updates/v1/darwin/i686/2.4.0']) {
    const r = await get(relay, p);
    assert.equal(r.status, 204, `${p}: ${r.buf}`);
    assert.equal(r.buf.length, 0);
    assert.equal(r.headers['cache-control'], 'no-store');
  }
  for (const p of ['/updates/v1/windows/x86_64/v9.9.8', '/updates/v1/windows/x86_64/9.9.9-rc.1', '/updates/v1/windows/x86_64/2.4.0?x=1&y=2',
    '/updates/v1/darwin/aarch64/0.0.1', '/updates/v1/windows/x86_64/2.4.0%2Bb7']) {
    const r = await get(relay, p);
    assert.equal(r.status, 200, `${p}: ${r.buf}`);
    assert.equal(r.json.version, '9.9.9');
  }
  const bad = (status, code, e) => (r, p) => {
    assert.equal(r.status, status, `${p}: ${r.buf}`);
    assert.deepEqual(r.json, { ok: false, code, e }, p);
    assert.equal(r.headers['content-type'], 'application/json; charset=utf-8');
    assert.equal(r.headers['cache-control'], 'no-store');
  };
  const badPlatform = bad(400, 'E_BADREQ', 'bad request: platform');
  const badVersion = bad(400, 'E_BADREQ', 'bad request: current_version');
  for (const p of ['/updates/v1/windows/x86%2064/2.4.0', '/updates/v1/Windows/x86_64/2.4.0', '/updates/v1/windows-x86_64/x/2.4.0',
    `/updates/v1/${'w'.repeat(17)}/x86_64/2.4.0`, '/updates/v1//x86_64/2.4.0']) {
    badPlatform(await get(relay, p), p);
  }
  for (const p of ['/updates/v1/windows/x86_64/abc', '/updates/v1/windows/x86_64/%E0%A4%A', '/updates/v1/windows/x86_64/',
    '/updates/v1/windows/x86_64/vv2.4.0', '/updates/v1/windows/x86_64/2.4', '/updates/v1/windows/x86_64/..', `/updates/v1/windows/x86_64/2.4.0-${'a'.repeat(60)}`]) {
    badVersion(await get(relay, p), p);
  }
  for (const [method, p] of [['POST', '/updates/v1/windows/x86_64/2.4.0'], ['PUT', `/updates/v1/files/9.9.9/${win}`], ['DELETE', '/updates/v1/foo']]) {
    const r = await request(relay, method, p, { auth: KEY_AUTH });
    bad(405, 'E_METHOD', `${method} is not allowed here`)(r, `${method} ${p}`);
    assert.equal(r.headers.allow, 'GET, HEAD');
  }
  const notFound = bad(404, 'E_NOTFOUND', 'not found');
  for (const p of ['/updates/v1/files/9.9.9/nope', '/updates/v1/foo', '/updates/v1', '/updates/v1/', '/updates/v1?x=1',
    `/updates/v1/files/9.9.8/${win}`, `/updates/v1/files/9.9.9/${win}.part`, '/updates/v1/files/9.9.9/.sizes.json',
    '/updates/v1/files/9.9.9/..%2Fmanifest.json', '/updates/v1/files/9.9.9/%E0%A4%A', `/updates/v1/files/%E0%A4%A/${win}`,
    `/updates/v1/files/9.9.9/${win}/x`, '/updates/v1/files/9.9.9', '/updates/v1/windows/x86_64/2.4.0/x', `/updates/v2/files/9.9.9/${win}`]) {
    const r = await get(relay, p);
    if (p.startsWith('/updates/v2/')) {
      assert.equal(r.status, 404, p); // not a route of the mirror: static files
      continue;
    }
    notFound(r, p);
  }
});

test('5 auth: the relay key as Bearer; 401 E_AUTH without it, 429 E_RATE after 10 failures from one address', STEP, async () => {
  const feed = await feedServer();
  publish(feed, '9.9.9');
  const relay = await startRelay({ feed });
  const ip = '198.51.100.66';
  const p = '/updates/v1/windows/x86_64/2.4.0';
  const tries = [
    {},
    { auth: 'Bearer wrong-key' },
    { auth: `Basic ${Buffer.from(`x:${KEY}`).toString('base64')}` },
    { auth: KEY },
    { auth: `bearer ${KEY}` },
    { auth: `Bearer ${KEY}x` },
  ];
  for (const t of tries) {
    const r = await request(relay, 'GET', p, { ...t, ip });
    assert.equal(r.status, 401, JSON.stringify(t));
    assert.deepEqual(r.json, { ok: false, code: 'E_AUTH', e: 'not authorized' });
    assert.equal(r.headers['www-authenticate'], 'Bearer');
  }
  const files = await request(relay, 'GET', '/updates/v1/files/9.9.9/TermPocket_9.9.9_x64-setup.exe', { ip });
  assert.equal(files.status, 401, 'the packages need the key too');
  for (let i = tries.length + 1; i < 10; i++) assert.equal((await request(relay, 'GET', p, { ip })).status, 401);
  assert.match(relay.out(), /WARN updates: bad relay key from 198\.51\.100\.66/);
  const blocked = await request(relay, 'GET', p, { auth: KEY_AUTH, ip });
  assert.equal(blocked.status, 429);
  assert.deepEqual(blocked.json, { ok: false, code: 'E_RATE', e: 'too many failed attempts from this address: wait 10 minutes' });
  assert.equal((await request(relay, 'GET', '/updates/v1/foo', { auth: KEY_AUTH, ip })).status, 429);
  // Another address with the key is not affected.
  const ok = await request(relay, 'GET', p, { auth: KEY_AUTH, ip: '198.51.100.67' });
  assert.ok(ok.status === 200 || ok.status === 204, String(ok.status));
});

test('6 a half-downloaded version is never served, pushed or shown in /healthz', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const first = rel.files['windows-x86_64'].name;
  const second = rel.files['darwin-aarch64'].name;
  feed.stall(second);
  const relay = await startRelay({ feed });
  const pc = await agent(relay, ID_A);
  await waitFor(() => feed.stalled(second), 20_000, `the second package to start\n${relay.out()}`);
  await waitFor(() => fs.existsSync(path.join(relay.updates, '9.9.9', `${second}.part`)), 5000, 'its .part');
  assert.ok(fs.existsSync(path.join(relay.updates, '9.9.9', first)), 'the first package is complete');
  assert.equal(fs.existsSync(path.join(relay.updates, 'manifest.json')), false);

  assert.equal((await get(relay, '/updates/v1/windows/x86_64/2.4.0')).status, 204);
  const r = await get(relay, `/updates/v1/files/9.9.9/${first}`);
  assert.equal(r.status, 404);
  assert.equal(r.json.code, 'E_NOTFOUND');
  assert.equal((await get(relay, `/updates/v1/files/9.9.9/${second}.part`)).status, 404);
  assert.equal((await health(relay)).updates, null);
  await delay(400);
  assert.deepEqual(updatesOf(pc.msgs), []);

  feed.release(second);
  await waitFor(() => updatesOf(pc.msgs).length > 0, 20_000, 'the push');
  assert.deepEqual(updatesOf(pc.msgs), [{ t: 'update', version: '9.9.9' }]);
  assert.equal((await health(relay)).updates, '9.9.9');
  assert.equal((await get(relay, '/updates/v1/windows/x86_64/2.4.0')).status, 200);
  const whole = await get(relay, `/updates/v1/files/9.9.9/${second}`);
  assert.ok(whole.buf.equals(rel.files['darwin-aarch64'].buf));
});

test('7 push: every control socket gets {t:update} when a version is ready, a new one right after hello; never legacy or data sockets', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const first = rel.files['windows-x86_64'].name;
  feed.stall(first);
  const relay = await startRelay({ feed });
  const a = await agent(relay, ID_A);
  const legacy = await agent(relay, null, '198.51.100.4');
  assert.equal(legacy.hello.machine, null);

  // A phone on /ws?m=A makes the relay ask A for a data socket; the stand-in opens it and the two are spliced.
  const phone = new WebSocket(`${relay.url}/ws?m=${ID_A}`, { headers: { 'X-Forwarded-For': '198.51.100.40' } });
  phone.on('error', () => {});
  cleanups.push(() => phone.terminate());
  const phoneGot = [];
  phone.on('message', (d) => phoneGot.push(String(d)));
  await new Promise((resolve, reject) => { phone.once('open', resolve); phone.once('error', reject); });
  const open = await waitFor(() => a.msgs.find((x) => x.t === 'open'), 5000, 'the open');
  const data = new WebSocket(`${relay.url}/agent/data?id=${encodeURIComponent(open.id)}&m=${ID_A}`, { headers: { Authorization: KEY_AUTH, 'X-Forwarded-For': '198.51.100.3' } });
  data.on('error', () => {});
  cleanups.push(() => data.terminate());
  const dataGot = [];
  data.on('message', (d) => dataGot.push(String(d)));
  await new Promise((resolve, reject) => { data.once('open', resolve); data.once('error', reject); });
  phone.send('hi');
  await waitFor(() => dataGot.includes('hi'), 5000, 'the splice');

  feed.release(first);
  await waitFor(() => updatesOf(a.msgs).length > 0, 20_000, `the push\n${relay.out()}`);
  assert.deepEqual(updatesOf(a.msgs), [{ t: 'update', version: '9.9.9' }]);
  await delay(400);
  assert.deepEqual(updatesOf(legacy.msgs), [], 'the legacy slot never gets it');
  assert.deepEqual(dataGot, ['hi'], 'nothing from the relay on a data socket');
  assert.deepEqual(phoneGot, []);

  // A PC that connects later: hello first, then the update.
  const b = await agent(relay, ID_B, '198.51.100.5');
  await waitFor(() => b.msgs.length >= 2, 5000, 'the update after hello');
  assert.equal(b.msgs[0].t, 'hello');
  assert.deepEqual(b.msgs[1], { t: 'update', version: '9.9.9' });
  // A again (replaced) gets it again; a legacy PC still does not.
  const a2 = await agent(relay, ID_A);
  await waitFor(() => a2.msgs.length >= 2, 5000, 'the update after hello');
  assert.deepEqual(a2.msgs.slice(0, 2).map((x) => x.t), ['hello', 'update']);
  const legacy2 = await agent(relay, null, '198.51.100.4');
  await delay(400);
  assert.deepEqual(updatesOf(legacy2.msgs), []);
  assert.equal(updatesOf(a.msgs).length, 1, 'one push per version');
});

test('8 caps: UPDATES_MAX_MB, a cut package, no Content-Length, 6 redirects, a redirect to http: never mirrored', STEP, async () => {
  const feed = await feedServer();
  const relay = await startRelay({ feed, env: { UPDATES_MAX_MB: '1' } });
  const one = { keys: ['windows-x86_64'] };
  const failsWith = async (version, re) => {
    await waitFor(() => re.test(relay.out()), 20_000, `${re}\n${relay.out()}`);
    assert.equal((await health(relay)).updates, null, version);
    assert.equal(fs.existsSync(path.join(relay.updates, 'manifest.json')), false);
    assert.equal(fs.existsSync(path.join(relay.updates, version, NAMES['windows-x86_64'](version))), false, 'no package kept');
  };

  publish(feed, '9.9.1', { ...one, sizes: [2 * MiB] });
  await failsWith('9.9.1', /WARN updates: TermPocket_9\.9\.1_x64-setup\.exe: larger than UPDATES_MAX_MB; trying again in 200 ms/);
  assert.deepEqual(listing(path.join(relay.updates, '9.9.1')), [], 'nothing written for a package that is too large');

  const cut = publish(feed, '9.9.2', { ...one, sizes: [512 * KiB] });
  feed.cut(cut.files['windows-x86_64'].name);
  await failsWith('9.9.2', /WARN updates: TermPocket_9\.9\.2_x64-setup\.exe: download incomplete/);

  const chunked = publish(feed, '9.9.3', { ...one, sizes: [128 * KiB] });
  feed.noLength(chunked.files['windows-x86_64'].name);
  await failsWith('9.9.3', /WARN updates: TermPocket_9\.9\.3_x64-setup\.exe: no Content-Length/);

  publish(feed, '9.9.4', { ...one, sizes: [128 * KiB], route: (n) => `/r/6/${encodeURIComponent(n)}` });
  await failsWith('9.9.4', /WARN updates: TermPocket_9\.9\.4_x64-setup\.exe: too many redirects/);
  assert.ok(feed.hits.includes('/r/2/TermPocket_9.9.4_x64-setup.exe') && !feed.hits.includes('/files/TermPocket_9.9.4_x64-setup.exe'));

  publish(feed, '9.9.5', { ...one, sizes: [128 * KiB], route: (n) => `/away/${encodeURIComponent(n)}` });
  await failsWith('9.9.5', /WARN updates: TermPocket_9\.9\.5_x64-setup\.exe: refused a redirect to http:\/\/pc\.example\.com \(https only\)/);

  // A bad feed keeps the relay as it is, too.
  feed.set({ version: 'nope', platforms: {} });
  await waitFor(() => /WARN updates: feed: bad version/.test(relay.out()), 20_000, 'the feed WARN');

  // 5 redirects are followed; the folders of the failed versions are gone.
  const ok = publish(feed, '9.9.6', { ...one, sizes: [128 * KiB], route: (n) => `/r/5/${encodeURIComponent(n)}` });
  await mirrored(relay, '9.9.6');
  assert.deepEqual(listing(relay.updates).filter((e) => !e.endsWith('.sizes.json')),
    ['9.9.6/', `9.9.6/${ok.files['windows-x86_64'].name}`, 'manifest.json']);
  // A platform the feed does not have is 204.
  assert.equal((await get(relay, '/updates/v1/darwin/aarch64/2.4.0')).status, 204);
  assert.equal((await get(relay, '/updates/v1/windows/x86_64/2.4.0')).json.version, '9.9.6');
});

test('9 newer only: an older feed keeps the mirror (one WARN); a newer one is mirrored, pushed, and the old folder goes', STEP, async () => {
  const feed = await feedServer();
  publish(feed, '9.9.9', { sizes: [64 * KiB, 64 * KiB, 64 * KiB] });
  const relay = await startRelay({ feed });
  const pc = await agent(relay, ID_A);
  await mirrored(relay, '9.9.9');
  await waitFor(() => updatesOf(pc.msgs).length === 1, 5000, 'the first push');

  publish(feed, '9.9.8', { sizes: [64 * KiB, 64 * KiB, 64 * KiB] });
  const older = /WARN updates: the feed has 9\.9\.8, older than the mirrored 9\.9\.9: keeping 9\.9\.9 \(remove .+updates to follow the feed back\)/;
  await waitFor(() => older.test(relay.out()), 20_000, 'the older-feed WARN');
  await delay(800); // a few more polls
  assert.equal(count(relay.out(), older), 1, 'once per feed version');
  assert.equal((await health(relay)).updates, '9.9.9');
  assert.equal(fs.existsSync(path.join(relay.updates, '9.9.8')), false, 'nothing downloaded');
  assert.equal(feed.hits.some((h) => h.includes('9.9.8_')), false);

  const next = publish(feed, '9.10.0', { sizes: [64 * KiB, 64 * KiB, 64 * KiB] });
  await waitFor(() => updatesOf(pc.msgs).length === 2, 20_000, `the second push\n${relay.out()}`);
  assert.deepEqual(updatesOf(pc.msgs), [{ t: 'update', version: '9.9.9' }, { t: 'update', version: '9.10.0' }]);
  assert.equal((await health(relay)).updates, '9.10.0');
  await waitFor(() => !fs.existsSync(path.join(relay.updates, '9.9.9')), 5000, 'the 9.9.9 folder to go');
  const r = await get(relay, '/updates/v1/darwin/x86_64/9.9.9');
  assert.equal(r.status, 200);
  assert.equal(r.json.version, '9.10.0');
  assert.equal(r.json.signature, next.files['darwin-x86_64'].signature);
  assert.equal((await get(relay, `/updates/v1/files/9.9.9/${NAMES['darwin-x86_64']('9.9.9')}`)).status, 404, 'the old version is not served');
});

test('10 restart: a stopped download leaves no .part and the complete version is served at once; a damaged one is dropped', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const r1 = await startRelay({ feed });
  await mirrored(r1, '9.9.9');
  const next = publish(feed, '9.9.10');
  const stalled = next.files['windows-x86_64'].name;
  feed.stall(stalled);
  const part = path.join(r1.updates, '9.9.10', `${stalled}.part`);
  await waitFor(() => fs.existsSync(part), 20_000, `the .part of 9.9.10\n${r1.out()}`);
  await r1.stop();

  // No poll for 10 minutes: what is served comes from disk.
  const r2 = await startRelay({ feed, data: r1.data, env: { UPDATES_TEST_POLL_MS: '600000' } });
  assert.equal(fs.existsSync(part), false, '.part removed');
  assert.equal(fs.existsSync(path.join(r2.updates, '9.9.10')), false, 'the unfinished version folder removed');
  assert.equal((await health(r2)).updates, '9.9.9');
  assert.match(r2.out(), /INFO updates: serving 9\.9\.9 \(mirrored before\)/);
  const r = await get(r2, '/updates/v1/windows/x86_64/2.4.0');
  assert.equal(r.status, 200);
  assert.equal(r.json.version, '9.9.9');
  const pkg = await get(r2, new URL(r.json.url).pathname);
  assert.ok(pkg.buf.equals(rel.files['windows-x86_64'].buf));
  const pc = await agent(r2, ID_A);
  await waitFor(() => pc.msgs.length >= 2, 5000, 'the update after hello');
  assert.deepEqual(pc.msgs[1], { t: 'update', version: '9.9.9' });
  await r2.stop();

  // A package that changed on disk: the mirror is dropped at start (and downloaded again at the next poll).
  const mac = path.join(r1.updates, '9.9.9', rel.files['darwin-x86_64'].name);
  fs.truncateSync(mac, 10);
  const r3 = await startRelay({ feed, data: r1.data, env: { UPDATES_TEST_POLL_MS: '600000' } });
  assert.equal((await health(r3)).updates, null);
  assert.match(r3.out(), /WARN updates: TermPocket_9\.9\.9_x64\.app\.tar\.gz is missing or changed; it is downloaded again/);
  assert.equal(fs.existsSync(path.join(r3.updates, 'manifest.json')), false);
  assert.equal((await get(r3, '/updates/v1/windows/x86_64/2.4.0')).status, 204);
  await r3.stop();

  // A damaged manifest is removed.
  fs.writeFileSync(path.join(r1.updates, 'manifest.json'), '{"v":1,"version":"9.9.9","platforms":{"windows-x86_64":{"file":"../x"}}}');
  const r4 = await startRelay({ feed, data: r1.data, env: { UPDATES_TEST_POLL_MS: '600000' } });
  assert.equal((await health(r4)).updates, null);
  assert.match(r4.out(), /WARN updates: manifest\.json is not valid/);
  assert.equal(fs.existsSync(path.join(r4.updates, 'manifest.json')), false);
});

test('11 off: UPDATES=0, RELAY_DATA inside WEB_ROOT or a feed that is not https: no route, no /healthz field, no poll', STEP, async () => {
  const feed = await feedServer();
  publish(feed, '9.9.9');
  const web = tmpDir('tp-relay-upd-webdata-');
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>t</title>');
  const off = await startRelay({ feed, env: { UPDATES: '0' } });
  const inWeb = await startRelay({ feed, web, data: path.join(web, 'data') });
  const plain = await startRelay({ feed, env: { UPDATES_TEST_POLL_MS: '' } }); // http:// is allowed in test mode only
  assert.match(off.out(), /INFO updates: off \(UPDATES=0\)/);
  assert.match(inWeb.out(), /INFO updates: off \(RELAY_DATA is memory-only\)/);
  assert.match(plain.out(), /WARN updates: off \(UPDATES_FEED must be an https URL\)/);
  assert.deepEqual(await health(off), { ok: true, relay: '1.5.0', multi: true, pcOnline: false, sync: 1 });
  assert.deepEqual(await health(inWeb), { ok: true, relay: '1.5.0', multi: true, pcOnline: false, sync: 0 });
  for (const relay of [off, inWeb, plain]) {
    for (const p of ['/updates/v1/windows/x86_64/2.4.0', '/updates/v1/files/9.9.9/TermPocket_9.9.9_x64-setup.exe']) {
      const r = await get(relay, p);
      assert.equal(r.status, 404, p);
      assert.equal(r.buf.toString(), 'not found', 'the plain 404 of relay 1.5.0');
    }
    assert.equal('updates' in (await health(relay)), false);
    assert.equal('updates' in (await health(relay, `?m=${ID_A}`)), false);
    const pc = await agent(relay, ID_A);
    await delay(100);
    assert.deepEqual(pc.msgs.map((x) => x.t), ['hello']);
  }
  await delay(600);
  assert.equal(feed.hits.length, 0, 'the feed is never read');
  for (const relay of [off, inWeb, plain]) assert.equal(fs.existsSync(relay.updates), false, 'no updates folder');
});

test('12 forwarded host: X-Forwarded-Host from the proxy (first value), else Host; a bad host is 400 E_HOST', STEP, async () => {
  const feed = await feedServer();
  const rel = publish(feed, '9.9.9');
  const relay = await startRelay({ feed });
  await mirrored(relay, '9.9.9');
  const p = '/updates/v1/windows/x86_64/2.4.0';
  const tail = `/updates/v1/files/9.9.9/${rel.files['windows-x86_64'].name}`;
  const urlWith = async (headers) => {
    const r = await get(relay, p, { headers });
    assert.equal(r.status, 200, `${JSON.stringify(headers)}: ${r.buf}`);
    return r.json.url;
  };
  assert.equal(await urlWith({ 'X-Forwarded-Host': 'pc.example.com, other.example' }), `https://pc.example.com${tail}`);
  assert.equal(await urlWith({ 'X-Forwarded-Host': ' pc.example.com:8443 ' }), `https://pc.example.com:8443${tail}`);
  assert.equal(await urlWith({ 'X-Forwarded-Host': '' }), `https://127.0.0.1:${relay.port}${tail}`);
  assert.equal(await urlWith({ Host: 'pc.example.com' }), `https://pc.example.com${tail}`);
  assert.equal(await urlWith({ Host: '[::1]:5000' }), `https://[::1]:5000${tail}`);
  for (const headers of [{ 'X-Forwarded-Host': 'evil/x' }, { 'X-Forwarded-Host': 'pc.example.com@evil.example' }, { 'X-Forwarded-Host': 'a b' },
    { Host: 'evil.example:99999999' }]) {
    const r = await get(relay, p, { headers });
    assert.equal(r.status, 400, JSON.stringify(headers));
    assert.deepEqual(r.json, { ok: false, code: 'E_HOST', e: 'bad request: host' });
  }
  // A 204 needs no host.
  assert.equal((await get(relay, '/updates/v1/windows/x86_64/9.9.9', { headers: { 'X-Forwarded-Host': 'evil/x' } })).status, 204);
});
