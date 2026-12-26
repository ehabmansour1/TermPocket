// Relay 1.4 (relay/sync.js): browser devices of /sync/v1 for the website's server copy (PROTOCOL.md §10.16):
// the "web_" id rule, kinds that only the relay key changes, SYNC_MAX_BROWSERS, what a browser may not do, who
// may remove whom, the refs a browser may write (new or its own, no pin sets, 64 at most, WEB_DEVICE_MB, never
// in the last 15% of the vault), a computer's PUT taking a browser's ref over, WEB_UPLOAD_MB a day, and the 1.4
// fields (GET /vault web:1 and machines[].dev, hello.sync.web, usage.web, /healthz relay 1.4.0+). Spawns the REAL
// relay like relay-vault.test.mjs: a temp RELAY_DATA, an explicit free PORT, SYNC_QUOTA_MB=2 (a developer's
// relay/.env must not leak in), raw HTTP requests and a stand-in agent written with `ws`. The relay never sees
// plaintext, so bodies and objects are random bytes.
// Run: node --test test/relay-web.test.mjs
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
const ID_A = '01WEBRELAY0000000000000A';
const ID_B = '01WEBRELAY0000000000000B';
const ID_L = '01WEBRELAY0000000000000L';
/** A browser's machineId: "web_" + 20 lowercase hex. */
const webId = (n) => `web_${n.toString(16).padStart(20, '0')}`;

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
  const dataDir = data ?? path.join(tmpDir('tp-relay-web-'), 'data');
  const webRoot = tmpDir('tp-relay-web-root-');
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
      SYNC_SWEEP_MS: '600000',
      SYNC_MAX_DEVICES: '',
      VAULT_QUOTA_MB: '',
      WEB_DEVICE_MB: '',
      WEB_UPLOAD_MB: '',
      SYNC_MAX_BROWSERS: '',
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
const refsDir = (relay) => path.join(relay.sync, 'vault', 'refs');
const hashSecret = (s) => crypto.createHash('sha256').update(String(s), 'utf8').digest('base64url');

async function register(relay, machineId, name = machineId.slice(-6), auth = KEY_AUTH, extra = {}) {
  const r = await request(relay, 'POST', '/sync/v1/devices', { auth, json: { machineId, name, ...extra } });
  assert.equal(r.status, 201, JSON.stringify(r.json));
  return { id: r.json.id, secret: r.json.secret, machineId, epoch: r.json.epoch };
}
const browser = (relay, n, by, name = `Browser ${n}`) => register(relay, webId(n), name, devAuth(by), { kind: 'browser' });
const put = (relay, dev, id, bytes) => request(relay, 'PUT', `/sync/v1/obj/${id}`, { auth: devAuth(dev), body: bytes, headers: { 'Content-Type': 'application/octet-stream' } });
const usage = async (relay, dev) => (await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(dev) })).json;
const vlist = (relay, dev, headers = {}) => request(relay, 'GET', '/sync/v1/vault', { auth: devAuth(dev), headers });
const vget = (relay, dev, tag) => request(relay, 'GET', `/sync/v1/vault/${tag}`, { auth: devAuth(dev) });
const vput = (relay, dev, tag, expect, { body = randBody(), objs = [], pins = [] } = {}) =>
  request(relay, 'PUT', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect, body, objs, pins } });
const vdel = (relay, dev, tag, expect) => request(relay, 'DELETE', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect } });
/** A pin set body: the ids sorted, each followed by "\n". */
const pinBody = (ids) => Buffer.from([...ids].sort().map((id) => `${id}\n`).join(''), 'latin1');
const pinId = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const forbidden = (r, what) => {
  assert.equal(r.status, 403, `${what}: ${JSON.stringify(r.json)}`);
  assert.equal(r.json.code, 'E_FORBIDDEN', what);
};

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

