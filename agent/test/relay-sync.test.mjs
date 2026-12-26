// Relay 1.2 (relay/sync.js + the hooks in relay/server.js): /sync/v1, the encrypted Upload/Get storage
// (PROTOCOL.md §10.16, m4-spec §8 and §14.1). Spawns the REAL relay like relay-multi.test.mjs: a temp
// RELAY_DATA, an explicit free PORT, an empty RELAY_DEFAULT_MACHINE, SYNC_QUOTA_MB=2, SYNC_SWEEP_MS=200 (a
// developer's relay/.env must not leak in), raw HTTP requests and stand-in agents written with `ws`.
// The relay never sees plaintext, so the bodies and objects here are random bytes.
// Run: node --test test/relay-sync.test.mjs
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
const ID_A = '01SYNCRELAY0000000000000A';
const ID_B = '01SYNCRELAY0000000000000B';
const ID_L = '01SYNCRELAY0000000000000L';
const ID_X = '01SYNCRELAY0000000000000X';
const DEV_RE = /^s_[0-9a-f]{24}$/;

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
async function waitFor(fn, ms = 8000, what = 'condition') {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(25);
  }
}

/** Spawns relay/server.js; {url, http, port, data, sync, web, out(), exited, stop()}. */
async function startRelay({ data, web, env = {}, port, expectExit = false } = {}) {
  const p = port ?? await freePort();
  const dataDir = data ?? path.join(tmpDir('tp-relay-sync-'), 'data');
  let webRoot = web;
  if (!webRoot) {
    webRoot = tmpDir('tp-relay-sync-web-');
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
      SYNC_SWEEP_MS: '200',
      SYNC_MAX_DEVICES: '',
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
    web: webRoot,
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
  if (expectExit) return relay;
  await waitFor(() => {
    if (child.exitCode !== null) throw new Error(`relay exited (${child.exitCode}):\n${out}`);
    return /sync: (ready|off)/.test(out);
  }, 10_000, `the relay to start\n${out}`);
  return relay;
}

/**
 * One HTTP request on its own connection. `json` → a JSON body; `body` → raw bytes. Every request carries an
 * X-Forwarded-For (the relay trusts it from loopback) so the per-address limits stay apart between tests.
 * Answered {status, headers, buf, json}. The relay answers a refused upload (507,
 * 413, …) without reading its body and drops the connection (sync.js "never drain it"), so the client's own
 * write may fail with ECONNRESET / EPIPE before the answer is read (seen on macOS runners). Such an answer
 * does not depend on the attempt: a request with a body is then sent again, at most 3 times in all.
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
    if (payload && h['Content-Length'] === undefined && h['Transfer-Encoding'] === undefined) h['Content-Length'] = payload.length;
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

/**
 * Sends only the headers (never a body byte) and resolves with the answer: {status, json, closed} where `closed`
 * resolves when the relay drops the connection.
 */
function headersOnly(relay, method, p, headers) {
  return new Promise((resolve, reject) => {
    const r = http.request({ host: '127.0.0.1', port: relay.port, method, path: p, headers: { 'X-Forwarded-For': '198.51.100.2', ...headers }, agent: false });
    let socketClosed = null;
    r.on('socket', (s) => { socketClosed = new Promise((ok) => s.once('close', ok)); });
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
        resolve({ status: res.statusCode, headers: res.headers, json: j, closed: socketClosed, req: r });
      });
      res.on('error', () => {});
    });
    r.once('error', reject);
    r.flushHeaders();
  });
}

const devAuth = (d) => `TP-Sync ${d.id}.${d.secret}`;
const randId = () => crypto.randomBytes(32).toString('hex');
const randTag = () => crypto.randomBytes(16).toString('hex');
const randBody = (n = 48) => crypto.randomBytes(n).toString('base64url');
const objFile = (relay, id) => path.join(relay.sync, 'obj', id.slice(0, 2), id);

async function register(relay, machineId, name = machineId.slice(-6), auth = KEY_AUTH, extra = {}) {
  const r = await request(relay, 'POST', '/sync/v1/devices', { auth, json: { machineId, name, ...extra } });
  assert.equal(r.status, 201, JSON.stringify(r.json));
  return { id: r.json.id, secret: r.json.secret, machineId, epoch: r.json.epoch, limits: r.json.limits };
}
const put = (relay, dev, id, bytes) => request(relay, 'PUT', `/sync/v1/obj/${id}`, { auth: devAuth(dev), body: bytes, headers: { 'Content-Type': 'application/octet-stream' } });
const have = (relay, dev, ids) => request(relay, 'POST', '/sync/v1/obj/have', { auth: devAuth(dev), json: { ids } });
const postLog = (relay, dev, records) => request(relay, 'POST', '/sync/v1/log', { auth: devAuth(dev), json: { records } });
const usage = async (relay, dev) => (await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(dev) })).json;
async function getLog(relay, dev, tags, { since = 0, limit } = {}) {
  const q = new URLSearchParams();
  for (const t of tags) q.append('tag', t);
  q.set('since', String(since));
  if (limit !== undefined) q.set('limit', String(limit));
  const r = await request(relay, 'GET', `/sync/v1/log?${q}`, { auth: devAuth(dev) });
  assert.equal(r.status, 200, r.buf.toString());
  return r.json;
}
const rec = (dseq, tags, objs = [], body = randBody()) => ({ dseq, tags, objs, body });
const parsed = (log) => log.records.map((l) => (typeof l === 'string' ? JSON.parse(l) : l));

