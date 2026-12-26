// Relay 1.3 (relay/sync.js + the hooks in relay/server.js): the vault of /sync/v1 (PROTOCOL.md §10.16):
// mutable refs changed by compare-and-set, pin sets, retention of what kept ref versions list, the vault's
// share of the quota, the {t:"vault"} push, the ETag of GET /vault, reset, and Upload/Get clients of relay
// 1.2 unaffected. Spawns the REAL relay like relay-sync.test.mjs: a temp RELAY_DATA, an explicit free PORT,
// SYNC_QUOTA_MB=2, SYNC_SWEEP_MS=200 (a developer's relay/.env must not leak in), raw HTTP requests and
// stand-in agents written with `ws`. The relay never sees plaintext, so bodies and objects are random bytes.
// Run: node --test test/relay-vault.test.mjs
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import path from 'node:path';
import fs from 'node:fs';
import os from 'node:os';
import crypto from 'node:crypto';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import WebSocket from 'ws';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RELAY_DIR = path.resolve(HERE, '..', '..', 'relay');
const SKIP = fs.existsSync(path.join(RELAY_DIR, 'node_modules', 'ws')) ? false : 'run npm ci in relay/';
const KEY = crypto.randomBytes(32).toString('base64url');
const KEY_AUTH = `Bearer ${KEY}`;
const MiB = 1024 * 1024;
const DAY = 86_400_000;
const ID_A = '01VAULTRELAY000000000000A';
const ID_B = '01VAULTRELAY000000000000B';
const ID_X = '01VAULTRELAY000000000000X';

const cleanups = [];
after(async () => {
  for (const c of cleanups.reverse()) {
    try {
      await c();
    } catch {
      /* best effort */
    }
  }
});

const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const tmpDir = (prefix) => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  cleanups.push(() => fs.rmSync(d, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 }));
  return d;
};
const freePort = () => new Promise((resolve) => {
  const s = http.createServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)); });
});
async function waitFor(fn, ms = 8000, what = 'condition', every = 25) {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(every);
  }
}

/** Spawns relay/server.js; {url, port, data, sync, out(), exited, stop()}. */
async function startRelay({ data, env = {} } = {}) {
  const p = await freePort();
  const dataDir = data ?? path.join(tmpDir('tp-relay-vault-'), 'data');
  const webRoot = tmpDir('tp-relay-vault-web-');
  fs.writeFileSync(path.join(webRoot, 'index.html'), '<!doctype html><title>t</title>');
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
      SYNC_SWEEP_MS: '200',
      SYNC_MAX_DEVICES: '',
      VAULT_QUOTA_MB: '',
      UPDATES: '0',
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
    sync: path.join(dataDir, 'sync'),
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
    return /sync: (ready|off)/.test(out);
  }, 10_000, `the relay to start\n${out}`);
  return relay;
}

/**
 * One HTTP request on its own connection (see relay-sync.test.mjs): `json` → a JSON body, `body` → raw bytes;
 * a refused upload may reset the connection before the answer is read, so a request with a body is sent again
 * (3 times at most). Answered {status, headers, buf, json}.
 */
async function request(relay, method, p, opts = {}) {
  for (let attempt = 1; ; attempt++) {
    try {
      return await requestOnce(relay, method, p, opts);
    } catch (err) {
      const hasBody = opts.body !== undefined || opts.json !== undefined;
      if (!hasBody || (err.code !== 'ECONNRESET' && err.code !== 'EPIPE') || attempt >= 3) throw err;
    }
  }
}

function requestOnce(relay, method, p, { auth, json, body, headers = {}, ip = '198.51.100.1' } = {}) {
  return new Promise((resolve, reject) => {
    const h = { 'X-Forwarded-For': ip, ...headers };
    if (auth) h.Authorization = auth;
    let payload = null;
    if (json !== undefined) {
      payload = Buffer.from(JSON.stringify(json));
      h['Content-Type'] = 'application/json';
    } else if (body !== undefined) {
      payload = Buffer.isBuffer(body) ? body : Buffer.from(body);
    }
    if (payload && h['Content-Length'] === undefined) h['Content-Length'] = payload.length;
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
    if (payload) r.end(payload);
    else r.end();
  });
}

/** Sends only the headers and resolves with the answer {status, headers, json}. */
function headersOnly(relay, method, p, headers) {
  return new Promise((resolve, reject) => {
    const r = http.request({ host: '127.0.0.1', port: relay.port, method, path: p, headers: { 'X-Forwarded-For': '198.51.100.2', ...headers }, agent: false });
    r.on('error', () => {});
    r.on('response', (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => {
        let j = null;
        try {
          j = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        } catch {
          j = null;
        }
        resolve({ status: res.statusCode, headers: res.headers, json: j });
      });
      res.on('error', () => {});
    });
    r.once('error', reject);
    r.flushHeaders();
    cleanups.push(() => r.destroy());
  });
}