test('1 browser devices: the web_ id rule, kinds change only with the relay key, SYNC_MAX_BROWSERS; the 1.4 fields', { skip: SKIP }, async () => {
  // A browser device of relay 1.3 with an id that is no "web_" id (none was ever made, but devices.json allows it).
  const data = path.join(tmpDir('tp-relay-web-old-'), 'data');
  fs.mkdirSync(path.join(data, 'sync'), { recursive: true });
  const oldId = `s_${'0'.repeat(23)}1`;
  const oldDevice = { id: oldId, machineId: ID_L, name: 'Old', kind: 'browser', kid: null, secretHash: hashSecret(randBody(32)), createdAt: 1, createdBy: 'key', lastSeen: null, last: { dseq: 0, seqs: [] }, acks: {} };
  fs.writeFileSync(path.join(data, 'sync', 'devices.json'), JSON.stringify({ v: 1, devices: [oldDevice] }));
  const relay = await startRelay({ data, env: { SYNC_MAX_BROWSERS: '2' } });
  const health = JSON.parse((await request(relay, 'GET', '/healthz')).buf.toString());
  assert.deepEqual([health.relay, health.sync], ['1.5.0', 1]);
  const pc = await agent(relay, ID_A);
  assert.deepEqual(Object.keys(pc.hello.sync).sort(), ['api', 'epoch', 'head', 'short', 'vault', 'web']);
  assert.deepEqual([pc.hello.sync.api, pc.hello.sync.web], [1, 1]);
  const a = await register(relay, ID_A);
  const b = await register(relay, ID_B);

  // A computer never has a "web_" id; a browser always has "web_" + 20 lowercase hex.
  for (const [auth, json] of [
    [KEY_AUTH, { machineId: webId(1), name: 'x' }],
    [devAuth(a), { machineId: webId(1), name: 'x', kind: 'computer' }],
    [devAuth(a), { machineId: 'NOTAWEBID01', name: 'x', kind: 'browser' }],
    [devAuth(a), { machineId: `web_${'0'.repeat(19)}`, name: 'x', kind: 'browser' }],
    [devAuth(a), { machineId: `web_${'0'.repeat(21)}`, name: 'x', kind: 'browser' }],
    [devAuth(a), { machineId: `web_${'A'.repeat(20)}`, name: 'x', kind: 'browser' }],
    [KEY_AUTH, { machineId: 'NOTAWEBID01', name: 'x', kind: 'browser' }],
  ]) {
    const r = await request(relay, 'POST', '/sync/v1/devices', { auth, json });
    assert.equal(r.status, 400, JSON.stringify(json));
    assert.equal(r.json.code, 'E_BADREQ');
    assert.match(r.json.e, /machineId/);
  }
  const w1 = await browser(relay, 1, a, 'Edge');
  const d1 = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(b) })).json.devices.find((d) => d.id === w1.id);
  assert.deepEqual([d1.kind, d1.machineId, d1.createdBy, d1.name], ['browser', webId(1), a.id, 'Edge']);

  // What a device is changes only with the relay key, and the key's changes follow the id rule.
  for (const [auth, json, what] of [
    [devAuth(a), { machineId: webId(1), name: 'Edge', kind: 'computer' }, 'a browser a made'],
    [devAuth(a), { machineId: ID_A, name: 'A', kind: 'browser' }, 'itself'],
    [devAuth(b), { machineId: ID_L, name: 'L', kind: 'computer' }, 'the browser of relay 1.3'],
  ]) {
    forbidden(await request(relay, 'POST', '/sync/v1/devices', { auth, json }), what);
  }
  assert.equal((await request(relay, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: webId(1), name: 'Edge', kind: 'computer' } })).status, 400);
  const changed = await request(relay, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: ID_L, name: 'Now a PC', kind: 'computer' } });
  assert.equal(changed.status, 201, JSON.stringify(changed.json));
  assert.equal(changed.json.id, oldId);

  // Any computer may register a browser again (here not the one that made it): same id, the old secret is dead,
  // the kind stays.
  const again = await register(relay, webId(1), 'Edge 2', devAuth(b));
  assert.equal(again.id, w1.id);
  assert.equal((await vlist(relay, w1)).status, 401);
  assert.equal((await vlist(relay, again)).status, 200);
  const d2 = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json.devices.find((d) => d.id === w1.id);
  assert.deepEqual([d2.kind, d2.name, d2.createdBy], ['browser', 'Edge 2', a.id]);

  // SYNC_MAX_BROWSERS=2 (the old browser is a computer now): a third browser is refused, even with the key;
  // registering one again is not.
  const first = await browser(relay, 2, a, 'Firefox');
  const third = await request(relay, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: webId(3), name: 'Safari', kind: 'browser' } });
  assert.equal(third.status, 409, JSON.stringify(third.json));
  assert.deepEqual([third.json.code, third.json.web], ['E_TOOMANY', true]);
  const w2 = await browser(relay, 2, a, 'Firefox'); // a new secret from here on
  assert.equal(w2.id, first.id);

  // GET /vault: web:1, and each computer's device id (browsers are no machines).
  const list = await vlist(relay, b);
  assert.equal(list.status, 200);
  assert.equal(list.json.web, 1);
  const ms = [...list.json.machines].sort((p, q) => (p.machineId < q.machineId ? -1 : 1));
  assert.deepEqual(ms.map((m) => [m.machineId, m.online, m.dev]), [[ID_A, true, a.id], [ID_B, false, b.id], [ID_L, false, oldId]]);
  const browserList = await vlist(relay, w2);
  assert.equal(browserList.status, 200);
  assert.equal(browserList.json.web, 1);
  const seen = (l) => l.json.machines.map((m) => `${m.machineId} ${m.online} ${m.dev}`).sort();
  assert.deepEqual(seen(browserList), seen(list), 'a browser sees the same machines');
  assert.equal((await vlist(relay, w2, { 'If-None-Match': list.headers.etag })).status, 304);

  // usage: `web` for browsers only.
  assert.equal((await usage(relay, a)).web, undefined);
  const uw = await usage(relay, w2);
  assert.equal(uw.you, w2.id);
  assert.deepEqual(uw.web, { refs: 0, bytes: 0, limit: 32 * MiB, today: 0, uploadLimit: 128 * MiB });
});