/** Every file under `dir` with its size ("rel size"), for "nothing was written" checks. */
function listing(dir) {
  const out = [];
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
        out.push(`${r}/`);
        walk(path.join(d, e.name), r);
      } else {
        out.push(`${r} ${fs.statSync(path.join(d, e.name)).size}`);
      }
    }
  };
  walk(dir, '');
  return out.sort();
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

test('1 register with the key and with a device; upsert keeps the id and kills the old secret; failures are limited per address', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const health = JSON.parse((await request(relay, 'GET', '/healthz')).buf.toString());
  assert.equal(health.sync, 1);
  assert.equal(health.relay, '1.5.0');

  const a = await register(relay, ID_A, 'DESKTOP-A');
  assert.match(a.id, DEV_RE);
  assert.match(a.secret, /^[A-Za-z0-9_-]{43}$/);
  assert.match(a.epoch, /^[0-9a-f]{16}$/);
  assert.deepEqual(a.limits, { obj: MiB, log: 65536, have: 1024, records: 64, objs: 256 });
  // A device may register another computer (enrolment by a paired PC).
  const l = await register(relay, ID_L, 'LAPTOP', devAuth(a));
  assert.notEqual(l.id, a.id);
  const list = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json;
  assert.equal(list.you, a.id);
  assert.equal(list.devices.length, 2);
  assert.equal(list.devices.find((d) => d.id === l.id).createdBy, a.id);
  assert.equal(list.devices.find((d) => d.id === a.id).createdBy, 'key');
  assert.ok(list.devices.every((d) => !('secretHash' in d) && !('secret' in d)), 'no secret material is listed');
  assert.equal((await request(relay, 'GET', '/sync/v1/devices', { auth: KEY_AUTH })).json.you, undefined);

  // Upsert by machineId: same id, the old secret is dead at once.
  const a2 = await register(relay, ID_A, 'DESKTOP-A');
  assert.equal(a2.id, a.id);
  assert.notEqual(a2.secret, a.secret);
  const old = await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a) });
  assert.equal(old.status, 401);
  assert.equal(old.json.code, 'E_AUTH');
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a2) })).status, 200);
  // The relay key is for registration only.
  const keyUsage = await request(relay, 'GET', '/sync/v1/usage', { auth: KEY_AUTH });
  assert.equal(keyUsage.status, 403);
  assert.equal(keyUsage.json.code, 'E_FORBIDDEN');

  // 10 bad credentials from one address, then 429 for everything from there; another address is unaffected.
  const badIp = '203.0.113.50';
  const bads = [
    devAuth({ id: a2.id, secret: 'x'.repeat(43) }),
    devAuth({ id: 's_000000000000000000000000', secret: a2.secret }),
    'Bearer not-the-key',
    `TP-Sync ${a2.id}`,
    'Basic abc',
  ];
  for (let i = 0; i < 10; i++) {
    const r = await request(relay, 'GET', '/sync/v1/usage', { auth: bads[i % bads.length], ip: badIp });
    assert.equal(r.status, 401, `attempt ${i + 1}`);
    assert.equal(r.json.code, 'E_AUTH');
  }
  const blocked = await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a2), ip: badIp });
  assert.equal(blocked.status, 429);
  assert.equal(blocked.json.code, 'E_RATE');
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a2), ip: '203.0.113.51' })).status, 200);
  // The PC's control socket (relay key, its own limiter) still connects from that address.
  const pc = await agent(relay, ID_A, badIp);
  assert.equal(pc.hello.machine, ID_A);
});