const devAuth = (d) => `TP-Sync ${d.id}.${d.secret}`;
const randId = () => crypto.randomBytes(32).toString('hex');
const randTag = () => crypto.randomBytes(16).toString('hex');
const randBody = (n = 48) => crypto.randomBytes(n).toString('base64url');
const objFile = (relay, id) => path.join(relay.sync, 'obj', id.slice(0, 2), id);
const pinFile = (relay, id) => path.join(relay.sync, 'vault', 'pins', id);
const refsDir = (relay) => path.join(relay.sync, 'vault', 'refs');

async function register(relay, machineId, name = machineId.slice(-6), auth = KEY_AUTH, extra = {}) {
  const r = await request(relay, 'POST', '/sync/v1/devices', { auth, json: { machineId, name, ...extra } });
  assert.equal(r.status, 201, JSON.stringify(r.json));
  return { id: r.json.id, secret: r.json.secret, machineId, epoch: r.json.epoch };
}
const put = (relay, dev, id, bytes) => request(relay, 'PUT', `/sync/v1/obj/${id}`, { auth: devAuth(dev), body: bytes, headers: { 'Content-Type': 'application/octet-stream' } });
const usage = async (relay, dev) => (await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(dev) })).json;
const vlist = (relay, dev, headers = {}) => request(relay, 'GET', '/sync/v1/vault', { auth: devAuth(dev), headers });
const vget = (relay, dev, tag, ver) => request(relay, 'GET', `/sync/v1/vault/${tag}${ver === undefined ? '' : `?ver=${ver}`}`, { auth: devAuth(dev) });
const vput = (relay, dev, tag, expect, { body = randBody(), objs = [], pins = [] } = {}) =>
  request(relay, 'PUT', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect, body, objs, pins } });
const vdel = (relay, dev, tag, expect) => request(relay, 'DELETE', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect } });
/** A pin set body: the ids sorted, each followed by "\n". */
const pinBody = (ids) => Buffer.from([...ids].sort().map((id) => `${id}\n`).join(''), 'latin1');
const pinId = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const putPins = (relay, dev, buf, id = pinId(buf)) =>
  request(relay, 'PUT', `/sync/v1/pins/${id}`, { auth: devAuth(dev), body: buf, headers: { 'Content-Type': 'text/plain' } });

/** Bytes of the vault's files on disk (refs, their histories, pin sets). */
function vaultFilesOnDisk(relay) {
  let n = 0;
  for (const dir of [refsDir(relay), path.join(relay.sync, 'vault', 'pins')]) {
    for (const f of fs.readdirSync(dir)) n += fs.statSync(path.join(dir, f)).size;
  }
  return n;
}

/** A stand-in agent's control socket on /agent?m=<id>: {ws, msgs, hello}. */
async function agent(relay, m, ip = '198.51.100.3') {
  const ws = new WebSocket(`${relay.url}/agent?m=${m}`, { headers: { Authorization: KEY_AUTH, 'X-Forwarded-For': ip } });
  ws.on('error', () => {});
  cleanups.push(() => ws.terminate());
  const msgs = [];
  ws.on('message', (d) => msgs.push(JSON.parse(String(d))));
  await new Promise((resolve, reject) => { ws.once('open', resolve); ws.once('error', reject); });
  const hello = await waitFor(() => msgs.find((x) => x.t === 'hello'), 5000, 'the hello');
  return { ws, msgs, hello };
}

