// Relay 1.5 (relay/sync.js): short refs of the vault (PROTOCOL.md §10.16, handoff spec C13): a ref version PUT
// with short:true; when it leaves the kept 10 (or the ref is removed), the objects and pin sets it listed that no
// kept version lists go on the short list (vault/short.ids) and expire a day after their last use instead of
// SYNC_TTL_DAYS + 1 day; what a kept version lists never goes; a ref version or a log record that lists an id
// again takes it off the list; a pin set no kept version lists counts as proven for a day only (one of its
// short-listed objects may go after that); the list survives a restart, is capped at 262,144 ids and goes with a reset;
// GET /vault and hello.sync answer short:1, /healthz relay 1.5.0; clients of 1.4 (no `short`) see no change.
// Spawns the REAL relay like relay-vault.test.mjs: a temp RELAY_DATA, an explicit free PORT, SYNC_QUOTA_MB=2
// (a developer's relay/.env must not leak in), raw HTTP requests and a stand-in agent written with `ws`. The
// relay never sees plaintext, so bodies and objects are random bytes; "a day ago" is a back-dated mtime.
// Run: node --test test/relay-short.test.mjs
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
const DAY = 86_400_000;
const VAULT_HIST = 10;
const MAX_SHORT_IDS = 262_144;
const ID_A = '01SHORTRELAY00000000000A';
const ID_W = 'web_00000000000000000005';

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
  const dataDir = data ?? path.join(tmpDir('tp-relay-short-'), 'data');
  const webRoot = tmpDir('tp-relay-short-web-');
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

const devAuth = (d) => `TP-Sync ${d.id}.${d.secret}`;
const randId = () => crypto.randomBytes(32).toString('hex');
const randTag = () => crypto.randomBytes(16).toString('hex');
const randBody = (n = 48) => crypto.randomBytes(n).toString('base64url');
const objFile = (relay, id) => path.join(relay.sync, 'obj', id.slice(0, 2), id);
const pinFile = (relay, id) => path.join(relay.sync, 'vault', 'pins', id);
const refFile = (relay, tag) => path.join(relay.sync, 'vault', 'refs', `${tag}.json`);
const shortFile = (relay) => path.join(relay.sync, 'vault', 'short.ids');
const has = (relay, id) => fs.existsSync(objFile(relay, id));

async function register(relay, machineId, name = machineId.slice(-6), auth = KEY_AUTH, extra = {}) {
  const r = await request(relay, 'POST', '/sync/v1/devices', { auth, json: { machineId, name, ...extra } });
  assert.equal(r.status, 201, JSON.stringify(r.json));
  return { id: r.json.id, secret: r.json.secret, machineId, epoch: r.json.epoch };
}
const put = (relay, dev, id, bytes) => request(relay, 'PUT', `/sync/v1/obj/${id}`, { auth: devAuth(dev), body: bytes, headers: { 'Content-Type': 'application/octet-stream' } });
const vlist = (relay, dev) => request(relay, 'GET', '/sync/v1/vault', { auth: devAuth(dev) });
const vget = (relay, dev, tag, ver) => request(relay, 'GET', `/sync/v1/vault/${tag}${ver === undefined ? '' : `?ver=${ver}`}`, { auth: devAuth(dev) });
/** PUT /vault/:tag; `short` is sent only when given (a 1.4 client never sends it). */
const vput = (relay, dev, tag, expect, { body = randBody(), objs = [], pins = [], short } = {}) =>
  request(relay, 'PUT', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect, body, objs, pins, ...(short === undefined ? {} : { short }) } });
const vdel = (relay, dev, tag, expect) => request(relay, 'DELETE', `/sync/v1/vault/${tag}`, { auth: devAuth(dev), json: { expect } });
const pinBody = (ids) => Buffer.from([...ids].sort().map((id) => `${id}\n`).join(''), 'latin1');
const pinId = (buf) => crypto.createHash('sha256').update(buf).digest('hex');
const putPins = (relay, dev, buf) =>
  request(relay, 'PUT', `/sync/v1/pins/${pinId(buf)}`, { auth: devAuth(dev), body: buf, headers: { 'Content-Type': 'text/plain' } });

/** Stores n random objects of 1000 bytes → their ids. */
async function store(relay, dev, n) {
  const ids = Array.from({ length: n }, randId);
  for (const id of ids) assert.equal((await put(relay, dev, id, crypto.randomBytes(1000))).status, 201);
  return ids;
}