test('2 have → PUT → have; PUT twice; GET; 411 and 413 before any body byte', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const id = randId();
  const bytes = crypto.randomBytes(5000);
  assert.deepEqual((await have(relay, a, [id])).json, { ok: true, missing: [id] });
  const p1 = await put(relay, a, id, bytes);
  assert.equal(p1.status, 201);
  assert.deepEqual(p1.json, { ok: true, stored: true });
  assert.deepEqual((await have(relay, a, [id])).json, { ok: true, missing: [] });
  const p2 = await put(relay, a, id, crypto.randomBytes(5000));
  assert.equal(p2.status, 200);
  assert.deepEqual(p2.json, { ok: true, stored: false });
  const g = await request(relay, 'GET', `/sync/v1/obj/${id}`, { auth: devAuth(a) });
  assert.equal(g.status, 200);
  assert.equal(g.headers['content-type'], 'application/octet-stream');
  assert.equal(g.headers['cache-control'], 'no-store');
  assert.ok(g.buf.equals(bytes), 'the first copy wins');
  assert.equal((await request(relay, 'GET', `/sync/v1/obj/${randId()}`, { auth: devAuth(a) })).status, 404);
  assert.equal((await usage(relay, a)).used, 5000);
  assert.equal(fs.statSync(objFile(relay, id)).size, 5000);
  assert.deepEqual(fs.readdirSync(path.join(relay.sync, 'tmp')), [], 'no part file is left behind');

  // No Content-Length (a chunked body) → 411.
  const chunked = await request(relay, 'PUT', `/sync/v1/obj/${randId()}`, { auth: devAuth(a), body: Buffer.alloc(10), headers: { 'Transfer-Encoding': 'chunked' } });
  assert.equal(chunked.status, 411);
  assert.equal(chunked.json.code, 'E_LENGTH');
  // Over SYNC_MAX_OBJ: refused from the headers, the body is never read and the connection is dropped.
  const big = await headersOnly(relay, 'PUT', `/sync/v1/obj/${randId()}`, { Authorization: devAuth(a), 'Content-Length': String(MiB + 1) });
  assert.equal(big.status, 413);
  assert.equal(big.json.code, 'E_TOOBIG');
  assert.equal(big.headers.connection, 'close');
  await Promise.race([big.closed, delay(3000).then(() => { throw new Error('the relay kept the connection open'); })]);
  // Ids are 64 lowercase hex characters.
  assert.equal((await put(relay, a, randId().toUpperCase(), Buffer.alloc(10))).status, 400);
  assert.equal((await have(relay, a, ['x'])).status, 400);
});

test('3 log: missing objects, consecutive seqs, an exact retry, an older dseq, dseqs inside a batch', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const t = randTag();
  const id = randId();
  const missing = await postLog(relay, a, [rec(1, [t], [id])]);
  assert.equal(missing.status, 409);
  assert.equal(missing.json.code, 'E_MISSING');
  assert.deepEqual(missing.json.missing, [id]);
  assert.equal((await put(relay, a, id, crypto.randomBytes(100))).status, 201);

  const batch = [rec(1, [t], [id]), rec(2, [t]), rec(3, [t], [id])];
  const ok = await postLog(relay, a, batch);
  assert.equal(ok.status, 200, JSON.stringify(ok.json));
  const { seqs } = ok.json;
  assert.equal(seqs.length, 3);
  assert.deepEqual(seqs, [seqs[0], seqs[0] + 1, seqs[0] + 2]);
  assert.equal(ok.json.head, seqs[2]);
  assert.ok(seqs[0] >= Date.now() - 60_000, 'seq = max(head + 1, now)');
  assert.equal(ok.json.dup, undefined);

  const retry = await postLog(relay, a, batch);
  assert.equal(retry.status, 200);
  assert.deepEqual(retry.json.seqs, seqs);
  assert.equal(retry.json.dup, true);

  const stale = await postLog(relay, a, [rec(2, [t])]);
  assert.equal(stale.status, 409);
  assert.equal(stale.json.code, 'E_STALE');
  assert.equal(stale.json.lastDseq, 3);

  for (const bad of [[rec(5, [t]), rec(5, [t])], [rec(7, [t]), rec(6, [t])]]) {
    const r = await postLog(relay, a, bad);
    assert.equal(r.status, 400, JSON.stringify(bad.map((x) => x.dseq)));
    assert.equal(r.json.code, 'E_BADREQ');
  }
  for (const bad of [rec(0, [t]), rec(8, []), rec(8, [t, t]), rec(8, ['X'.repeat(32)]), rec(8, [t], ['nope']), rec(8, [t], [], 'not base64url!'), rec(8, [t], [], 'a'.repeat(65_537))]) {
    assert.equal((await postLog(relay, a, [bad])).status, 400);
  }
  assert.equal((await postLog(relay, a, [])).status, 400);
  assert.equal((await postLog(relay, a, Array.from({ length: 65 }, (_, i) => rec(100 + i, [t])))).status, 400);
  const next = await postLog(relay, a, [rec(4, [t])]);
  assert.equal(next.status, 200);
  assert.ok(next.json.seqs[0] > seqs[2], "seqs only grow");
});