test('1 refs: compare-and-set, E_STALE, the newest 10 versions kept, GET ?ver=, DELETE, versions keep growing', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { SYNC_SWEEP_MS: '600000' } });
  const a = await register(relay, ID_A);
  const t = randTag();
  const none = await vget(relay, a, t);
  assert.equal(none.status, 404);
  assert.equal(none.json.code, 'E_NOREF');

  const b1 = randBody();
  const p1 = await vput(relay, a, t, 0, { body: b1 });
  assert.equal(p1.status, 200, JSON.stringify(p1.json));
  const v1 = p1.json.ver;
  assert.ok(Number.isSafeInteger(v1) && v1 > 0, String(v1));
  for (const expect of [0, v1 + 1, v1 - 1]) {
    const stale = await vput(relay, a, t, expect);
    assert.equal(stale.status, 409, String(expect));
    assert.equal(stale.json.code, 'E_STALE');
    assert.equal(stale.json.ver, v1);
  }
  const b2 = randBody(100);
  const p2 = await vput(relay, a, t, v1, { body: b2 });
  assert.equal(p2.status, 200);
  const v2 = p2.json.ver;
  assert.ok(v2 > v1);
  const g = await vget(relay, a, t);
  assert.equal(g.status, 200);
  assert.deepEqual(g.json, { ok: true, tag: t, ver: v2, prev: v1, at: g.json.at, dev: a.id, body: b2, objs: [], pins: [] });
  assert.ok(g.json.at > Date.now() - 60_000 && g.json.at <= Date.now());
  const g1 = await vget(relay, a, t, v1);
  assert.equal(g1.json.body, b1);
  assert.equal(g1.json.prev, 0);
  for (const v of [v2 + 1, 1]) assert.equal((await vget(relay, a, t, v)).status, 404, `ver ${v}`);
  assert.equal((await vget(relay, a, t, 'x')).status, 400);

  // 12 more versions: the current one and the 9 before it are kept.
  const vers = [v1, v2];
  let cur = v2;
  for (let i = 0; i < 12; i++) {
    const r = await vput(relay, a, t, cur);
    assert.equal(r.status, 200);
    assert.ok(r.json.ver > cur);
    cur = r.json.ver;
    vers.push(cur);
  }
  for (const v of vers.slice(0, 4)) assert.equal((await vget(relay, a, t, v)).status, 404, `ver ${v} is no longer kept`);
  for (const v of vers.slice(4)) assert.equal((await vget(relay, a, t, v)).json.ver, v);
  const histLines = fs.readFileSync(path.join(refsDir(relay), `${t}.hist.jsonl`), 'utf8').split('\n').filter(Boolean).length;
  assert.ok(histLines >= 9 && histLines <= 18, `the history is shortened (${histLines} lines)`);

  const list = await vlist(relay, a);
  assert.equal(list.status, 200);
  assert.deepEqual(list.json.refs, [{ tag: t, ver: cur, at: list.json.refs[0].at, dev: a.id, bytes: 48 }]);
  assert.ok(list.json.gen >= cur);

  // DELETE: a stale expect is refused; then the ref and its history are gone.
  const d1 = await vdel(relay, a, t, v1);
  assert.equal(d1.status, 409);
  assert.equal(d1.json.code, 'E_STALE');
  assert.equal(d1.json.ver, cur);
  const d2 = await vdel(relay, a, t, cur);
  assert.equal(d2.status, 200, JSON.stringify(d2.json));
  assert.deepEqual(d2.json, { ok: true });
  assert.equal((await vget(relay, a, t)).status, 404);
  assert.deepEqual(fs.readdirSync(refsDir(relay)).filter((n) => n.startsWith(t)), []);
  assert.deepEqual((await vlist(relay, a)).json.refs, []);
  assert.equal((await vdel(relay, a, t, 0)).status, 200, 'nothing there, as expected');
  const d3 = await vdel(relay, a, t, cur);
  assert.equal(d3.status, 409);
  assert.equal(d3.json.ver, 0);

  // Made again: versions keep growing, the old history did not survive.
  const again = await vput(relay, a, t, 0);
  assert.equal(again.status, 200);
  assert.ok(again.json.ver > cur);
  assert.equal((await vget(relay, a, t, cur)).status, 404);
  // DELETE with ?expect= instead of a body.
  const dq = await request(relay, 'DELETE', `/sync/v1/vault/${t}?expect=${again.json.ver}`, { auth: devAuth(a) });
  assert.equal(dq.status, 200, JSON.stringify(dq.json));
  assert.equal((await request(relay, 'DELETE', `/sync/v1/vault/${t}`, { auth: devAuth(a) })).status, 400, 'expect is required');
});

