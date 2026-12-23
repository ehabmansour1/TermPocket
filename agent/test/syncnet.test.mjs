// Upload/Get transport of the engine (agent/src/syncNet.js, PROTOCOL.md §10.15–10.16, M4 spec §9.1/§9.5).
//
// The same contract tests run against a stand-in relay written here (always) and against the REAL relay
// (relay/server.js + relay/sync.js, relay 1.2) when it is present with its dependencies. The stand-in also
// covers what needs a controllable server: four requests in flight, a request queued past its deadline,
// network errors, an old relay, sync turned off, a proxy that refuses 1 MiB, answers with JSON errors.
//
// Isolation: temp config folders (never %APPDATA%\TermPocket), servers on 127.0.0.1 port 0 or a free port, a
// temp RELAY_DATA for the real relay. Run: node --test test/syncnet.test.mjs

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

import { allowedNet, createSyncNet, DEFAULT_LIMITS, syncBaseUrl, syncQuery, SYNC_ID_RE, SYNC_SECRET_RE } from '../src/syncNet.js';
import { createLogRing } from '../src/monitor.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RELAY_DIR = path.resolve(HERE, '..', '..', 'relay');
const REAL_SKIP = !fs.existsSync(path.join(RELAY_DIR, 'node_modules', 'ws'))
  ? 'run npm ci in relay/'
  : !fs.existsSync(path.join(RELAY_DIR, 'sync.js'))
    ? 'relay 1.2 (relay/sync.js) is not in this checkout'
    : false;

const PC_ID = '01SYNCNETTEST0000000000PC1';
const LAP_ID = '01SYNCNETTEST000000LAPTOP1';
const OTHER_ID = '01SYNCNETTEST0000000OTHER1';
const D1 = 'd_0123456789ABCDEFGHJKMNPQRS';
const D2 = 'd_0123456789ABCDEFGHJKMNPQRT';
const EPOCH = '0123456789abcdef';
const LIMITS = { obj: 1048576, log: 65536, have: 1024, records: 64, objs: 256 };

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
async function waitFor(fn, ms = 8000, what = 'condition') {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(20);
  }
}
const tmpDir = (prefix) => {
  const d = fs.mkdtempSync(path.join(os.tmpdir(), prefix));
  cleanups.push(() => fs.rmSync(d, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 }));
  return d;
};
const freePort = () =>
  new Promise((resolve) => {
    const s = http.createServer().listen(0, '127.0.0.1', () => {
      const p = s.address().port;
      s.close(() => resolve(p));
    });
  });
const hex = (n) => crypto.randomBytes(n).toString('hex');

/** A logger whose every line (debug included) is kept raw and pushed into a log ring like the engine's. */
function recordingLog() {
  const ring = createLogRing(1000);
  const raw = [];
  const line = (level) => (...args) => {
    const text = args.map((a) => (typeof a === 'string' ? a : JSON.stringify(a))).join(' ');
    raw.push(text);
    ring.push(level, 'sync', text);
  };
  return { ring, raw, log: { info: line('INFO'), warn: line('WARN'), error: line('ERROR'), debug: line('DEBUG') } };
}

// ------------------------------------------------------------------------------------------------
// A stand-in relay 1.2 (/sync/v1 subset of M4 spec §8.5, device-auth limits of §8.4)
// ------------------------------------------------------------------------------------------------

/**
 * mode: 'sync' (default) | 'old' (relay 1.1: 404 text, 405 for other methods) | 'off' (503 E_SYNC_OFF) |
 *   'busy' (503 E_BUSY, a relay still starting).
 * maxObj: the largest PUT body accepted (a proxy cap below limits.obj answers 413).
 * hold(method, path) → true: the request waits until release().
 */