test('4 GET log: a record with two tags once; limit/more/next; seen follows ack; the stored line', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const b = await register(relay, ID_B);
  const t1 = randTag();
  const t2 = randTag();
  const first = rec(1, [t1, t2]);
  const r1 = await postLog(relay, a, [first]);
  assert.equal(r1.status, 200);
  const both = await getLog(relay, b, [t1, t2]);
  assert.equal(both.records.length, 1, 'a record under two tags comes once');
  assert.equal(both.more, false);
  assert.equal(both.next, r1.json.seqs[0]);
  assert.match(both.epoch, /^[0-9a-f]{16}$/);
  const line = parsed(both)[0];
  assert.deepEqual(Object.keys(line), ['seq', 'at', 'dev', 'dseq', 'tags', 'objs', 'bytes', 'body']);
  assert.equal(line.dev, a.id, 'dev comes from the credential');
  assert.equal(line.dseq, 1);
  assert.deepEqual(line.tags, [t1, t2]);
  assert.equal(line.body, first.body);
  assert.equal(typeof both.records[0], 'object');

  const more = await postLog(relay, a, [2, 3, 4, 5, 6].map((d) => rec(d, [t1])));
  assert.equal(more.status, 200);
  const all = [];
  let since = 0;
  for (let round = 0; round < 10; round++) {
    const page = await getLog(relay, b, [t1], { since, limit: 2 });
    all.push(...parsed(page));
    assert.ok(page.records.length <= 2);
    if (!page.more) break;
    since = page.next;
  }
  assert.deepEqual(all.map((x) => x.dseq), [1, 2, 3, 4, 5, 6]);
  assert.deepEqual(all.map((x) => x.seq), [r1.json.seqs[0], ...more.json.seqs]);
  const tail = await getLog(relay, b, [t1], { since: more.json.seqs[2] });
  assert.deepEqual(parsed(tail).map((x) => x.dseq), [5, 6]);
  assert.equal(tail.head, more.json.seqs[4]);
  assert.deepEqual((await getLog(relay, b, [randTag()])).records, []);

  // seen: B's ack is visible to A; acks keep the maximum.
  assert.deepEqual((await getLog(relay, a, [t1])).seen, {});
  const ack = (seq) => request(relay, 'POST', '/sync/v1/ack', { auth: devAuth(b), json: { acks: [{ tag: t1, seq }] } });
  assert.equal((await ack(more.json.seqs[1])).status, 200);
  assert.equal((await getLog(relay, a, [t1])).seen[b.id], more.json.seqs[1]);
  await ack(1);
  assert.equal((await getLog(relay, a, [t1, t2])).seen[b.id], more.json.seqs[1]);
  assert.deepEqual((await getLog(relay, a, [t2])).seen, {});

  for (const q of ['', '?tag=xyz', `?tag=${t1}&since=-1`, `?tag=${t1}&limit=501`, `?tag=${t1}&limit=0`, `?${Array.from({ length: 17 }, () => `tag=${randTag()}`).join('&')}`]) {
    assert.equal((await request(relay, 'GET', `/sync/v1/log${q}`, { auth: devAuth(a) })).status, 400, q);
  }
});

test('5 quota and free-disk floor → 507; reset with the right epoch frees space and changes it, a stale one is refused', { skip: SKIP }, async () => {
  const relay = await startRelay(); // SYNC_QUOTA_MB=2
  const a = await register(relay, ID_A);
  const t = randTag();
  const ids = [randId(), randId(), randId()];
  assert.equal((await put(relay, a, ids[0], crypto.randomBytes(MiB))).status, 201);
  assert.equal((await put(relay, a, ids[1], crypto.randomBytes(MiB))).status, 201);
  const full = await put(relay, a, ids[2], crypto.randomBytes(MiB));
  assert.equal(full.status, 507);
  assert.equal(full.json.code, 'E_FULL');
  assert.equal(full.json.quota, 2 * MiB);
  assert.equal(full.json.used, 2 * MiB);
  assert.equal(full.json.ttlDays, 30);
  const logFull = await postLog(relay, a, [rec(1, [t], [ids[0]])]);
  assert.equal(logFull.status, 507);
  const u = await usage(relay, a);
  assert.equal(u.full, true);
  assert.equal(u.used, 2 * MiB);

  const stale = await request(relay, 'POST', '/sync/v1/reset', { auth: devAuth(a), json: { epoch: '0'.repeat(16) } });
  assert.equal(stale.status, 409);
  assert.equal(stale.json.code, 'E_STALE');
  const reset = await request(relay, 'POST', '/sync/v1/reset', { auth: devAuth(a), json: { epoch: u.epoch } });
  assert.equal(reset.status, 200);
  assert.match(reset.json.epoch, /^[0-9a-f]{16}$/);
  assert.notEqual(reset.json.epoch, u.epoch);
  const after = await usage(relay, a);
  assert.equal(after.epoch, reset.json.epoch);
  assert.equal(after.used, 0);
  assert.equal(after.full, false);
  assert.deepEqual((await have(relay, a, ids)).json.missing, ids);
  assert.equal((await put(relay, a, ids[2], crypto.randomBytes(MiB))).status, 201);
  // The relay key may reset too.
  const byKey = await request(relay, 'POST', '/sync/v1/reset', { auth: KEY_AUTH, json: { epoch: after.epoch } });
  assert.equal(byKey.status, 200);

  const floor = await startRelay({ env: { SYNC_MIN_FREE_MB: '999999999' } });
  const f = await register(floor, ID_A);
  const r = await put(floor, f, randId(), crypto.randomBytes(1000));
  assert.equal(r.status, 507);
  assert.equal(r.json.code, 'E_FULL');
  assert.equal(r.json.disk, true);
  assert.equal((await usage(floor, f)).full, true);
});