/** Writes `count` versions of `tag` (the first lists `first`, the others `rest`) → the last ver. */
async function versions(relay, dev, tag, count, { first = {}, rest = {}, short } = {}) {
  let cur = 0;
  for (let i = 0; i < count; i++) {
    const r = await vput(relay, dev, tag, cur, { ...(i === 0 ? first : rest), short });
    assert.equal(r.status, 200, `version ${i + 1}: ${JSON.stringify(r.json)}`);
    cur = r.json.ver;
  }
  return cur;
}

/** The ids of vault/short.ids as written (empty when there is none). */
function shortList(relay) {
  let text = '';
  try {
    text = fs.readFileSync(shortFile(relay), 'latin1');
  } catch (e) {
    if (e.code !== 'ENOENT') throw e;
  }
  return new Set(text.split('\n').filter(Boolean));
}

/** Sets the mtime of files `days` days back (the time of their last use, for the sweep). */
function backdate(files, days) {
  const t = new Date(Date.now() - days * DAY);
  for (const f of files) fs.utimesSync(f, t, t);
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

test('1 a dropped version of a short ref: its objects go a day after their last use; a plain ref\'s after TTL + 1 day; what a kept version lists stays', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay(); // a sweep every 200 ms, SYNC_TTL_DAYS 30
  const a = await register(relay, ID_A);
  const [sOld, sKept, pOld, pKept] = await store(relay, a, 4);
  const [S, P] = [randTag(), randTag()];
  // 11 versions each: the first lists *Old and *Kept, the others only *Kept, so the first leaves the kept 10.
  const sVer = await versions(relay, a, S, VAULT_HIST + 1, { first: { objs: [sOld, sKept] }, rest: { objs: [sKept] }, short: true });
  const pVer = await versions(relay, a, P, VAULT_HIST + 1, { first: { objs: [pOld, pKept] }, rest: { objs: [pKept] } });

  // Only what the dropped short version listed and no kept one lists is on the list (written by the sweep).
  await waitFor(() => shortList(relay).has(sOld), 8000, 'sOld on the short list');
  assert.deepEqual([...shortList(relay)], [sOld]);
  // Used just now: it stays for a day.
  await delay(600);
  assert.ok(has(relay, sOld), 'a short-listed object used less than a day ago stays');

  // A day and more without use: the short-listed object goes; a plain ref's dropped object and what kept
  // versions list stay.
  backdate([sOld, sKept, pOld, pKept].map((id) => objFile(relay, id)), 2);
  await waitFor(() => !has(relay, sOld), 8000, 'the short-lived object');
  await delay(600); // a few more sweeps
  assert.ok(has(relay, sKept), 'listed by the kept versions of the short ref');
  assert.ok(has(relay, pOld), 'a plain ref\'s dropped object follows SYNC_TTL_DAYS + 1 day');
  assert.ok(has(relay, pKept));
  await waitFor(() => !shortList(relay).has(sOld), 5000, 'sOld off the list once it is gone');
  assert.match(relay.out(), /sync: sweep removed 0 day\(s\) of records, 1 object\(s\) and 0 pin set\(s\) older than 30 days, 1 of them short-lived/);

  // Removing the short ref puts what its versions listed on the list (gone at once: unused for 2 days); a plain
  // ref's objects follow the normal rule.
  assert.equal((await vdel(relay, a, S, sVer)).status, 200);
  assert.equal((await vdel(relay, a, P, pVer)).status, 200);
  await waitFor(() => !has(relay, sKept), 8000, 'the objects of the removed short ref');
  await delay(600);
  assert.ok(has(relay, pKept) && has(relay, pOld), 'a removed plain ref\'s objects follow SYNC_TTL_DAYS + 1 day');
  // ... which still applies: unused for more than TTL + 1 day, they go.
  backdate([pOld, pKept].map((id) => objFile(relay, id)), 31.5);
  await waitFor(() => !has(relay, pOld) && !has(relay, pKept), 8000, 'the normal rule');
  await waitFor(() => shortList(relay).size === 0, 5000, 'an empty short list');
});