test('2 objects and pin sets must be on the relay: E_MISSING, the pin set id and format, freshness, limits', { skip: SKIP }, async () => {
  const relay = await startRelay(); // a sweep every 200 ms
  const a = await register(relay, ID_A);
  const t = randTag();
  const [x, y, z] = [randId(), randId(), randId()];
  const missing = await vput(relay, a, t, 0, { objs: [x] });
  assert.equal(missing.status, 409);
  assert.equal(missing.json.code, 'E_MISSING');
  assert.deepEqual(missing.json.missing, [x]);
  for (const id of [x, y]) assert.equal((await put(relay, a, id, crypto.randomBytes(100))).status, 201);

  const set = pinBody([y, z]);
  const sid = pinId(set);
  const noZ = await putPins(relay, a, set);
  assert.equal(noZ.status, 409);
  assert.equal(noZ.json.code, 'E_MISSING');
  assert.deepEqual(noZ.json.missing, [z]);
  assert.equal(noZ.json.count, 1);
  assert.equal(fs.existsSync(pinFile(relay, sid)), false);
  const [lo, hi] = [y, z].sort();
  const bad = [
    [set, randId()], // not its sha256
    [Buffer.from(`${hi}\n${lo}\n`), null], // not sorted
    [Buffer.from(`${lo}\n${lo}\n`), null], // twice
    [Buffer.from(`${lo}\n${hi}`), null], // no last "\n"
    [Buffer.from(`${lo.toUpperCase()}\n`), null],
    [Buffer.from(`${lo}\r\n`.slice(0, 65)), null],
  ];
  for (const [buf, id] of bad) {
    const r = await putPins(relay, a, buf, id ?? pinId(buf));
    assert.equal(r.status, 400, buf.toString());
    assert.equal(r.json.code, 'E_BADREQ');
  }
  const noSet = await vput(relay, a, t, 0, { pins: [sid] });
  assert.equal(noSet.status, 409);
  assert.deepEqual(noSet.json.missing, [sid]);

  assert.equal((await put(relay, a, z, crypto.randomBytes(100))).status, 201);
  const ok = await putPins(relay, a, set);
  assert.equal(ok.status, 200, JSON.stringify(ok.json));
  assert.deepEqual(ok.json, { ok: true, stored: true });
  assert.deepEqual((await putPins(relay, a, set)).json, { ok: true, stored: false });
  assert.ok(fs.readFileSync(pinFile(relay, sid)).equals(set));

  const withBoth = await vput(relay, a, t, 0, { objs: [x, x], pins: [sid] });
  assert.equal(withBoth.status, 200, JSON.stringify(withBoth.json));
  const g = await vget(relay, a, t);
  assert.deepEqual([g.json.objs, g.json.pins], [[x], [sid]], 'duplicates are dropped');
  assert.equal((await vlist(relay, a)).json.refs[0].bytes, 48 + 100, 'bytes: the body and the objects');

  // A pin set proven more than SYNC_TTL_DAYS ago: a ref that keeps it already may go on listing it, any
  // other ref needs it proven again (PUT /pins), which refreshes it.
  const longAgo = new Date(Date.now() - 30.5 * DAY); // past the TTL, inside the sweep's one-day grace
  fs.utimesSync(pinFile(relay, sid), longAgo, longAgo);
  const kept = await vput(relay, a, t, withBoth.json.ver, { pins: [sid] });
  assert.equal(kept.status, 200, JSON.stringify(kept.json));
  const t2 = randTag();
  const stale = await vput(relay, a, t2, 0, { pins: [sid] });
  assert.equal(stale.status, 409);
  assert.deepEqual(stale.json.missing, [sid]);
  assert.deepEqual((await putPins(relay, a, set)).json, { ok: true, stored: false });
  assert.ok(fs.statSync(pinFile(relay, sid)).mtimeMs > Date.now() - 60_000, 'proven again');
  assert.equal((await vput(relay, a, t2, 0, { pins: [sid] })).status, 200);

  // Limits and shapes.
  const big = randBody(65_536);
  assert.equal(big.length, 87_382);
  const t3 = randTag();
  const atMost = await vput(relay, a, t3, 0, { body: big });
  assert.equal(atMost.status, 200, 'a body of 64 KiB');
  assert.equal((await vget(relay, a, t3)).json.body, big);
  const tooBig = await vput(relay, a, t3, atMost.json.ver, { body: randBody(65_537) });
  assert.equal(tooBig.status, 413);
  assert.equal(tooBig.json.code, 'E_TOOBIG');
  const ids = (n) => Array.from({ length: n }, randId);
  for (const [what, json] of [
    ['bad body', { expect: 0, body: 'not base64url!' }],
    ['empty body', { expect: 0, body: '' }],
    ['one char', { expect: 0, body: 'A' }],
    ['no expect', { body: randBody() }],
    ['negative expect', { expect: -1, body: randBody() }],
    ['text expect', { expect: '0', body: randBody() }],
    ['257 objs', { expect: 0, body: randBody(), objs: ids(257) }],
    ['17 pins', { expect: 0, body: randBody(), pins: ids(17) }],
    ['bad id', { expect: 0, body: randBody(), objs: ['x'] }],
    ['objs not a list', { expect: 0, body: randBody(), objs: x }],
  ]) {
    const r = await request(relay, 'PUT', `/sync/v1/vault/${randTag()}`, { auth: devAuth(a), json });
    assert.equal(r.status, 400, what);
    assert.equal(r.json.code, 'E_BADREQ', what);
  }
  const upper = await vget(relay, a, t.toUpperCase());
  assert.equal(upper.status, 400);
  // Pin set bodies: over 65,536 ids is refused from the headers; a length that is not whole lines too.
  const huge = await headersOnly(relay, 'PUT', `/sync/v1/pins/${randId()}`, { Authorization: devAuth(a), 'Content-Length': String(65 * 65_537) });
  assert.equal(huge.status, 413);
  assert.equal(huge.json.code, 'E_TOOBIG');
  const odd = await headersOnly(relay, 'PUT', `/sync/v1/pins/${randId()}`, { Authorization: devAuth(a), 'Content-Length': '64' });
  assert.equal(odd.status, 400);
});