test('6 TTL: expired objects and day segments go, a referenced object gets a fresh mtime; used is recomputed', { skip: SKIP }, async () => {
  const relay = await startRelay(); // SYNC_SWEEP_MS=200, SYNC_TTL_DAYS=30
  const a = await register(relay, ID_A);
  const [x, y, z] = [randId(), randId(), randId()];
  for (const id of [x, y, z]) assert.equal((await put(relay, a, id, crypto.randomBytes(1000))).status, 201);
  const day = 86_400_000;
  const longAgo = new Date(Date.now() - 40 * day);
  const nearlyExpired = new Date(Date.now() - 30.5 * day); // past the TTL but inside its one-day grace
  fs.utimesSync(objFile(relay, x), longAgo, longAgo);
  fs.utimesSync(objFile(relay, y), nearlyExpired, nearlyExpired);
  const oldSeg = path.join(relay.sync, 'log', '20200101.jsonl');
  fs.writeFileSync(oldSeg, '{"seq":1,"at":1,"dev":"s_000000000000000000000000","dseq":1,"tags":[],"objs":[],"bytes":0,"body":"AA"}\n');

  const posted = await postLog(relay, a, [rec(1, [randTag()], [y])]);
  assert.equal(posted.status, 200);
  assert.ok(fs.statSync(objFile(relay, y)).mtimeMs > Date.now() - 60_000, 'a referenced object gets a fresh mtime');

  await waitFor(() => !fs.existsSync(objFile(relay, x)) && !fs.existsSync(oldSeg), 8000, 'the sweep to remove the expired object and day');
  assert.ok(fs.existsSync(objFile(relay, y)));
  assert.ok(fs.existsSync(objFile(relay, z)));
  const expected = () => {
    const segs = fs.readdirSync(path.join(relay.sync, 'log')).reduce((n, f) => n + fs.statSync(path.join(relay.sync, 'log', f)).size, 0);
    return 2000 + segs;
  };
  await waitFor(async () => (await usage(relay, a)).used === expected(), 5000, 'used to be recomputed');
  assert.equal((await usage(relay, a)).oldestDay, new Date().toISOString().slice(0, 10).replace(/-/g, ''));
});

test('7 push: the other PC gets one debounced {t:"sync"}, the author none; hello carries sync', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const pcA = await agent(relay, ID_A);
  const pcB = await agent(relay, ID_B);
  const b = await register(relay, ID_B);
  const u = await usage(relay, b);
  // Relay 1.3 adds `vault` (the vault's gen) and keeps api 1 (relay-vault.test.mjs covers it); 1.5 adds short: 1.
  assert.ok(Number.isSafeInteger(pcA.hello.sync.vault), JSON.stringify(pcA.hello.sync));
  assert.deepEqual(pcA.hello.sync, { api: 1, epoch: u.epoch, head: 0, short: 1, vault: pcA.hello.sync.vault, web: 1 });
  const t1 = randTag();
  const t2 = randTag();
  const p1 = await postLog(relay, b, [rec(1, [t1])]);
  const p2 = await postLog(relay, b, [rec(2, [t2])]);
  assert.equal(p2.status, 200);
  await waitFor(() => pcA.msgs.some((m) => m.t === 'sync'), 5000, 'the push to A');
  await delay(1500);
  const pushes = pcA.msgs.filter((m) => m.t === 'sync');
  assert.equal(pushes.length, 1, JSON.stringify(pushes));
  assert.equal(pushes[0].dev, b.id);
  assert.equal(pushes[0].seq, p2.json.head);
  assert.deepEqual([...pushes[0].tags].sort(), [t1, t2].sort());
  assert.ok(p1.json.seqs[0] < pushes[0].seq);
  assert.deepEqual(pcB.msgs.filter((m) => m.t === 'sync'), [], 'never to the author');

  // A new control socket hears the current head.
  const again = await agent(relay, ID_X);
  assert.deepEqual(again.hello.sync, { api: 1, epoch: u.epoch, head: p2.json.head, short: 1, vault: pcA.hello.sync.vault, web: 1 });
  // Reset pushes {reset:true, epoch} to the others.
  const reset = await request(relay, 'POST', '/sync/v1/reset', { auth: devAuth(b), json: { epoch: u.epoch } });
  const r = await waitFor(() => pcA.msgs.find((m) => m.t === 'sync' && m.reset === true), 5000, 'the reset push');
  assert.equal(r.epoch, reset.json.epoch);
  assert.equal(pcB.msgs.filter((m) => m.t === 'sync').length, 0);
});