test('2 pin sets of a short ref, and ids listed again: a version or a log record that lists a short-listed object keeps it as other uploads', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const [in1, in2, viaLog, viaRef] = await store(relay, a, 4);
  const set = pinBody([in1, in2]);
  const sid = pinId(set);
  assert.equal((await putPins(relay, a, set)).status, 200);
  const S = randTag();
  await versions(relay, a, S, VAULT_HIST + 1, { first: { objs: [viaLog, viaRef], pins: [sid] }, short: true });
  await waitFor(() => { const l = shortList(relay); return l.has(sid) && l.has(viaLog) && l.has(viaRef); }, 8000, 'the dropped version\'s ids on the list');
  assert.ok(!shortList(relay).has(in1), 'the objects of a pin set join the list when the set goes');

  // A log record lists viaLog: off the list at once (written before the answer).
  const posted = await request(relay, 'POST', '/sync/v1/log', { auth: devAuth(a), json: { records: [{ dseq: 1, tags: [randTag()], objs: [viaLog], body: randBody() }] } });
  assert.equal(posted.status, 200, JSON.stringify(posted.json));
  assert.ok(!shortList(relay).has(viaLog), 'a log record takes its objects off the list at once');
  // A plain ref lists viaRef (and is removed again): off the list too.
  const P = randTag();
  const p1 = await vput(relay, a, P, 0, { objs: [viaRef] });
  assert.equal(p1.status, 200, JSON.stringify(p1.json));
  assert.equal((await vdel(relay, a, P, p1.json.ver)).status, 200);
  await waitFor(() => !shortList(relay).has(viaRef), 5000, 'viaRef off the list');

  // Two days without use: the pin set goes, then the objects only it kept; the others follow the normal rule.
  backdate([...[in1, in2, viaLog, viaRef].map((id) => objFile(relay, id)), pinFile(relay, sid)], 2);
  await waitFor(() => !fs.existsSync(pinFile(relay, sid)), 8000, 'the short-lived pin set');
  await waitFor(() => !has(relay, in1) && !has(relay, in2), 8000, 'the objects only the pin set kept');
  await delay(600);
  assert.ok(has(relay, viaLog), 'listed by a log record: kept for SYNC_TTL_DAYS + 1 day');
  assert.ok(has(relay, viaRef), 'listed by a plain ref version: kept for SYNC_TTL_DAYS + 1 day');
  assert.equal((await vget(relay, a, S)).status, 200);
});

test('2b a pin set no kept version lists is taken as complete for a day after its proof (a short-listed object of it may go after that); then it is proven again', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay();
  const a = await register(relay, ID_A);
  const [x, y] = await store(relay, a, 2);
  const set = pinBody([x, y]);
  const sid = pinId(set);
  assert.deepEqual((await putPins(relay, a, set)).json, { ok: true, stored: true });
  // x is also listed by a dropped version of a short ref: on the short list; the pin set is listed by nothing.
  await versions(relay, a, randTag(), VAULT_HIST + 1, { first: { objs: [x] }, short: true });
  await waitFor(() => shortList(relay).has(x), 8000, 'x on the list');
  // Less than a day after its proof: a ref may list it, and PUT /pins answers at once.
  const T = randTag();
  const t1 = await vput(relay, a, T, 0, { pins: [sid] });
  assert.equal(t1.status, 200, JSON.stringify(t1.json));
  await waitFor(() => !shortList(relay).has(x), 5000, 'x off the list: a kept version lists its pin set');
  assert.equal((await vdel(relay, a, T, t1.json.ver)).status, 200);

  // The pin set proven 2 days ago and listed by nothing; x on the list again and unused for 2 days: x goes, the pin
  // set stays (SYNC_TTL_DAYS + 1 day).
  await versions(relay, a, randTag(), VAULT_HIST + 1, { first: { objs: [x] }, short: true });
  await waitFor(() => shortList(relay).has(x), 8000, 'x on the list again');
  backdate([objFile(relay, x), objFile(relay, y), pinFile(relay, sid)], 2);
  await waitFor(() => !has(relay, x), 8000, 'x');
  await delay(600);
  assert.ok(fs.existsSync(pinFile(relay, sid)) && has(relay, y));
  // A ref that does not list it yet must not take it as complete: PUT /pins proves it again and names x.
  const refused = await vput(relay, a, randTag(), 0, { pins: [sid] });
  assert.deepEqual([refused.status, refused.json.code, refused.json.missing], [409, 'E_MISSING', [sid]]);
  const again = await putPins(relay, a, set);
  assert.deepEqual([again.status, again.json.code, again.json.missing], [409, 'E_MISSING', [x]]);
  assert.equal((await put(relay, a, x, crypto.randomBytes(1000))).status, 201);
  assert.deepEqual((await putPins(relay, a, set)).json, { ok: true, stored: false });
  assert.ok(fs.statSync(pinFile(relay, sid)).mtimeMs > Date.now() - 60_000, 'proven again');
  assert.equal((await vput(relay, a, randTag(), 0, { pins: [sid] })).status, 200);
});