test('3 sweep: what kept versions list stays (directly or through a pin set); unkept old objects and pin sets go', { skip: SKIP }, async () => {
  const relay = await startRelay(); // a sweep every 200 ms, TTL 30 days
  const a = await register(relay, ID_A);
  const ids = { direct: randId(), viaPin: randId(), loose: randId(), oldVer: randId(), unkeptPin: randId() };
  for (const id of Object.values(ids)) assert.equal((await put(relay, a, id, crypto.randomBytes(1000))).status, 201);
  const keepSet = pinBody([ids.viaPin]);
  const dropSet = pinBody([ids.unkeptPin]);
  const [keepId, dropId] = [pinId(keepSet), pinId(dropSet)];
  assert.equal((await putPins(relay, a, keepSet)).status, 200);
  assert.equal((await putPins(relay, a, dropSet)).status, 200);

  // Version 1 keeps oldVer; versions 2 to 10 keep direct and the pin set.
  const t = randTag();
  let cur = (await vput(relay, a, t, 0, { objs: [ids.oldVer] })).json.ver;
  for (let i = 0; i < 9; i++) {
    const r = await vput(relay, a, t, cur, { objs: [ids.direct], pins: [keepId] });
    assert.equal(r.status, 200, JSON.stringify(r.json));
    cur = r.json.ver;
  }
  // Everything was last used 40 days ago now, the pin sets too.
  const longAgo = new Date(Date.now() - 40 * DAY);
  for (const id of Object.values(ids)) fs.utimesSync(objFile(relay, id), longAgo, longAgo);
  for (const id of [keepId, dropId]) fs.utimesSync(pinFile(relay, id), longAgo, longAgo);
  await waitFor(() => !fs.existsSync(objFile(relay, ids.loose)) && !fs.existsSync(objFile(relay, ids.unkeptPin)) && !fs.existsSync(pinFile(relay, dropId)), 8000, 'the sweep');
  await delay(500); // a few more sweeps
  assert.ok(fs.existsSync(objFile(relay, ids.direct)), 'listed by the current version');
  assert.ok(fs.existsSync(objFile(relay, ids.viaPin)), 'listed by a kept pin set');
  assert.ok(fs.existsSync(objFile(relay, ids.oldVer)), 'listed by the oldest of the 10 kept versions');
  assert.ok(fs.existsSync(pinFile(relay, keepId)), 'a pin set that a kept version lists');

  // An 11th version: version 1 is no longer kept, so its object goes.
  const r11 = await vput(relay, a, t, cur, { objs: [ids.direct], pins: [keepId] });
  assert.equal(r11.status, 200, JSON.stringify(r11.json));
  await waitFor(() => !fs.existsSync(objFile(relay, ids.oldVer)), 8000, 'the object of a version no longer kept');
  assert.ok(fs.existsSync(objFile(relay, ids.viaPin)));
  assert.ok(fs.existsSync(pinFile(relay, keepId)));
  assert.equal((await vget(relay, a, t)).status, 200);

  // The vault's share as the sweep counts it: the objects it keeps plus its own files.
  await waitFor(async () => {
    const u = await usage(relay, a);
    return u.vault.used === 2000 + vaultFilesOnDisk(relay) && u.vault.refs === 1;
  }, 5000, 'the vault to be counted');
  // A removed ref keeps nothing: its objects go at the next sweep.
  assert.equal((await vdel(relay, a, t, r11.json.ver)).status, 200);
  await waitFor(() => !fs.existsSync(objFile(relay, ids.viaPin)) && !fs.existsSync(pinFile(relay, keepId)), 8000, 'the objects of the removed ref');
});