test('2 a browser may not list or register devices, use the log, acks, reset or pin sets; it removes only itself; a computer removes any browser', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const b = await register(relay, ID_B);
  const w = await browser(relay, 1, b);
  const v = await browser(relay, 2, b);
  const epoch = (await usage(relay, a)).epoch;
  const set = pinBody([randId()]);
  for (const [method, p, opts] of [
    ['GET', '/sync/v1/devices', {}],
    ['POST', '/sync/v1/devices', { json: { machineId: webId(3), name: 'x', kind: 'browser' } }],
    ['POST', '/sync/v1/devices', { json: { machineId: webId(1), name: 'x' } }],
    ['POST', '/sync/v1/log', { json: { records: [{ dseq: 1, tags: [randTag()], objs: [], body: randBody() }] } }],
    ['GET', `/sync/v1/log?tag=${randTag()}&since=0`, {}],
    ['POST', '/sync/v1/ack', { json: { acks: [] } }],
    ['POST', '/sync/v1/reset', { json: { epoch } }],
    ['PUT', `/sync/v1/pins/${pinId(set)}`, { body: set, headers: { 'Content-Type': 'text/plain' } }],
  ]) {
    const r = await request(relay, method, p, { auth: devAuth(w), ...opts });
    forbidden(r, `${method} ${p}`);
    assert.equal(r.json.web, true);
  }
  assert.equal((await usage(relay, a)).epoch, epoch, 'nothing was reset');

  // What it may do: name itself, objects (have, PUT, GET), the vault.
  const self = await request(relay, 'POST', '/sync/v1/devices/self', { auth: devAuth(w), json: { name: 'Edge on the laptop', kid: '0123456789abcdef' } });
  assert.equal(self.status, 200, JSON.stringify(self.json));
  const x = randId();
  const bytes = crypto.randomBytes(1000);
  assert.deepEqual((await request(relay, 'POST', '/sync/v1/obj/have', { auth: devAuth(w), json: { ids: [x] } })).json.missing, [x]);
  assert.equal((await put(relay, w, x, bytes)).status, 201);
  assert.ok((await request(relay, 'GET', `/sync/v1/obj/${x}`, { auth: devAuth(w) })).buf.equals(bytes));
  assert.equal((await usage(relay, w)).web.today, 1000);
  assert.equal((await put(relay, w, x, bytes)).status, 200, 'there already');
  assert.equal((await usage(relay, w)).web.today, 1000, 'only new pieces count');
  assert.equal((await vlist(relay, w)).status, 200);
  assert.equal((await vget(relay, w, randTag())).json.code, 'E_NOREF');
  const named = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json.devices.find((d) => d.id === w.id);
  assert.deepEqual([named.name, named.kid, named.kind], ['Edge on the laptop', '0123456789abcdef', 'browser']);

  // DELETE /devices: a browser only itself (an unknown id is refused too); a computer itself, what it made and
  // any browser, but no other computer.
  for (const id of [a.id, v.id, `s_${'f'.repeat(24)}`]) {
    const r = await request(relay, 'DELETE', `/sync/v1/devices/${id}`, { auth: devAuth(w) });
    forbidden(r, id);
    assert.equal(r.json.web, true);
  }
  forbidden(await request(relay, 'DELETE', `/sync/v1/devices/${b.id}`, { auth: devAuth(a) }), 'another computer');
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${v.id}`, { auth: devAuth(a) })).status, 200, 'b made it, a removes it');
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${w.id}`, { auth: devAuth(w) })).status, 200, 'itself');
  assert.equal((await vlist(relay, w)).status, 401);
  const left = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json.devices.map((d) => d.id).sort();
  assert.deepEqual(left, [a.id, b.id].sort());

  // Set up again after Remove (by any computer): the same device id with a new secret, so the refs it made are
  // its own again; the old secret stays dead.
  const gone = await browser(relay, 3, a);
  const tag = randTag();
  const made = await vput(relay, gone, tag, 0);
  assert.equal(made.status, 200, JSON.stringify(made.json));
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${gone.id}`, { auth: devAuth(a) })).status, 200);
  const again = await browser(relay, 3, b);
  assert.equal(again.id, gone.id);
  assert.equal((await vlist(relay, gone)).status, 401);
  assert.equal((await vput(relay, again, tag, made.json.ver)).status, 200, 'its ref');
  // A ref of it that a computer wrote while it was removed is the computer's, also once it is set up again.
  const t2 = randTag();
  const m2 = await vput(relay, again, t2, 0);
  assert.equal(m2.status, 200, JSON.stringify(m2.json));
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${again.id}`, { auth: devAuth(a) })).status, 200);
  const took = await vput(relay, a, t2, m2.json.ver);
  assert.equal(took.status, 200, JSON.stringify(took.json));
  const back = await browser(relay, 3, b);
  assert.equal(back.id, gone.id);
  forbidden(await vput(relay, back, t2, took.json.ver), 'a computer wrote it while it was removed');
  assert.equal((await browser(relay, 2, a)).id, v.id, 'removed by a computer');
  assert.equal((await browser(relay, 1, a)).id, w.id, 'removed itself');
  assert.notEqual((await browser(relay, 4, a)).id, gone.id, 'another browser');
});