test('8 DELETE /devices/:id: the credential is refused at once and devices.json no longer has it', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const l = await register(relay, ID_L);
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(l) })).status, 200);
  const del = await request(relay, 'DELETE', `/sync/v1/devices/${l.id}`, { auth: KEY_AUTH });
  assert.equal(del.status, 200);
  assert.deepEqual(del.json, { ok: true });
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(l) })).status, 401);
  const onDisk = JSON.parse(fs.readFileSync(path.join(relay.sync, 'devices.json'), 'utf8'));
  assert.deepEqual(onDisk.devices.map((d) => d.id), [a.id]);
  assert.ok(!JSON.stringify(onDisk).includes(a.secret), 'only a hash of the secret is stored');
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${l.id}`, { auth: KEY_AUTH })).status, 404);
  assert.equal((await request(relay, 'DELETE', '/sync/v1/devices/s_nothex', { auth: KEY_AUTH })).status, 404);
});

test('9 a restarted relay keeps the epoch, the devices and the records; seq stays monotonic', { skip: SKIP }, async () => {
  const data = path.join(tmpDir('tp-relay-sync-restart-'), 'data');
  const r1 = await startRelay({ data });
  const a = await register(r1, ID_A);
  const t = randTag();
  const first = await postLog(r1, a, [rec(1, [t]), rec(2, [t])]);
  const epoch = (await usage(r1, a)).epoch;
  await r1.stop();

  const r2 = await startRelay({ data });
  assert.equal((await usage(r2, a)).epoch, epoch);
  const log = await getLog(r2, a, [t]);
  assert.deepEqual(parsed(log).map((x) => x.seq), first.json.seqs);
  assert.equal(log.head, first.json.seqs[1]);
  const next = await postLog(r2, a, [rec(3, [t])]);
  assert.equal(next.status, 200);
  assert.ok(next.json.seqs[0] > first.json.seqs[1]);
  const pc = await agent(r2, ID_X);
  assert.equal(pc.hello.sync.epoch, epoch);
  assert.equal(pc.hello.sync.head, next.json.seqs[0]);
});

test('10 RELAY_DATA inside WEB_ROOT or SYNC=0: 503 E_SYNC_OFF and /healthz sync:0', { skip: SKIP }, async () => {
  const web = tmpDir('tp-relay-sync-webdata-');
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>t</title>');
  const inWeb = await startRelay({ web, data: path.join(web, 'data') });
  const off = await startRelay({ env: { SYNC: '0' } });
  for (const relay of [inWeb, off]) {
    const r = await request(relay, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: ID_A, name: 'A' } });
    assert.equal(r.status, 503);
    assert.equal(r.json.code, 'E_SYNC_OFF');
    assert.match(r.json.e, /turned off/);
    assert.equal(JSON.parse((await request(relay, 'GET', '/healthz')).buf.toString()).sync, 0);
    assert.equal(JSON.parse((await request(relay, 'GET', `/healthz?m=${ID_A}`)).buf.toString()).sync, 0);
    assert.equal(fs.existsSync(relay.sync), false, 'no sync folder');
    assert.match(relay.out(), /WARN sync: off/);
    const pc = await agent(relay, ID_A);
    assert.equal(pc.hello.sync, null);
  }
});

test('11 POST /devices/self {kid, name} is visible in GET /devices', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A, 'OLD-NAME');
  const kid = crypto.randomBytes(8).toString('hex');
  const r = await request(relay, 'POST', '/sync/v1/devices/self', { auth: devAuth(a), json: { kid, name: 'NEW\u0007NAME' } });
  assert.equal(r.status, 200);
  const d = (await request(relay, 'GET', '/sync/v1/devices', { auth: devAuth(a) })).json.devices.find((x) => x.id === a.id);
  assert.equal(d.kid, kid);
  assert.equal(d.name, 'NEWNAME', 'control characters are removed');
  assert.equal((await request(relay, 'POST', '/sync/v1/devices/self', { auth: devAuth(a), json: { kid: 'XYZ' } })).status, 400);
  assert.equal((await request(relay, 'POST', '/sync/v1/devices/self', { auth: KEY_AUTH, json: { kid } })).status, 403);
  // A registration with a kid keeps it; a long name is cut to 64 characters.
  const l = await register(relay, ID_L, 'L'.repeat(100), KEY_AUTH, { kid });
  const dl = (await request(relay, 'GET', '/sync/v1/devices', { auth: KEY_AUTH })).json.devices.find((x) => x.id === l.id);
  assert.equal(dl.kid, kid);
  assert.equal(dl.name.length, 64);
});

test('12 routing: 404 and 405 as JSON, nothing written for unauthenticated calls, no body read before auth, no traversal', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { SYNC_SWEEP_MS: '600000' } });
  const a = await register(relay, ID_A);
  const nf = await request(relay, 'GET', '/sync/v1/x', { auth: devAuth(a) });
  assert.equal(nf.status, 404);
  assert.deepEqual({ ok: nf.json.ok, code: nf.json.code }, { ok: false, code: 'E_NOTFOUND' });
  assert.equal(nf.headers['cache-control'], 'no-store');
  assert.equal((await request(relay, 'GET', '/sync/v1')).status, 404);
  assert.equal((await request(relay, 'GET', '/sync/v1/log/')).status, 404);
  const wrong = await request(relay, 'DELETE', '/sync/v1/log', { auth: devAuth(a) });
  assert.equal(wrong.status, 405);
  assert.equal(wrong.json.code, 'E_METHOD');
  assert.equal(wrong.headers.allow, 'POST, GET');
  const getBody = await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a), body: 'x' });
  assert.equal(getBody.status, 405);
  assert.equal(getBody.json.code, 'E_METHOD');
  // Only an unread body closes the connection: a GET answered at once (no await before the answer) keeps it.
  const keep = new http.Agent({ keepAlive: true });
  for (const p of ['/sync/v1/devices', '/sync/v1/x']) {
    const res = await new Promise((resolve, reject) => {
      http
        .get({ host: '127.0.0.1', port: relay.port, path: p, headers: { Authorization: devAuth(a), 'X-Forwarded-For': '198.51.100.1' }, agent: keep }, (r) => {
          r.resume();
          r.on('end', () => resolve(r));
        })
        .on('error', reject);
    });
    assert.equal(res.headers.connection, 'keep-alive', p);
  }
  keep.destroy();

  await delay(300); // the registration's writes are done
  const before = listing(relay.sync);
  const unauth = [
    request(relay, 'POST', '/sync/v1/devices', { json: { machineId: ID_B, name: 'B' } }),
    request(relay, 'PUT', `/sync/v1/obj/${randId()}`, { body: crypto.randomBytes(100), auth: 'TP-Sync s_000000000000000000000000.xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx' }),
    request(relay, 'POST', '/sync/v1/log', { json: { records: [rec(1, [randTag()])] }, auth: 'Bearer wrong' }),
    request(relay, 'POST', '/sync/v1/reset', { json: { epoch: a.epoch } }),
    request(relay, 'DELETE', `/sync/v1/devices/${a.id}`),
  ];
  for (const r of await Promise.all(unauth)) assert.equal(r.status, 401);
  // A 1 MiB unauthenticated upload is answered from its headers; the relay drops the connection.
  const up = await headersOnly(relay, 'PUT', `/sync/v1/obj/${randId()}`, { 'Content-Length': String(MiB) });
  assert.equal(up.status, 401);
  assert.equal(up.headers.connection, 'close');
  await Promise.race([up.closed, delay(3000).then(() => { throw new Error('the relay kept the connection open'); })]);
  assert.deepEqual(listing(relay.sync), before, 'nothing was written');

  // Ids are checked before any path is built; percent-encoding is never decoded.
  for (const p of ['/sync/v1/obj/..%2F..%2Fx', '/sync/v1/obj/..%2F..%2F..%2Fmachines.json', `/sync/v1/obj/${'a'.repeat(63)}%2F`]) {
    const r = await request(relay, 'GET', p, { auth: devAuth(a) });
    assert.ok(r.status === 400 || r.status === 404, `${p} → ${r.status}`);
    assert.equal(r.json.ok, false);
  }
  assert.equal((await request(relay, 'GET', '/sync/v1/obj/../../machines.json', { auth: devAuth(a) })).status, 404);
  assert.deepEqual(listing(relay.sync), before);
});

test('13 device-auth limits: a device changes only itself and the devices it created; the key changes any', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const p = await register(relay, ID_A, 'PC');
  const l = await register(relay, ID_L, 'LAPTOP', devAuth(p));
  // L cannot take over P's machineId nor remove P.
  const takeover = await request(relay, 'POST', '/sync/v1/devices', { auth: devAuth(l), json: { machineId: ID_A, name: 'evil' } });
  assert.equal(takeover.status, 403);
  assert.equal(takeover.json.code, 'E_FORBIDDEN');
  assert.match(takeover.json.e, /only the relay key/);
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(p) })).status, 200, "P's secret still works");
  const kill = await request(relay, 'DELETE', `/sync/v1/devices/${p.id}`, { auth: devAuth(l) });
  assert.equal(kill.status, 403);
  // L may register a new machine id, and re-register itself.
  const x = await register(relay, ID_X, 'NEW', devAuth(l));
  const l2 = await register(relay, ID_L, 'LAPTOP', devAuth(l));
  assert.equal(l2.id, l.id);
  // P (L's creator) may renew and remove L.
  const l3 = await register(relay, ID_L, 'LAPTOP', devAuth(p));
  assert.equal(l3.id, l.id);
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${l.id}`, { auth: devAuth(p) })).status, 200);
  // P did not create X: refused; the key may do both.
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${x.id}`, { auth: devAuth(p) })).status, 403);
  const p2 = await register(relay, ID_A, 'PC');
  assert.equal(p2.id, p.id);
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${x.id}`, { auth: KEY_AUTH })).status, 200);
  assert.equal((await request(relay, 'DELETE', `/sync/v1/devices/${p.id}`, { auth: devAuth(p2) })).status, 200, 'a device may remove itself');
  assert.deepEqual((await request(relay, 'GET', '/sync/v1/devices', { auth: KEY_AUTH })).json.devices, []);
  // SYNC_MAX_DEVICES.
  const small = await startRelay({ env: { SYNC_MAX_DEVICES: '1' } });
  await register(small, ID_A);
  const over = await request(small, 'POST', '/sync/v1/devices', { auth: KEY_AUTH, json: { machineId: ID_B, name: 'B' } });
  assert.equal(over.status, 409);
  assert.equal(over.json.code, 'E_LIMIT');
});