test('4 the vault share: VAULT_QUOTA_MB caps what refs keep (507 vault:true), within SYNC_QUOTA_MB', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { VAULT_QUOTA_MB: '1', SYNC_SWEEP_MS: '600000' } }); // SYNC_QUOTA_MB=2
  const a = await register(relay, ID_A);
  const [o1, o2] = [randId(), randId()];
  assert.equal((await put(relay, a, o1, crypto.randomBytes(700_000))).status, 201);
  assert.equal((await put(relay, a, o2, crypto.randomBytes(400_000))).status, 201);
  const r1 = await vput(relay, a, randTag(), 0, { objs: [o1] });
  assert.equal(r1.status, 200);
  const t2 = randTag();
  const full = await vput(relay, a, t2, 0, { objs: [o2] });
  assert.equal(full.status, 507, JSON.stringify(full.json));
  assert.equal(full.json.code, 'E_FULL');
  assert.equal(full.json.vault, true);
  assert.equal(full.json.quota, MiB);
  assert.ok(full.json.used >= 700_000 && full.json.used < MiB, String(full.json.used));
  // A small ref still fits; Upload/Get is not affected by the vault's share.
  assert.equal((await vput(relay, a, randTag(), 0)).status, 200);
  assert.equal((await put(relay, a, randId(), crypto.randomBytes(100_000))).status, 201);
  const u = await usage(relay, a);
  assert.equal(u.vault.quota, MiB);
  assert.equal(u.vault.refs, 2);
  assert.ok(u.vault.used >= 700_000 && u.vault.used < MiB);
  // A pin set that would not fit is refused from its headers.
  const pins = await headersOnly(relay, 'PUT', `/sync/v1/pins/${randId()}`, { Authorization: devAuth(a), 'Content-Length': String(65 * 6000) });
  assert.equal(pins.status, 507);
  assert.equal(pins.json.vault, true);
  // Removing the big ref makes room once the vault is counted again (the refusal asks for that).
  assert.equal((await vdel(relay, a, (await vlist(relay, a)).json.refs.find((r) => r.bytes > 700_000).tag, r1.json.ver)).status, 200);
  await waitFor(async () => (await vput(relay, a, t2, 0, { objs: [o2] })).status === 200, 8000, 'room in the vault', 200);

  // The share never exceeds the store's quota.
  const share = await startRelay({ env: { VAULT_QUOTA_MB: '5' } });
  const s = await register(share, ID_A);
  assert.equal((await usage(share, s)).vault.quota, 2 * MiB);
  assert.match(share.out(), /WARN sync: VAULT_QUOTA_MB is a share of SYNC_QUOTA_MB; using 2/);
  const plain = await startRelay();
  assert.equal((await usage(plain, await register(plain, ID_A))).vault.quota, 2 * MiB, 'the default 256 MB, cut to SYNC_QUOTA_MB');
  assert.doesNotMatch(plain.out(), /VAULT_QUOTA_MB/);
});