test('3 browser refs: new or its own; not another device\'s; a computer\'s PUT takes one over; DELETE its own only; no pin sets; 64 refs', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay();
  const pc = await agent(relay, ID_A);
  const a = await register(relay, ID_A);
  const w = await browser(relay, 1, a);
  const v = await browser(relay, 2, a);
  const x = randId();
  assert.equal((await put(relay, w, x, crypto.randomBytes(500))).status, 201);

  const t1 = randTag();
  const p1 = await vput(relay, w, t1, 0, { objs: [x] });
  assert.equal(p1.status, 200, JSON.stringify(p1.json));
  const p2 = await vput(relay, w, t1, p1.json.ver, { objs: [x] });
  assert.equal(p2.status, 200, 'its own ref');
  const push = await waitFor(() => pc.msgs.find((m) => m.t === 'vault' && m.tag === t1 && m.ver === p2.json.ver), 5000, 'the push to the PC');
  assert.deepEqual(push, { t: 'vault', tag: t1, ver: p2.json.ver, dev: w.id });
  assert.equal((await vlist(relay, a)).json.refs.find((r) => r.tag === t1).dev, w.id);
  assert.equal((await vget(relay, v, t1)).json.ver, p2.json.ver, 'a browser reads every ref');

  // No pin sets (the set need not exist: the shape is refused first).
  const pinned = await vput(relay, w, randTag(), 0, { pins: [pinId(pinBody([x]))] });
  assert.equal(pinned.status, 400);
  assert.equal(pinned.json.code, 'E_BADREQ');
  assert.match(pinned.json.e, /pins/);

  // Another device's ref is neither changed nor removed, whatever `expect` says.
  const ta = randTag();
  const pa = await vput(relay, a, ta, 0);
  assert.equal(pa.status, 200);
  for (const [r, what] of [
    [await vput(relay, w, ta, pa.json.ver), 'PUT a computer\'s ref'],
    [await vput(relay, w, ta, 0), 'PUT a computer\'s ref as new'],
    [await vput(relay, v, t1, p2.json.ver), 'PUT another browser\'s ref'],
    [await vdel(relay, w, ta, pa.json.ver), 'DELETE a computer\'s ref'],
    [await vdel(relay, v, t1, p2.json.ver), 'DELETE another browser\'s ref'],
  ]) {
    forbidden(r, what);
    assert.equal(r.json.web, true, what);
  }
  assert.equal((await vdel(relay, w, randTag(), 0)).status, 200, 'not there, as expected');

  // A computer writes the browser's ref: it is the computer's from then on.
  const taken = await vput(relay, a, t1, p2.json.ver, { objs: [x] });
  assert.equal(taken.status, 200, JSON.stringify(taken.json));
  forbidden(await vput(relay, w, t1, taken.json.ver), 'PUT after the computer took it');
  forbidden(await vdel(relay, w, t1, taken.json.ver), 'DELETE after the computer took it');
  assert.equal((await vput(relay, a, t1, taken.json.ver)).status, 200);

  // A computer may remove a browser's ref (then the browser makes it again with expect 0); a browser removes its own.
  const t2 = randTag();
  const q1 = await vput(relay, w, t2, 0);
  assert.equal((await vdel(relay, a, t2, q1.json.ver)).status, 200);
  const gone = await vput(relay, w, t2, q1.json.ver);
  assert.equal(gone.status, 409);
  assert.deepEqual([gone.json.code, gone.json.ver], ['E_STALE', 0]);
  const q2 = await vput(relay, w, t2, 0);
  assert.equal(q2.status, 200);
  const t3 = randTag();
  const q3 = await vput(relay, w, t3, 0);
  const stale = await vdel(relay, w, t3, q3.json.ver - 1);
  assert.equal(stale.status, 409);
  assert.equal(stale.json.code, 'E_STALE');
  assert.equal((await vdel(relay, w, t3, q3.json.ver)).status, 200);

  // At most 64 refs per browser: the 65th is refused; its refs still change; a removed one makes room.
  const own = [[t2, q2.json.ver]];
  while (own.length < 64) {
    const t = randTag();
    const r = await vput(relay, w, t, 0);
    assert.equal(r.status, 200, `ref ${own.length}: ${JSON.stringify(r.json)}`);
    own.push([t, r.json.ver]);
  }
  const over = await vput(relay, w, randTag(), 0);
  assert.equal(over.status, 409, JSON.stringify(over.json));
  assert.deepEqual([over.json.code, over.json.web], ['E_TOOMANY', true]);
  // usage.web: its refs and what they keep (each ref's file, no history yet, and its 48-byte body).
  const uw = (await usage(relay, w)).web;
  const onDisk = own.reduce((n, [t]) => n + fs.statSync(path.join(refsDir(relay), `${t}.json`)).size + 48, 0);
  assert.deepEqual([uw.refs, uw.bytes], [64, onDisk]);
  assert.equal((await vput(relay, w, own[1][0], own[1][1])).status, 200, 'its refs still change');
  assert.equal((await vdel(relay, w, own[2][0], own[2][1])).status, 200);
  // Room for one again: of parallel writes of new refs exactly one gets it (a browser's writes run one at a time).
  const burst = await Promise.all([1, 2, 3, 4].map(() => vput(relay, w, randTag(), 0)));
  assert.deepEqual(burst.map((r) => r.status).sort(), [200, 409, 409, 409], JSON.stringify(burst.map((r) => r.json)));
  assert.ok(burst.filter((r) => r.status === 409).every((r) => r.json.code === 'E_TOOMANY' && r.json.web === true));
  assert.equal((await vput(relay, v, randTag(), 0)).status, 200, 'the limit is per browser');
});