test('3 each version of a short ref gives its own pieces to the list when it leaves the kept 10, across the history\'s compaction', { skip: SKIP, timeout: 120_000 }, async () => {
  const relay = await startRelay(); // a sweep every 200 ms
  const a = await register(relay, ID_A);
  const n = 25;
  const ids = await store(relay, a, n);
  const S = randTag();
  const vers = [];
  let cur = 0;
  for (let i = 0; i < n; i++) {
    // Like a transcript's sub-chunks: each version lists a piece of its own and one that every version lists.
    const r = await vput(relay, a, S, cur, { objs: [ids[0], ids[i]], short: true });
    assert.equal(r.status, 200, JSON.stringify(r.json));
    cur = r.json.ver;
    vers.push(cur);
  }
  const lines = fs.readFileSync(path.join(relay.sync, 'vault', 'refs', `${S}.hist.jsonl`), 'utf8').split('\n').filter(Boolean);
  assert.ok(lines.length < n - 1, `the history was shortened (${lines.length} lines)`);
  for (const v of vers.slice(0, n - VAULT_HIST)) assert.equal((await vget(relay, a, S, v)).status, 404, `ver ${v} is no longer kept`);
  for (const v of vers.slice(n - VAULT_HIST)) assert.equal((await vget(relay, a, S, v)).json.short, true);

  // Versions 1 to 15 left the kept 10: the pieces of their own are on the list, once each; ids[0] is kept.
  const want = ids.slice(1, n - VAULT_HIST).sort();
  await waitFor(() => JSON.stringify([...shortList(relay)].sort()) === JSON.stringify(want), 8000, 'the list of the dropped versions\' pieces');
  // Unused for 2 days: those go, what the kept versions list stays.
  backdate(ids.map((id) => objFile(relay, id)), 2);
  await waitFor(() => want.every((id) => !has(relay, id)), 8000, 'the dropped versions\' pieces');
  await delay(600);
  for (const id of [ids[0], ...ids.slice(n - VAULT_HIST)]) assert.ok(has(relay, id), 'listed by a kept version');
  await waitFor(() => shortList(relay).size === 0, 5000, 'an empty list');
});

test('4 the short list survives a restart, is capped (more ids follow the normal rule), and goes with a reset', { skip: SKIP, timeout: 120_000 }, async () => {
  const data = path.join(tmpDir('tp-relay-short-restart-'), 'data');
  const r1 = await startRelay({ data }); // a sweep every 200 ms
  const a = await register(r1, ID_A);
  const [x, y, z] = await store(r1, a, 3);
  await versions(r1, a, randTag(), VAULT_HIST + 1, { first: { objs: [x, y] }, short: true });
  await versions(r1, a, randTag(), VAULT_HIST + 1, { first: { objs: [z] } });
  await waitFor(() => { const l = shortList(r1); return l.has(x) && l.has(y); }, 8000, 'x and y on the list');
  assert.ok(!shortList(r1).has(z));
  await r1.stop();

  // Restarted with x and z unused for 2 days, y used just now: x goes, y and z stay.
  backdate([x, z].map((id) => objFile(r1, id)), 2);
  const r2 = await startRelay({ data });
  await waitFor(() => !has(r2, x), 8000, 'x after the restart');
  await delay(600);
  assert.ok(has(r2, y) && has(r2, z));
  await waitFor(() => { const l = shortList(r2); return !l.has(x) && l.has(y); }, 5000, 'the list after the restart');
  await r2.stop();

  // Capped: 262,144 other ids first, y after them.
  const hex = crypto.randomBytes(32 * MAX_SHORT_IDS).toString('hex');
  const filler = [];
  for (let i = 0; i < MAX_SHORT_IDS; i++) filler.push(`${hex.slice(i * 64, i * 64 + 64)}\n`);
  fs.writeFileSync(shortFile(r2), `${filler.join('')}${y}\n`);
  backdate([objFile(r2, y)], 2);
  const r3 = await startRelay({ data, env: { SYNC_SWEEP_MS: '15000' } }); // the first sweep 15 s after the start
  assert.match(r3.out(), /vault\/short\.ids lists more than 262144 ids; the other 1 are kept for SYNC_TTL_DAYS \+ 1 day/);
  // The list is full: a short version that leaves the kept 10 now puts nothing on it.
  const [w] = await store(r3, a, 1);
  await versions(r3, a, randTag(), VAULT_HIST + 1, { first: { objs: [w] }, short: true });
  await waitFor(() => /sync: the short list is full \(262144 ids\)/.test(r3.out()), 5000, 'the full-list warning');
  backdate([objFile(r3, w)], 2);
  // The first sweep: the other ids are not stored, so they leave the list; y and w follow the normal rule.
  await waitFor(() => fs.existsSync(shortFile(r3)) && fs.statSync(shortFile(r3)).size < 65 * 100, 40_000, 'the first sweep');
  assert.ok(has(r3, y), 'beyond the cap: SYNC_TTL_DAYS + 1 day');
  assert.ok(has(r3, w), 'refused by the full list: SYNC_TTL_DAYS + 1 day');
  assert.deepEqual([...shortList(r3)], []);

  // A reset empties the vault, the short list with it.
  const u = (await request(r3, 'GET', '/sync/v1/usage', { auth: devAuth(a) })).json;
  assert.equal((await request(r3, 'POST', '/sync/v1/reset', { auth: devAuth(a), json: { epoch: u.epoch } })).status, 200);
  assert.equal(fs.existsSync(shortFile(r3)), false);
  assert.deepEqual((await vlist(r3, a)).json.refs, []);
});