test('5 GET /vault: ETag and 304, machines; {t:"vault"} pushed to the other PCs once per tag; hello.sync.vault', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { SYNC_SWEEP_MS: '600000' } });
  const pcA = await agent(relay, ID_A);
  const pcB = await agent(relay, ID_B);
  const a = await register(relay, ID_A);
  const b = await register(relay, ID_B);
  const l0 = await vlist(relay, b);
  assert.equal(l0.status, 200);
  const gen0 = l0.json.gen;
  assert.ok(Number.isSafeInteger(gen0));
  assert.equal(l0.headers.etag, `"${gen0}"`);
  assert.equal(l0.headers['cache-control'], 'no-store');
  assert.equal(l0.json.epoch, a.epoch);
  assert.deepEqual(l0.json.refs, []);
  assert.equal(pcA.hello.sync.api, 1);
  assert.equal(pcA.hello.sync.vault, gen0);
  const machines = [...l0.json.machines].sort((p, q) => (p.machineId < q.machineId ? -1 : 1));
  assert.deepEqual(machines.map((m) => [m.machineId, m.online]), [[ID_A, true], [ID_B, true]]);
  // The relay's clock and this process's may differ by a few ms (Windows): 1 s of slack.
  assert.ok(machines.every((m) => Number.isSafeInteger(m.lastSeen) && m.lastSeen <= Date.now() + 1000));
  for (const inm of [`"${gen0}"`, `W/"${gen0}"`, `"1", "${gen0}"`, '*']) {
    const r = await vlist(relay, b, { 'If-None-Match': inm });
    assert.equal(r.status, 304, inm);
    assert.equal(r.buf.length, 0);
    assert.equal(r.headers.etag, `"${gen0}"`);
  }
  assert.equal((await vlist(relay, b, { 'If-None-Match': `"${gen0 - 1}"` })).status, 200);

  // B writes t1 twice and t2 once: A hears one push per tag (the newest version), B none.
  const [t1, t2] = [randTag(), randTag()];
  const began = Date.now();
  const v1 = (await vput(relay, b, t1, 0)).json.ver;
  const v2 = (await vput(relay, b, t1, v1)).json.ver;
  const w1 = (await vput(relay, b, t2, 0)).json.ver;
  const quick = Date.now() - began < 700; // all three inside one push window (1 s)
  await waitFor(() => pcA.msgs.some((m) => m.t === 'vault' && m.tag === t1 && m.ver === v2), 5000, 'the vault pushes');
  await waitFor(() => pcA.msgs.some((m) => m.t === 'vault' && m.tag === t2), 5000, 'the vault push of t2');
  await delay(1500);
  const pushes = pcA.msgs.filter((m) => m.t === 'vault');
  if (quick) assert.equal(pushes.length, 2, JSON.stringify(pushes));
  assert.deepEqual(pushes.filter((p) => p.tag === t1).at(-1), { t: 'vault', tag: t1, ver: v2, dev: b.id });
  assert.deepEqual(pushes.filter((p) => p.tag === t2), [{ t: 'vault', tag: t2, ver: w1, dev: b.id }]);
  assert.deepEqual(pcB.msgs.filter((m) => m.t === 'vault'), [], 'never to the author');
  const l1 = await vlist(relay, b, { 'If-None-Match': `"${gen0}"` });
  assert.equal(l1.status, 200);
  assert.ok(l1.json.gen > gen0 && l1.json.gen >= v2 && l1.json.gen >= w1);
  assert.deepEqual(l1.json.refs.map((r) => r.tag), [t1, t2].sort());
  assert.deepEqual(l1.json.refs.find((r) => r.tag === t1), { tag: t1, ver: v2, at: l1.json.refs.find((r) => r.tag === t1).at, dev: b.id, bytes: 48 });
  const again = await agent(relay, ID_X);
  assert.equal(again.hello.sync.vault, l1.json.gen);

  // A removes t2: B and X hear ver 0, A does not.
  assert.equal((await vdel(relay, a, t2, w1)).status, 200);
  const gone = await waitFor(() => pcB.msgs.find((m) => m.t === 'vault' && m.tag === t2), 5000, 'the push of the removal');
  assert.deepEqual(gone, { t: 'vault', tag: t2, ver: 0, dev: a.id });
  await waitFor(() => again.msgs.some((m) => m.t === 'vault' && m.tag === t2 && m.ver === 0), 5000, 'the push to X');
  assert.equal(pcA.msgs.filter((m) => m.t === 'vault' && m.ver === 0).length, 0);
  assert.ok((await vlist(relay, b)).json.gen > l1.json.gen);

  // A PC that goes offline is listed offline with its last time; a browser is no computer.
  pcA.ws.close();
  const offline = await waitFor(async () => (await vlist(relay, b)).json.machines.find((m) => m.machineId === ID_A && !m.online), 5000, 'A offline');
  assert.ok(offline.lastSeen > Date.now() - 60_000 && offline.lastSeen <= Date.now());
  const web = await register(relay, 'web_00000000000000000001', 'Browser', devAuth(b), { kind: 'browser' });
  const devs = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(b) })).json.devices;
  assert.equal(devs.find((d) => d.id === web.id).kind, 'browser');
  assert.equal(devs.find((d) => d.id === b.id).kind, 'computer');
  assert.deepEqual((await vlist(relay, b)).json.machines.map((m) => m.machineId).sort(), [ID_A, ID_B]);
  const badKind = await request(relay, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: ID_X, name: 'X', kind: 'phone' } });
  assert.equal(badKind.status, 400);
  // Registered again without a kind: it stays a browser.
  await register(relay, 'web_00000000000000000001', 'Browser', devAuth(b));
  assert.equal((await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(b) })).json.devices.find((d) => d.id === web.id).kind, 'browser');
});