test('14 sweep vs append: index compaction never loses a line written meanwhile', { skip: SKIP, timeout: 60_000 }, async () => {
  const relay = await startRelay(); // a sweep every 200 ms
  const devs = [];
  for (let i = 0; i < 4; i++) devs.push(await register(relay, `01SYNCSWEEP00000000000000${i}`));
  const idxDir = path.join(relay.sync, 'idx');
  const posted = [];
  // Each record gets a fresh tag whose idx file starts with a line of an expired day, so the sweep compacts
  // exactly the files the POSTs are appending to.
  await Promise.all(devs.map(async (dev, w) => {
    for (let i = 1; i <= 50; i++) {
      const t = randTag();
      fs.writeFileSync(path.join(idxDir, `${t}.idx`), '1 20200101 0 10\n');
      if (i % 3 === 0) await delay(Math.floor(Math.random() * 20));
      const r = await postLog(relay, dev, [rec(i, [t])]);
      assert.equal(r.status, 200, `worker ${w} record ${i}: ${JSON.stringify(r.json)}`);
      posted.push({ t, dev, seq: r.json.seqs[0], dseq: i });
    }
  }));
  assert.equal(posted.length, 200);
  for (const p of posted) {
    const log = await getLog(relay, p.dev, [p.t]);
    const lines = parsed(log);
    assert.equal(lines.length, 1, `tag ${p.t}`);
    assert.equal(lines[0].seq, p.seq);
    assert.equal(lines[0].dseq, p.dseq);
    assert.equal(lines[0].dev, p.dev.id);
  }
  // Every file was compacted (the expired line is gone, the new one stays).
  await waitFor(() => posted.every((p) => !fs.readFileSync(path.join(idxDir, `${p.t}.idx`), 'utf8').includes(' 20200101 ')), 10_000, 'every idx file compacted');
  for (const p of posted) assert.match(fs.readFileSync(path.join(idxDir, `${p.t}.idx`), 'utf8'), new RegExp(`^${p.seq} \\d{8} \\d+ \\d+\\n$`));
});