test('4 browser limits: WEB_DEVICE_MB (507 web), the last 15% of the vault (507 vault + web), WEB_UPLOAD_MB a day (429, Retry-After)', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { SYNC_QUOTA_MB: '4', VAULT_QUOTA_MB: '1', WEB_DEVICE_MB: '1', WEB_UPLOAD_MB: '1' } });
  const a = await register(relay, ID_A);
  const w = await browser(relay, 1, a);
  const cap = Math.floor(MiB * 0.85);

  // The last 15% of the vault is kept for the computers.
  const big = randId();
  assert.equal((await put(relay, a, big, crypto.randomBytes(880_000))).status, 201);
  assert.equal((await vput(relay, a, randTag(), 0, { objs: [big] })).status, 200);
  assert.equal((await vput(relay, w, randTag(), 0)).status, 200, 'a small ref still fits');
  const used = (await usage(relay, w)).vault.used;
  assert.ok(used > 880_000 && used < cap, String(used));
  const body = randBody(Math.ceil(((cap - used + 2000) * 3) / 4)); // its ref line is longer than cap - used
  const tw = randTag();
  const refused = await vput(relay, w, tw, 0, { body });
  assert.equal(refused.status, 507, JSON.stringify(refused.json));
  assert.deepEqual([refused.json.code, refused.json.vault, refused.json.web, refused.json.used, refused.json.quota], ['E_FULL', true, true, used, MiB]);
  assert.equal((await vput(relay, a, tw, 0, { body })).status, 200, 'a computer may use that room');

  // WEB_DEVICE_MB: what the browser's refs keep, the pieces they list included (whoever stored them).
  const mid = randId();
  assert.equal((await put(relay, a, mid, crypto.randomBytes(200_000))).status, 201);
  const share = (await usage(relay, w)).web.bytes;
  assert.ok(share > 0 && share < 10_000, String(share));
  const tooMuch = await vput(relay, w, randTag(), 0, { objs: [big, mid] });
  assert.equal(tooMuch.status, 507, JSON.stringify(tooMuch.json));
  assert.deepEqual([tooMuch.json.code, tooMuch.json.web, tooMuch.json.used, tooMuch.json.limit, tooMuch.json.vault], ['E_FULL', true, share, MiB, undefined]);

  // WEB_UPLOAD_MB: new pieces one browser stores in a UTC day (refused from the headers); computers have no such limit.
  assert.equal((await put(relay, w, randId(), crypto.randomBytes(700_000))).status, 201);
  const over = await headersOnly(relay, 'PUT', `/sync/v1/obj/${randId()}`, { Authorization: devAuth(w), 'Content-Length': '400000' });
  assert.equal(over.status, 429, JSON.stringify(over.json));
  assert.deepEqual([over.json.code, over.json.web], ['E_RATE', true]);
  const wait = Number(over.headers['retry-after']);
  assert.ok(Number.isInteger(wait) && wait >= 1 && wait <= 86_400, String(over.headers['retry-after']));
  const tomorrow = (Math.floor(Date.now() / DAY) + 1) * DAY;
  assert.ok(Math.abs(Date.now() + wait * 1000 - tomorrow) < 5000, 'until the next UTC day');
  assert.equal((await put(relay, w, randId(), crypto.randomBytes(300_000))).status, 201, 'what still fits today');
  const uw = (await usage(relay, w)).web;
  assert.deepEqual([uw.today, uw.uploadLimit, uw.limit], [1_000_000, MiB, MiB]);
  assert.equal((await put(relay, a, randId(), crypto.randomBytes(400_000))).status, 201, 'a computer');
});