async function standIn({ key = crypto.randomBytes(32).toString('base64url'), mode = 'sync', maxObj = LIMITS.obj } = {}) {
  const s = { key, mode, requests: [], devices: new Map(), objects: new Map(), held: [], hold: null, active: 0, maxActive: 0 };
  const send = (res, status, obj) => {
    const body = JSON.stringify(obj);
    res.writeHead(status, { 'Content-Type': 'application/json', 'Content-Length': Buffer.byteLength(body), 'Cache-Control': 'no-store' });
    res.end(body);
  };
  const readBody = async (req) => {
    const chunks = [];
    for await (const c of req) chunks.push(c);
    return Buffer.concat(chunks);
  };
  const who = (req) => {
    const a = req.headers.authorization || '';
    if (a === `Bearer ${key}`) return { key: true };
    const m = /^TP-Sync (s_[0-9a-f]{24})\.([A-Za-z0-9_-]{43})$/.exec(a);
    const d = m ? s.devices.get(m[1]) : null;
    return d && d.secret === m[2] ? { dev: d } : null;
  };

  async function handle(req, res, u) {
    const p = u.pathname;
    if (s.mode === 'old') {
      await readBody(req);
      if (req.method !== 'GET' && req.method !== 'HEAD') return res.writeHead(405).end();
      return res.writeHead(404, { 'Content-Type': 'text/plain' }).end('not found');
    }
    if (s.mode === 'off') {
      await readBody(req);
      return send(res, 503, { ok: false, code: 'E_SYNC_OFF', e: 'Upload/Get is turned off on this relay' });
    }
    if (s.mode === 'busy') {
      await readBody(req);
      res.setHeader('Retry-After', '2');
      return send(res, 503, { ok: false, code: 'E_BUSY', e: 'starting' });
    }
    const w = who(req);
    if (!w) {
      await readBody(req);
      return send(res, 401, { ok: false, code: 'E_AUTH', e: 'unauthorized' });
    }
    if (w.dev) w.dev.lastSeen = Date.now();
    if (req.method === 'POST' && p === '/sync/v1/devices') {
      const j = JSON.parse((await readBody(req)).toString('utf8'));
      const existing = [...s.devices.values()].find((d) => d.machineId === j.machineId);
      if (!w.key && existing && existing.id !== w.dev.id && existing.createdBy !== w.dev.id) {
        return send(res, 403, { ok: false, code: 'E_FORBIDDEN', e: 'only the relay key can change that device' });
      }
      const id = existing?.id ?? `s_${hex(12)}`;
      const secret = crypto.randomBytes(32).toString('base64url');
      s.devices.set(id, { id, machineId: j.machineId, name: String(j.name).slice(0, 64), kid: null, secret, createdBy: existing?.createdBy ?? (w.key ? 'key' : w.dev.id), createdAt: Date.now(), lastSeen: null });
      return send(res, 201, { ok: true, id, secret, epoch: EPOCH, limits: LIMITS });
    }
    if (req.method === 'GET' && p === '/sync/v1/devices') {
      const devices = [...s.devices.values()].map(({ id, machineId, name, kid, createdAt, lastSeen }) => ({ id, machineId, name, kid, createdAt, lastSeen }));
      return send(res, 200, { ok: true, devices, ...(w.dev ? { you: w.dev.id } : {}) });
    }
    const del = /^\/sync\/v1\/devices\/(s_[0-9a-f]{24})$/.exec(p);
    if (req.method === 'DELETE' && del) {
      const d = s.devices.get(del[1]);
      if (!d) return send(res, 404, { ok: false, code: 'E_NOTFOUND', e: 'no such device' });
      if (!w.key && d.id !== w.dev.id && d.createdBy !== w.dev.id) return send(res, 403, { ok: false, code: 'E_FORBIDDEN', e: 'only the relay key can change that device' });
      s.devices.delete(d.id);
      return send(res, 200, { ok: true });
    }
    if (!w.dev) return send(res, 401, { ok: false, code: 'E_AUTH', e: 'unauthorized' });
    if (req.method === 'GET' && p === '/sync/v1/usage') {
      let used = 0;
      for (const b of s.objects.values()) used += b.length;
      return send(res, 200, { ok: true, epoch: EPOCH, you: w.dev.id, used, quota: 2 * 1024 * 1024, free: 1e9, floor: 0, full: false, ttlDays: 30, oldestDay: null, limits: LIMITS });
    }
    if (req.method === 'POST' && p === '/sync/v1/obj/have') {
      const j = JSON.parse((await readBody(req)).toString('utf8'));
      return send(res, 200, { ok: true, missing: j.ids.filter((id) => !s.objects.has(id)) });
    }
    const obj = /^\/sync\/v1\/obj\/([0-9a-f]{64})$/.exec(p);
    if (obj && req.method === 'PUT') {
      const body = await readBody(req);
      if (body.length > maxObj) return send(res, 413, { ok: false, code: 'E_TOOBIG', e: 'too big' });
      const stored = !s.objects.has(obj[1]);
      if (stored) s.objects.set(obj[1], body);
      return send(res, stored ? 201 : 200, { ok: true, stored });
    }
    if (obj && req.method === 'GET') {
      const b = s.objects.get(obj[1]);
      if (!b) return send(res, 404, { ok: false, code: 'E_NOTFOUND', e: 'not found' });
      res.writeHead(200, { 'Content-Type': 'application/octet-stream', 'Content-Length': b.length });
      return res.end(b);
    }
    if (req.method === 'POST' && p === '/sync/v1/log') {
      await readBody(req);
      return send(res, 409, { ok: false, code: 'E_STALE', e: 'stale dseq', lastDseq: 41 });
    }
    if (req.method === 'GET' && p === '/sync/v1/log') {
      return send(res, 200, { ok: true, epoch: EPOCH, head: 0, records: [], next: Number(u.searchParams.get('since') || 0), more: false, seen: {}, tags: u.searchParams.getAll('tag') });
    }
    await readBody(req);
    return send(res, 404, { ok: false, code: 'E_NOTFOUND', e: 'unknown sync call' });
  }

  const srv = http.createServer(async (req, res) => {
    const u = new URL(req.url, 'http://x');
    s.requests.push({ method: req.method, path: u.pathname, search: u.search, auth: req.headers.authorization || '', type: req.headers['content-type'] || '', length: req.headers['content-length'] });
    s.active += 1;
    s.maxActive = Math.max(s.maxActive, s.active);
    try {
      if (s.hold && s.hold(req.method, u.pathname)) await new Promise((r) => s.held.push(r));
      await handle(req, res, u);
    } catch (err) {
      if (!res.headersSent) send(res, 500, { ok: false, code: 'E_INTERNAL', e: String(err.message) });
    } finally {
      s.active -= 1;
    }
  });
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  s.port = srv.address().port;
  s.http = `http://127.0.0.1:${s.port}`;
  s.relay = { url: `ws://127.0.0.1:${s.port}`, key };
  s.release = () => {
    for (const r of s.held.splice(0)) r();
  };
  s.stop = () =>
    new Promise((r) => {
      s.release();
      srv.closeAllConnections?.();
      srv.close(() => r());
    });
  cleanups.push(s.stop);
  return s;
}