test('6 reset empties the vault; a restarted relay keeps refs and histories; Upload/Get clients of 1.2 unaffected', { skip: SKIP }, async () => {
  const data = path.join(tmpDir('tp-relay-vault-restart-'), 'data');
  const r1 = await startRelay({ data, env: { SYNC_SWEEP_MS: '600000' } });
  const a = await register(r1, ID_A); // no kind: a computer, as every device of relay 1.2
  assert.equal((await request(r1, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json.devices[0].kind, 'computer');
  // A 1.2 client: objects, records, acks and usage as before.
  const tag = randTag();
  const id = randId();
  assert.equal((await put(r1, a, id, crypto.randomBytes(500))).status, 201);
  const posted = await request(r1, 'POST', '/sync/v1/log', { auth: devAuth(a), json: { records: [{ dseq: 1, tags: [tag], objs: [id], body: randBody() }] } });
  assert.equal(posted.status, 200, JSON.stringify(posted.json));
  const log = await request(r1, 'GET', `/sync/v1/log?tag=${tag}&since=0`, { auth: devAuth(a) });
  assert.equal(log.json.records.length, 1);
  assert.equal((await request(r1, 'POST', '/sync/v1/ack', { auth: devAuth(a), json: { acks: [{ tag, seq: posted.json.seqs[0] }] } })).status, 200);
  const health = JSON.parse((await request(r1, 'GET', '/healthz')).buf.toString());
  assert.deepEqual([health.relay, health.sync], ['1.5.0', 1]);

  const t = randTag();
  const b1 = randBody();
  const v1 = (await vput(r1, a, t, 0, { body: b1, objs: [id] })).json.ver;
  const set = pinBody([id]);
  assert.equal((await putPins(r1, a, set)).status, 200);
  const gen1 = (await vlist(r1, a)).json.gen;
  await r1.stop();

  const r2 = await startRelay({ data, env: { SYNC_SWEEP_MS: '600000' } });
  const g = await vget(r2, a, t);
  assert.deepEqual([g.json.ver, g.json.body, g.json.objs], [v1, b1, [id]]);
  const l = await vlist(r2, a);
  assert.ok(l.json.gen >= gen1);
  assert.deepEqual(l.json.refs.map((r) => [r.tag, r.ver]), [[t, v1]]);
  const v2 = (await vput(r2, a, t, v1, { pins: [pinId(set)] })).json.ver;
  assert.ok(v2 > v1);
  assert.equal((await vget(r2, a, t, v1)).json.body, b1, 'the version before is kept');
  assert.equal((await request(r2, 'GET', `/sync/v1/log?tag=${tag}&since=0`, { auth: devAuth(a) })).json.records.length, 1);

  const u = await usage(r2, a);
  const reset = await request(r2, 'POST', '/sync/v1/reset', { auth: devAuth(a), json: { epoch: u.epoch } });
  assert.equal(reset.status, 200);
  const none = await vget(r2, a, t);
  assert.equal(none.status, 404);
  assert.equal(none.json.code, 'E_NOREF');
  const l2 = await vlist(r2, a);
  assert.deepEqual(l2.json.refs, []);
  assert.equal(l2.json.epoch, reset.json.epoch);
  assert.ok(l2.json.gen > l.json.gen);
  assert.deepEqual(fs.readdirSync(refsDir(r2)), []);
  assert.equal(fs.existsSync(pinFile(r2, pinId(set))), false);
  assert.equal((await usage(r2, a)).vault.used, 0);
  const fresh = await vput(r2, a, t, 0);
  assert.equal(fresh.status, 200);
  assert.ok(fresh.json.ver > v2);
  const pc = await agent(r2, ID_X);
  assert.equal(pc.hello.sync.api, 1);
  assert.equal(pc.hello.sync.epoch, reset.json.epoch);
  assert.ok(pc.hello.sync.vault >= fresh.json.ver);
});

test('7 E_TOOMANY at 256 refs per device; routes: the relay key, 400, 404 and 405', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay({ env: { SYNC_SWEEP_MS: '600000' } });
  const a = await register(relay, ID_A);
  const b = await register(relay, ID_B);
  const mine = [];
  for (let i = 0; i < 256; i++) {
    const t = randTag();
    const r = await vput(relay, a, t, 0);
    assert.equal(r.status, 200, `ref ${i}: ${JSON.stringify(r.json)}`);
    mine.push([t, r.json.ver]);
  }
  const over = await vput(relay, a, randTag(), 0);
  assert.equal(over.status, 409);
  assert.equal(over.json.code, 'E_TOOMANY');
  // Its refs can still change; another device may make refs; a removed ref makes room.
  assert.equal((await vput(relay, a, mine[0][0], mine[0][1])).status, 200);
  assert.equal((await vput(relay, b, randTag(), 0)).status, 200);
  assert.equal((await vdel(relay, a, mine[1][0], mine[1][1])).status, 200);
  assert.equal((await vput(relay, a, randTag(), 0)).status, 200);
  assert.equal((await vlist(relay, b)).json.refs.length, 257);

  const tag = randTag();
  const id = randId();
  const keyed = await request(relay, 'GET', '/sync/v1/vault', { auth: KEY_AUTH });
  assert.equal(keyed.status, 403);
  assert.equal(keyed.json.code, 'E_FORBIDDEN');
  assert.equal((await request(relay, 'GET', '/sync/v1/vault')).status, 401);
  for (const [method, p, status, allow] of [
    ['PUT', '/sync/v1/vault', 405, 'GET'],
    ['POST', `/sync/v1/vault/${tag}`, 405, 'GET, PUT, DELETE'],
    ['GET', `/sync/v1/pins/${id}`, 405, 'PUT'],
    ['GET', '/sync/v1/vault/xyz', 400],
    ['GET', `/sync/v1/vault/${tag}/x`, 404],
    ['GET', '/sync/v1/pins', 404],
    ['PUT', `/sync/v1/pins/${tag}`, 400],
  ]) {
    const r = await request(relay, method, p, { auth: devAuth(a) });
    assert.equal(r.status, status, `${method} ${p}`);
    assert.equal(r.json.ok, false);
    if (allow) assert.equal(r.headers.allow, allow);
  }
  const getBody = await request(relay, 'GET', '/sync/v1/vault', { auth: devAuth(a), body: 'x' });
  assert.equal(getBody.status, 405);
});