test('15 a second relay on a busy port exits before touching the data of the first', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  // An upload in progress: 10 of 1000 bytes sent, the connection held open.
  const r = http.request({ host: '127.0.0.1', port: relay.port, method: 'PUT', path: `/sync/v1/obj/${randId()}`, headers: { Authorization: devAuth(a), 'Content-Length': '1000', 'X-Forwarded-For': '198.51.100.9' }, agent: false });
  r.on('error', () => {});
  r.write(Buffer.alloc(10));
  cleanups.push(() => r.destroy());
  const tmp = path.join(relay.sync, 'tmp');
  const part = await waitFor(() => fs.readdirSync(tmp).find((n) => n.endsWith('.part')), 5000, 'the part file');

  const second = await startRelay({ data: relay.data, port: relay.port, expectExit: true });
  const code = await Promise.race([second.exited, delay(10_000).then(() => 'still running')]);
  assert.equal(code, 1, second.out());
  assert.match(second.out(), /EADDRINUSE/);
  assert.doesNotMatch(second.out(), /sync: ready/);
  assert.ok(fs.existsSync(path.join(tmp, part)), "the running relay's upload is still there");
  assert.equal((await request(relay, 'GET', '/sync/v1/usage', { auth: devAuth(a) })).status, 200, 'the first relay still serves');
});