// ------------------------------------------------------------------------------------------------
// The real relay 1.2 (spawned like relay-multi.test.mjs)
// ------------------------------------------------------------------------------------------------

async function realRelay() {
  const key = crypto.randomBytes(32).toString('base64url');
  const port = await freePort();
  const web = tmpDir('tp-syncnet-web-');
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>t</title>');
  const data = path.join(tmpDir('tp-syncnet-data-'), 'data');
  const child = spawn(process.execPath, [path.join(RELAY_DIR, 'server.js')], {
    env: {
      ...process.env,
      RELAY_KEY: key,
      PORT: String(port),
      HOST: '127.0.0.1',
      WEB_ROOT: web,
      RELAY_DATA: data,
      RELAY_DEFAULT_MACHINE: '',
      RELAY_MAX_MACHINES: '',
      SYNC: '1',
      SYNC_QUOTA_MB: '2',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  let out = '';
  child.stdout.on('data', (d) => (out += d));
  child.stderr.on('data', (d) => (out += d));
  const exited = new Promise((r) => child.once('exit', r));
  cleanups.push(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill();
      await exited;
    }
  });
  await waitFor(() => {
    if (child.exitCode !== null) throw new Error(`relay exited (${child.exitCode}):\n${out}`);
    return out.includes('TermPocket relay');
  }, 10_000, 'the relay to listen');
  const base = `http://127.0.0.1:${port}`;
  // Until sync.start() has run (in the listen callback), /sync/v1/* answers 503 E_BUSY.
  await waitFor(async () => (await fetch(`${base}/sync/v1/usage`)).status !== 503, 10_000, 'the relay sync API');
  return { key, http: base, relay: { url: `ws://127.0.0.1:${port}`, key }, out: () => out };
}

// ------------------------------------------------------------------------------------------------
// Pure helpers
// ------------------------------------------------------------------------------------------------

describe('syncNet helpers', () => {
  test('allowedNet: exactly the §4.6 list', () => {
    const id = 'a'.repeat(64);
    for (const [m, p] of [
      ['POST', '/sync/v1/obj/have'],
      ['PUT', `/sync/v1/obj/${id}`],
      ['GET', `/sync/v1/obj/${id}`],
      ['POST', '/sync/v1/log'],
      ['GET', '/sync/v1/log'],
      ['POST', '/sync/v1/ack'],
      ['GET', '/sync/v1/usage'],
      ['POST', '/sync/v1/reset'],
      ['GET', '/sync/v1/devices'],
      ['POST', '/sync/v1/devices/self'],
    ]) assert.equal(allowedNet(m, p), true, `${m} ${p}`);
    for (const [m, p] of [
      ['DELETE', '/sync/v1/devices/s_000000000000000000000001'],
      ['POST', '/sync/v1/devices'],
      ['GET', '/sync/v1/reset'],
      ['PUT', '/sync/v1/obj/have'],
      ['GET', `/sync/v1/obj/${'A'.repeat(64)}`],
      ['GET', `/sync/v1/obj/${id}/../../usage`],
      ['GET', '/sync/v1/obj/../../../etc/passwd'],
      ['GET', '/sync/v1/usage?x=1'],
      ['GET', '/sync/v1/usage/'],
      ['GET', '//sync/v1/usage'],
      ['GET', '/sync/v1/%75sage'],
      ['GET', 'https://evil.example.com/sync/v1/usage'],
      ['get', '/sync/v1/usage'],
      ['GET', '/healthz'],
      [null, '/sync/v1/usage'],
      ['GET', 42],
    ]) assert.equal(allowedNet(m, p), false, `${m} ${p}`);
  });

  test('syncQuery: strings or arrays of strings matching ^[0-9a-z_-]{1,64}$', () => {
    assert.equal(syncQuery(undefined), '');
    assert.equal(syncQuery({}), '');
    assert.equal(syncQuery({ tag: ['d70bb4348da240ef48f3c0c3697b9a99', 'fbfa57677ef63f874b0136c646e75471'], since: '0', limit: '500' }), '?tag=d70bb4348da240ef48f3c0c3697b9a99&tag=fbfa57677ef63f874b0136c646e75471&since=0&limit=500');
    for (const bad of [{ tag: '../x' }, { tag: 'A' }, { tag: '' }, { tag: 5 }, { tag: ['ok', 'a&b=c'] }, { 'x-y': '1' }, { tag: 'x'.repeat(65) }, [], 'tag=x', { tag: Array(33).fill('a') }]) {
      assert.equal(syncQuery(bad), null, JSON.stringify(bad));
    }
  });

  test('syncBaseUrl: https origins, plus http on loopback for tests', () => {
    assert.equal(syncBaseUrl('https://pc.example.com'), 'https://pc.example.com');
    assert.equal(syncBaseUrl(' https://PC.example.com:8443/ '), 'https://pc.example.com:8443');
    assert.equal(syncBaseUrl('http://127.0.0.1:9'), 'http://127.0.0.1:9');
    assert.equal(syncBaseUrl('http://localhost:9'), 'http://localhost:9');
    for (const bad of ['http://pc.example.com', 'wss://pc.example.com', 'https://u:p@pc.example.com', 'https://pc.example.com/x', 'https://pc.example.com/?a=1', 'ftp://x', '', null, 42]) {
      assert.equal(syncBaseUrl(bad), null, String(bad));
    }
  });
});

// ------------------------------------------------------------------------------------------------
// Contract: the same steps against the stand-in and against the real relay
// ------------------------------------------------------------------------------------------------

function contract(label, make, skip = false) {
  describe(`syncNet ⇄ ${label}`, { skip }, () => {
    let backend;
    let pc;
    let lap;
    let lapCred;
    const states = [];
    const lapStates = [];
    const secrets = [];
    const pcLog = recordingLog();
    const lapLog = recordingLog();
    let dir;
    let lapDir;

    before(async () => {
      backend = await make();
      dir = tmpDir('tp-syncnet-pc-');
      lapDir = tmpDir('tp-syncnet-lap-');
      pc = createSyncNet({
        configDir: dir,
        machineId: PC_ID,
        hostname: 'DESKTOP-TEST',
        log: pcLog.log,
        getRelay: () => backend.relay,
        onState: (s) => states.push(s),
        onSecret: (s) => {
          secrets.push(s);
          pcLog.ring.addSecret(s);
        },
      });
      cleanups.push(() => pc.dispose());
    });

    test('ensure() registers this PC with the relay key and writes sync.json (0600) without the key', async () => {
      assert.equal(pc.state().state, 'none');
      const s = await pc.ensure();
      assert.equal(s.state, 'ok', JSON.stringify(s));
      assert.match(s.dev, SYNC_ID_RE);
      assert.equal(s.id, s.dev);
      assert.equal(s.how, 'relay-key');
      assert.equal(s.url, backend.http);
      assert.match(s.epoch, /^[0-9a-f]{16}$/);
      assert.equal(s.limits.obj, LIMITS.obj);
      assert.equal(s.push, false);
      const file = path.join(dir, 'sync.json');
      const text = fs.readFileSync(file, 'utf8');
      const j = JSON.parse(text);
      assert.deepEqual({ v: j.v, url: j.url, id: j.id, how: j.how }, { v: 1, url: backend.http, id: s.dev, how: 'relay-key' });
      assert.match(j.secret, SYNC_SECRET_RE);
      assert.ok(!text.includes(backend.key), 'never the relay key');
      if (process.platform !== 'win32') assert.equal(fs.statSync(file).mode & 0o777, 0o600);
      assert.ok(secrets.includes(j.secret), 'the secret is registered for redaction');
      assert.ok(!JSON.stringify(s).includes(j.secret), 'state() never carries the secret');
      assert.ok(states.some((x) => x.state === 'ok' && x.dev === s.dev), 'onState saw ok');
      assert.ok(!JSON.stringify(states).includes(j.secret));
      // Again: the same credential, only a probe.
      const again = await pc.ensure();
      assert.equal(again.dev, s.dev);
      assert.equal(JSON.parse(fs.readFileSync(file, 'utf8')).secret, j.secret);
      pc.setPush(true);
      assert.equal(states.at(-1).push, true);
    });

    test('request(): the allowlist refuses everything else before any network use', async () => {
      const before = backend.requests?.length;
      for (const req of [
        { method: 'DELETE', path: `/sync/v1/devices/${pc.state().dev}` },
        { method: 'GET', path: '/sync/v1/reset' },
        { method: 'POST', path: '/sync/v1/devices', json: { machineId: OTHER_ID, name: 'x' } },
        { method: 'GET', path: '/sync/v1/obj/../../x' },
        { method: 'GET', path: `/sync/v1/obj/..%2F..%2F${'a'.repeat(56)}` },
        { method: 'GET', path: '/sync/v1/log', query: { tag: '../x' } },
        { method: 'GET', path: '/sync/v1/usage', json: {} },
        { method: 'POST', path: '/sync/v1/log', json: {}, b64: '' },
        null,
        'GET /sync/v1/usage',
      ]) {
        assert.deepEqual(await pc.request(req), { status: 0, e: 'not allowed' }, JSON.stringify(req));
      }
      if (before !== undefined) assert.equal(backend.requests.length, before, 'nothing reached the relay');
    });

    test('request(): PUT/GET an object round trip with b64, have, an unknown object is 404 (not "old")', async () => {
      const id = hex(32);
      const bytes = crypto.randomBytes(3000);
      const put = await pc.request({ method: 'PUT', path: `/sync/v1/obj/${id}`, b64: bytes.toString('base64') });
      assert.equal(put.status, 201, JSON.stringify(put));
      assert.equal(put.json.stored, true);
      const get = await pc.request({ method: 'GET', path: `/sync/v1/obj/${id}` });
      assert.equal(get.status, 200);
      assert.deepEqual(Buffer.from(get.b64, 'base64'), bytes);
      assert.equal(get.json, undefined);
      const other = hex(32);
      const have = await pc.request({ method: 'POST', path: '/sync/v1/obj/have', json: { ids: [id, other] } });
      assert.equal(have.status, 200);
      assert.deepEqual(have.json.missing, [other]);
      const missing = await pc.request({ method: 'GET', path: `/sync/v1/obj/${other}` });
      assert.equal(missing.status, 404);
      assert.equal(missing.json.code, 'E_NOTFOUND');
      assert.equal(pc.state().state, 'ok');
      const usage = await pc.request({ method: 'GET', path: '/sync/v1/usage' });
      assert.equal(usage.status, 200);
      assert.equal(usage.json.you, pc.state().dev);
      assert.ok(usage.json.used >= 3000);
      const log = await pc.request({ method: 'GET', path: '/sync/v1/log', query: { tag: ['d70bb4348da240ef48f3c0c3697b9a99', 'fbfa57677ef63f874b0136c646e75471'], since: '0', limit: '500' } });
      assert.equal(log.status, 200, JSON.stringify(log));
      assert.deepEqual(log.json.records, []);
    });

    test('enroll(): another computer gets its own device; this PC\'s machineId and a second binding are refused', async () => {
      await assert.rejects(pc.enroll({ machineId: PC_ID, name: 'X' }), { code: 'E_FORBIDDEN', message: 'that is this PC' });
      await assert.rejects(pc.enroll({ machineId: PC_ID, name: 'X', deviceId: D1 }), { code: 'E_FORBIDDEN' });
      await assert.rejects(pc.enroll({ machineId: 'bad id!', name: 'X' }), { code: 'E_BADPARAM' });
      await assert.rejects(pc.enroll({ machineId: LAP_ID, name: '\u0007' }), { code: 'E_BADPARAM' });
      const e = await pc.enroll({ machineId: LAP_ID, name: 'LAPTOP-TEST', deviceId: D1 });
      assert.match(e.id, SYNC_ID_RE);
      assert.match(e.secret, SYNC_SECRET_RE);
      assert.notEqual(e.id, pc.state().dev);
      assert.equal(e.url, backend.http);
      assert.match(e.epoch, /^[0-9a-f]{16}$/);
      assert.ok(secrets.includes(e.secret), 'the enrolled secret is registered for redaction');
      // RV5: the paired device D1 is bound to LAP_ID; another machineId from it, or LAP_ID from D2, is refused.
      await assert.rejects(pc.enroll({ machineId: OTHER_ID, name: 'X', deviceId: D1 }), { code: 'E_FORBIDDEN', message: 'that computer is already set up for Upload/Get' });
      await assert.rejects(pc.enroll({ machineId: LAP_ID, name: 'X', deviceId: D2 }), { code: 'E_FORBIDDEN', message: 'that computer is already set up for Upload/Get' });
      // "Set up again" from the same device: the same relay device, a new secret.
      const again = await pc.enroll({ machineId: LAP_ID, name: 'LAPTOP-TEST', deviceId: D1 });
      assert.equal(again.id, e.id);
      assert.notEqual(again.secret, e.secret);
      lapCred = again;
      const j = JSON.parse(fs.readFileSync(path.join(dir, 'sync.json'), 'utf8'));
      assert.deepEqual(j.enrolled, { [D1]: LAP_ID });
      const list = await pc.devices();
      assert.equal(list.length, 2);
      const me = list.find((d) => d.you);
      assert.equal(me.id, pc.state().dev);
      assert.equal(me.machineId, PC_ID);
      const lapRow = list.find((d) => d.id === e.id);
      assert.deepEqual({ machineId: lapRow.machineId, name: lapRow.name, you: lapRow.you, removable: lapRow.removable }, { machineId: LAP_ID, name: 'LAPTOP-TEST', you: false, removable: true });
    });

    test('set(): the laptop uses the enrolled credential', async () => {
      lap = createSyncNet({
        configDir: lapDir,
        machineId: LAP_ID,
        hostname: 'LAPTOP-TEST',
        log: lapLog.log,
        getRelay: () => null,
        onState: (s) => lapStates.push(s),
        onSecret: (s) => {
          secrets.push(s);
          lapLog.ring.addSecret(s);
        },
      });
      cleanups.push(() => lap.dispose());
      await assert.rejects(lap.set({ ...lapCred, url: 'http://pc.example.com' }), { code: 'E_BADPARAM' });
      await assert.rejects(lap.set({ ...lapCred, id: 'x' }), { code: 'E_BADPARAM' });
      await assert.rejects(lap.set({ ...lapCred, secret: 'short' }), { code: 'E_BADPARAM' });
      const s = await lap.set({ url: lapCred.url, id: lapCred.id, secret: lapCred.secret });
      assert.equal(s.state, 'ok');
      assert.equal(s.how, 'enrolled');
      assert.equal(s.dev, lapCred.id);
      assert.equal(JSON.parse(fs.readFileSync(path.join(lapDir, 'sync.json'), 'utf8')).how, 'enrolled');
      const r = await lap.request({ method: 'GET', path: '/sync/v1/usage' });
      assert.equal(r.status, 200);
      assert.equal(r.json.you, lapCred.id);
      // Without the relay key the laptop may remove only itself (the relay allows nothing else).
      const rows = await lap.devices();
      assert.deepEqual(rows.map((d) => [d.id === lapCred.id, d.removable]).sort(), [[false, false], [true, true]]);
      await assert.rejects(lap.remove(pc.state().dev), { code: 'E_FORBIDDEN', message: 'remove it on the PC that has your relay key' });
    });

    test('a removed device gets 401 at once: state "revoked" and onState', async () => {
      await pc.remove(lapCred.id);
      const r = await lap.request({ method: 'GET', path: '/sync/v1/usage' });
      assert.equal(r.status, 401);
      assert.equal(lap.state().state, 'revoked');
      assert.equal(lapStates.at(-1).state, 'revoked');
      assert.equal(lapStates.at(-1).dev, '');
      await assert.rejects(lap.set({ url: lapCred.url, id: lapCred.id, secret: lapCred.secret }), { code: 'E_SYNC_OFFLINE' });
      assert.deepEqual((await pc.devices()).map((d) => d.id), [pc.state().dev]);
      await assert.rejects(pc.remove(lapCred.id), (err) => err.code === 'E_NOTFOUND' || err.code === 'E_RELAY');
    });

    test('probeSize(): one object of limits.obj bytes goes through', async () => {
      assert.equal(await pc.probeSize(), 'ok');
    });

    test('the logs never contain a secret or the relay key', () => {
      assert.ok(pcLog.raw.length > 0 && pcLog.raw.some((l) => /sync device created for LAPTOP-TEST/.test(l)));
      for (const lines of [pcLog.raw, lapLog.raw, pcLog.ring.entries().map((e) => e.msg), lapLog.ring.entries().map((e) => e.msg)]) {
        const text = lines.join('\n');
        for (const s of secrets) assert.ok(!text.includes(s), 'a sync secret was logged');
        assert.ok(!text.includes(backend.key), 'the relay key was logged');
      }
    });
  });
}

contract('a stand-in relay 1.2', () => standIn());
contract('the real relay 1.2', () => realRelay(), REAL_SKIP);

// ------------------------------------------------------------------------------------------------
// Stand-in only: what needs a controllable server
// ------------------------------------------------------------------------------------------------

describe('syncNet ⇄ stand-in: queue, deadlines, errors, relay versions', () => {
  /** A PC registered on a fresh stand-in. */
  async function registered(opts = {}, relayOpts = {}) {
    const s = await standIn(relayOpts);
    const states = [];
    const net = createSyncNet({ configDir: tmpDir('tp-syncnet-'), machineId: PC_ID, hostname: 'PC', getRelay: () => s.relay, onState: (x) => states.push(x), ...opts });
    cleanups.push(() => net.dispose());
    assert.equal((await net.ensure()).state, 'ok');
    return { s, net, states };
  }

  test('at most 4 requests in flight, the rest in FIFO order', async () => {
    const { s, net } = await registered();
    s.hold = (m, p) => m === 'GET' && p.startsWith('/sync/v1/obj/');
    const ids = Array.from({ length: 7 }, () => hex(32));
    const all = ids.map((id) => net.request({ method: 'GET', path: `/sync/v1/obj/${id}` }));
    await waitFor(() => s.held.length === 4, 5000, 'four held requests');
    await delay(150);
    assert.equal(s.held.length, 4, 'the fifth waits in the engine');
    assert.equal(s.maxActive, 4);
    // One answer frees one slot: the queued requests leave in arrival order.
    for (const next of ids.slice(4)) {
      s.held.shift()();
      await waitFor(() => s.held.length === 4, 5000, 'the next queued request');
      assert.equal(s.requests.at(-1).path, `/sync/v1/obj/${next}`);
      assert.equal(s.maxActive, 4);
    }
    s.hold = null;
    s.release();
    const res = await Promise.all(all);
    for (const r of res) assert.equal(r.status, 404);
    assert.equal(s.maxActive, 4);
    // Every request carried the credential and Content-Length for bodies.
    const put = await net.request({ method: 'PUT', path: `/sync/v1/obj/${hex(32)}`, b64: Buffer.from('x').toString('base64') });
    assert.equal(put.status, 201);
    const last = s.requests.at(-1);
    assert.match(last.auth, /^TP-Sync s_[0-9a-f]{24}\.[A-Za-z0-9_-]{43}$/);
    assert.equal(last.type, 'application/octet-stream');
    assert.equal(last.length, '1');
  });

  test('a request still queued at its deadline is answered "timeout" and never sent (RV26)', async () => {
    let clock = 1_000_000;
    const { s, net } = await registered({ now: () => clock, maxInflight: 1 });
    s.hold = (m, p) => m === 'GET' && p.startsWith('/sync/v1/obj/');
    const first = net.request({ method: 'GET', path: `/sync/v1/obj/${hex(32)}` });
    await waitFor(() => s.held.length === 1, 5000, 'the first request at the relay');
    const usageBefore = s.requests.filter((r) => r.path === '/sync/v1/usage').length;
    const queued = net.request({ method: 'GET', path: '/sync/v1/usage' });
    clock += 61_000; // the queued request has waited longer than 60 s
    s.hold = null;
    s.release();
    assert.equal((await first).status, 404);
    assert.deepEqual(await queued, { status: 0, e: 'timeout' });
    await delay(100);
    assert.equal(s.requests.filter((r) => r.path === '/sync/v1/usage').length, usageBefore, 'never sent');
  });

  test('a real deadline: a hanging relay is answered "timeout" (status 0) after timeoutMs', async () => {
    const { s, net } = await registered({ timeoutMs: 300 });
    s.hold = (m, p) => p === '/sync/v1/ack';
    const t0 = Date.now();
    const r = await net.request({ method: 'POST', path: '/sync/v1/ack', json: { acks: [] } });
    assert.deepEqual(r, { status: 0, e: 'timeout' });
    assert.ok(Date.now() - t0 < 3000);
    s.hold = null;
    s.release();
  });

  test('JSON error answers keep their body (E_STALE lastDseq); the queue is bounded', async () => {
    const { net } = await registered();
    const r = await net.request({ method: 'POST', path: '/sync/v1/log', json: { records: [] } });
    assert.equal(r.status, 409);
    assert.deepEqual({ code: r.json.code, lastDseq: r.json.lastDseq }, { code: 'E_STALE', lastDseq: 41 });
    assert.equal(net.state().state, 'ok', 'a 409 changes nothing');
    const big = await net.request({ method: 'POST', path: '/sync/v1/log', json: { x: 'y'.repeat(1.2 * 1024 * 1024) } });
    assert.deepEqual(big, { status: 0, e: 'request too large' });
    const bigBin = await net.request({ method: 'PUT', path: `/sync/v1/obj/${hex(32)}`, b64: crypto.randomBytes(1024 * 1024 + 70 * 1024).toString('base64') });
    assert.deepEqual(bigBin, { status: 0, e: 'request too large' });
  });

  test('network errors are status 0 (and the state turns "unreachable"); no credential → "nocred"', async () => {
    const s = await standIn();
    const dir = tmpDir('tp-syncnet-neterr-');
    const net = createSyncNet({ configDir: dir, machineId: PC_ID, getRelay: () => s.relay });
    cleanups.push(() => net.dispose());
    assert.equal((await net.ensure()).state, 'ok');
    await s.stop();
    const r = await net.request({ method: 'GET', path: '/sync/v1/usage' });
    assert.equal(r.status, 0);
    assert.equal(typeof r.e, 'string');
    assert.ok(r.e.length > 0 && r.e !== 'timeout', r.e);
    assert.equal(r.code, undefined);
    assert.equal(net.state().state, 'unreachable');

    const none = createSyncNet({ configDir: tmpDir('tp-syncnet-none-'), machineId: PC_ID, getRelay: () => null });
    cleanups.push(() => none.dispose());
    assert.deepEqual(await none.request({ method: 'GET', path: '/sync/v1/usage' }), { status: 0, e: 'no sync credential', code: 'nocred' });
    assert.equal(none.state().state, 'none');
    await assert.rejects(none.devices(), { code: 'E_SYNC_NOSERVER' });
    await assert.rejects(none.enroll({ machineId: LAP_ID, name: 'L' }), { code: 'E_SYNC_NOSERVER' });
    assert.equal(await none.probeSize(), 'failed');
  });

  test('a relay without /sync/v1 is "old"; sync turned off on the relay is "off"', async () => {
    const old = await standIn({ mode: 'old' });
    const a = createSyncNet({ configDir: tmpDir('tp-syncnet-old-'), machineId: PC_ID, getRelay: () => old.relay });
    cleanups.push(() => a.dispose());
    assert.equal((await a.ensure()).state, 'old');
    const off = await standIn({ mode: 'off' });
    const b = createSyncNet({ configDir: tmpDir('tp-syncnet-off-'), machineId: PC_ID, getRelay: () => off.relay });
    cleanups.push(() => b.dispose());
    assert.equal((await b.ensure()).state, 'off');
    // A registered PC whose relay is downgraded / turned off later.
    const { s, net } = await registered();
    s.mode = 'old';
    assert.equal((await net.request({ method: 'GET', path: '/sync/v1/usage' })).status, 404);
    assert.equal(net.state().state, 'old');
    s.mode = 'off';
    const r = await net.request({ method: 'GET', path: '/sync/v1/usage' });
    assert.equal(r.status, 503);
    assert.equal(r.json.code, 'E_SYNC_OFF');
    assert.equal(net.state().state, 'off');
    s.mode = 'sync';
    assert.equal((await net.probe()).state, 'ok');
  });

  test('probeSize(): a proxy that refuses 1 MiB bodies → "too-big"', async () => {
    const { net } = await registered({}, { maxObj: 65536 });
    assert.equal(await net.probeSize(), 'too-big');
  });

  test('sync.json: a damaged file is moved aside; forget() renames it; a credential for another relay is replaced', async () => {
    const dir = tmpDir('tp-syncnet-file-');
    const file = path.join(dir, 'sync.json');
    fs.writeFileSync(file, '{"v":1,"url":"https://pc.example.com","id":"nope"}');
    const errors = [];
    const s = await standIn();
    const net = createSyncNet({ configDir: dir, machineId: PC_ID, getRelay: () => s.relay, log: { info() {}, warn() {}, debug() {}, error: (m) => errors.push(m) } });
    cleanups.push(() => net.dispose());
    assert.equal(net.state().state, 'none');
    assert.ok(fs.existsSync(`${file}.corrupt`));
    assert.match(errors.join('\n'), /damaged/);
    assert.equal((await net.ensure()).state, 'ok');
    const first = JSON.parse(fs.readFileSync(file, 'utf8')).id;

    // relay.json now names another relay: the PC registers there (its old credential was made with the key).
    const s2 = await standIn({ key: s.key });
    const moved = createSyncNet({ configDir: dir, machineId: PC_ID, getRelay: () => s2.relay });
    cleanups.push(() => moved.dispose());
    assert.equal(moved.state().url, s.http, 'loaded the stored credential');
    const st = await moved.ensure();
    assert.equal(st.state, 'ok');
    assert.equal(st.url, s2.http);
    assert.notEqual(JSON.parse(fs.readFileSync(file, 'utf8')).id, first);

    assert.equal(moved.forget().state, 'none');
    assert.ok(!fs.existsSync(file));
    assert.ok(fs.existsSync(`${file}.removed`));
    assert.deepEqual(moved.state().limits, { ...DEFAULT_LIMITS });
  });

  test('the relay key is never sent to a server other than relay.json\'s own', async () => {
    // A: the server this computer was enrolled on (by another PC). B: the relay of this PC's relay.json.
    const a = await standIn();
    const b = await standIn();
    const owner = createSyncNet({ configDir: tmpDir('tp-syncnet-owner-'), machineId: OTHER_ID, getRelay: () => a.relay });
    cleanups.push(() => owner.dispose());
    assert.equal((await owner.ensure()).state, 'ok');
    const cred = await owner.enroll({ machineId: PC_ID, name: 'PC' });
    const pc = createSyncNet({ configDir: tmpDir('tp-syncnet-twokeys-'), machineId: PC_ID, getRelay: () => b.relay });
    cleanups.push(() => pc.dispose());
    assert.equal((await pc.set(cred)).state, 'ok');
    assert.equal((await pc.ensure()).url, a.http, 'an enrolled credential is kept');
    const rows = await pc.devices();
    assert.deepEqual(rows.find((d) => !d.you).removable, false, 'not removable with a key that belongs to another relay');
    await assert.rejects(pc.remove(owner.state().dev), { code: 'E_FORBIDDEN' });
    assert.ok(!a.requests.some((r) => r.auth === `Bearer ${b.key}`), 'B\'s key never reached A');
    assert.equal(b.requests.length, 0);
    // B's control socket pushes nothing about A: the services must keep polling A.
    pc.setPush(true);
    assert.equal(pc.state().push, false);
    owner.setPush(true);
    assert.equal(owner.state().push, true);
  });

  test('a registration first still counts against the request deadline (RV26)', async () => {
    let clock = 7_000_000;
    const s = await standIn();
    s.hold = (m, p) => m === 'POST' && p === '/sync/v1/devices';
    const net = createSyncNet({ configDir: tmpDir('tp-syncnet-regdl-'), machineId: PC_ID, getRelay: () => s.relay, now: () => clock });
    cleanups.push(() => net.dispose());
    const pending = net.request({ method: 'GET', path: '/sync/v1/usage' });
    await waitFor(() => s.held.length === 1, 5000, 'the registration at the relay');
    clock += 61_000;
    s.hold = null;
    s.release();
    assert.deepEqual(await pending, { status: 0, e: 'timeout' });
    await delay(100);
    // Registered (the probe after it is the engine's own), but the services' request was never sent.
    assert.equal(net.state().state, 'ok');
    assert.equal(s.requests.filter((r) => r.path === '/sync/v1/usage').length, 1);
  });

  test('unreachable: checked again in the background until the server answers', async () => {
    const { s, net, states } = await registered({ retryMs: 150 });
    s.mode = 'busy';
    assert.equal((await net.probe()).state, 'unreachable');
    s.mode = 'sync';
    await waitFor(() => net.state().state === 'ok', 5000, 'the background re-check');
    assert.equal(states.at(-1).state, 'ok');
    assert.equal(states.at(-1).dev, net.state().dev);
  });

  test('enroll(): overlapping calls for one paired device cannot both pass the binding (RV5)', async () => {
    const { s, net } = await registered();
    s.hold = (m, p) => m === 'POST' && p === '/sync/v1/devices';
    const first = net.enroll({ machineId: LAP_ID, name: 'L', deviceId: D1 });
    await waitFor(() => s.held.length === 1, 5000, 'the first enrolment at the relay');
    await assert.rejects(net.enroll({ machineId: OTHER_ID, name: 'O', deviceId: D1 }), { code: 'E_BUSY' });
    await assert.rejects(net.enroll({ machineId: LAP_ID, name: 'L', deviceId: D2 }), { code: 'E_BUSY' });
    s.hold = null;
    s.release();
    assert.match((await first).id, SYNC_ID_RE);
    await assert.rejects(net.enroll({ machineId: OTHER_ID, name: 'O', deviceId: D1 }), { code: 'E_FORBIDDEN' });
    await assert.rejects(net.enroll({ machineId: LAP_ID, name: 'L', deviceId: D2 }), { code: 'E_FORBIDDEN' });
  });

  test('registration retries: 30 s after a refusal (unless forced), 2 s after "busy"; dispose answers what waits', async () => {
    let clock = 5_000_000;
    const s = await standIn({ mode: 'off' });
    const net = createSyncNet({ configDir: tmpDir('tp-syncnet-retry-'), machineId: PC_ID, getRelay: () => s.relay, now: () => clock });
    cleanups.push(() => net.dispose());
    assert.equal((await net.ensure()).state, 'off');
    s.mode = 'sync';
    clock += 20_000;
    assert.equal((await net.ensure()).state, 'off', 'not asked again within 30 s');
    assert.equal((await net.ensure({ force: true })).state, 'ok', 'unless forced (the user pressed "Set up again")');

    const busy = await standIn({ mode: 'busy' });
    const b = createSyncNet({ configDir: tmpDir('tp-syncnet-busy-'), machineId: PC_ID, getRelay: () => busy.relay, now: () => clock });
    cleanups.push(() => b.dispose());
    const first = await b.ensure();
    assert.equal(first.state, 'unreachable');
    assert.match(first.detail, /busy/);
    busy.mode = 'sync';
    assert.equal((await b.ensure()).state, 'unreachable', 'not within 2 s');
    clock += 2001;
    assert.equal((await b.ensure()).state, 'ok', 'asked again after 2 s');

    s.hold = () => true;
    const waiting = net.request({ method: 'GET', path: '/sync/v1/usage' });
    await waitFor(() => s.held.length === 1, 5000, 'a held request');
    net.dispose();
    assert.equal((await waiting).status, 0);
    assert.deepEqual(await net.request({ method: 'GET', path: '/sync/v1/usage' }), { status: 0, e: 'engine shutting down' });
  });
});