test('5 relay 1.5 fields: GET /vault and hello.sync short:1, /healthz 1.5.0; short is true or false; a browser marks no ref short; a 1.4 client sees no change', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { SYNC_SWEEP_MS: '600000' } });
  const pc = await agent(relay, ID_A);
  assert.deepEqual(Object.keys(pc.hello.sync).sort(), ['api', 'epoch', 'head', 'short', 'vault', 'web']);
  assert.deepEqual([pc.hello.sync.api, pc.hello.sync.web, pc.hello.sync.short], [1, 1, 1]);
  const health = JSON.parse((await request(relay, 'GET', '/healthz')).buf.toString());
  const pkg = JSON.parse(fs.readFileSync(path.join(RELAY_DIR, 'package.json'), 'utf8'));
  assert.deepEqual([health.relay, pkg.version, health.sync], ['1.5.0', '1.5.0', 1]);
  const a = await register(relay, ID_A);
  const l = await vlist(relay, a);
  assert.deepEqual([l.json.short, l.json.web], [1, 1]);

  // short must be true or false (null: absent).
  for (const v of ['yes', 1, 0, {}, []]) {
    const r = await vput(relay, a, randTag(), 0, { short: v });
    assert.deepEqual([r.status, r.json.code], [400, 'E_BADREQ'], JSON.stringify(v));
  }
  const t = randTag();
  const f = await vput(relay, a, t, 0, { short: false });
  assert.equal(f.status, 200);
  assert.equal((await vput(relay, a, t, f.json.ver, { short: null })).status, 200);
  assert.equal((await vget(relay, a, t)).json.short, undefined);

  // A 1.4 client (no short at all): the answers and the stored line as relay 1.4 has them.
  const t14 = randTag();
  const body = randBody();
  const p = await request(relay, 'PUT', `/sync/v1/vault/${t14}`, { auth: devAuth(a), json: { expect: 0, body, objs: [], pins: [] } });
  assert.deepEqual(Object.keys(p.json), ['ok', 'ver']);
  const g = await vget(relay, a, t14);
  assert.deepEqual(g.json, { ok: true, tag: t14, ver: p.json.ver, prev: 0, at: g.json.at, dev: a.id, body, objs: [], pins: [] });
  assert.deepEqual(Object.keys(JSON.parse(fs.readFileSync(refFile(relay, t14), 'utf8'))), ['v', 'tag', 'ver', 'prev', 'at', 'dev', 'own', 'bytes', 'objs', 'pins', 'body']);

  // A short ref: the flag in its stored line and in GET, for an older kept version too; GET /vault lists it as any.
  const ts = randTag();
  const s1 = (await vput(relay, a, ts, 0, { short: true })).json.ver;
  const s2 = (await vput(relay, a, ts, s1, { short: true })).json.ver;
  assert.equal(JSON.parse(fs.readFileSync(refFile(relay, ts), 'utf8')).short, true);
  assert.deepEqual([(await vget(relay, a, ts)).json.short, (await vget(relay, a, ts, s1)).json.short], [true, true]);
  const listed = (await vlist(relay, a)).json.refs.find((r) => r.tag === ts);
  assert.deepEqual(listed, { tag: ts, ver: s2, at: listed.at, dev: a.id, bytes: 48 });

  // A browser device never marks a ref short (what it can read would expire after a day).
  const w = await register(relay, ID_W, 'Browser', devAuth(a), { kind: 'browser' });
  const refused = await vput(relay, w, randTag(), 0, { short: true });
  assert.deepEqual([refused.status, refused.json.code], [400, 'E_BADREQ']);
  assert.equal((await vput(relay, w, randTag(), 0)).status, 200);
});
