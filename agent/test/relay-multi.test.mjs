// Relay 1.1 (relay/server.js): several PCs on one relay (PROTOCOL.md §10.14). Spawns the REAL relay with a
// temp RELAY_DATA, an empty RELAY_DEFAULT_MACHINE (a developer's relay/.env must not leak in) and a free
// PORT, with stand-in agents written with raw `ws`: a control socket plus data sockets that echo every
// frame prefixed with the agent's name. Run: node --test test/relay-multi.test.mjs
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
const RELAY_VERSION = JSON.parse(fs.readFileSync(path.join(RELAY_DIR, 'package.json'), 'utf8')).version;
const KEY = crypto.randomBytes(32).toString('base64url');
const AUTH = { Authorization: `Bearer ${KEY}` };
// Machine ids of 26 characters, like the engine's ULIDs.
const ID_A = '01RELAYTEST00000000000000A';
const ID_B = '01RELAYTEST00000000000000B';
const ID_C = '01RELAYTEST00000000000000C';
const ID_D = '01RELAYTEST00000000000000D';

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
const tagOf = (s) => crypto.createHash('sha256').update(`termpocket-pair\n${s}`).digest('hex').slice(0, 32);
/** A hello without its relay 1.2 `sync` field (null until the sync store has started; relay-sync.test.mjs covers it). */
const noSync = (hello) => {
  assert.ok(hello.sync === null || (hello.sync && hello.sync.api === 1), JSON.stringify(hello.sync));
  const { sync: _sync, ...rest } = hello;
  return rest;
};

/** Spawns relay/server.js; {url, http, port, data, web, out(), exited, stop()}. */
async function startRelay({ data, web, env = {}, expectExit = false } = {}) {
  const port = await freePort();
  const dataDir = data ?? path.join(tmpDir('tp-relay-data-'), 'data');
  let webRoot = web;
  if (!webRoot) {
    webRoot = tmpDir('tp-relay-web-');
    fs.writeFileSync(path.join(webRoot, 'index.html'), '<!doctype html><title>t</title>');
  }
  const child = spawn(process.execPath, [path.join(RELAY_DIR, 'server.js')], {
    env: {
      ...process.env,
      RELAY_KEY: KEY,
      PORT: String(port),
      HOST: '127.0.0.1',
      WEB_ROOT: webRoot,
      RELAY_DATA: dataDir,
      RELAY_DEFAULT_MACHINE: '',
      RELAY_MAX_MACHINES: '',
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
    port,
    url: `ws://127.0.0.1:${port}`,
    http: `http://127.0.0.1:${port}`,
    data: dataDir,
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
    return out.includes('TermPocket relay');
  }, 10_000, 'the relay to listen');
  return relay;
}

const sockets = new Set();
cleanups.push(() => { for (const s of sockets) s.terminate(); });
const track = (ws) => {
  sockets.add(ws);
  ws.once('close', () => sockets.delete(ws));
  ws.on('error', () => {});
  return ws;
};
const closedOf = (ws) => new Promise((r) => ws.once('close', (code, reason) => r({ code, reason: String(reason) })));
const opened = (ws) => new Promise((resolve, reject) => { ws.once('open', resolve); ws.once('error', reject); });

/** A data socket for `id` that echoes every frame as "<name>:<frame>". */
function dataSocket(relay, id, m, name) {
  const ws = track(new WebSocket(`${relay.url}/agent/data?id=${encodeURIComponent(id)}${m ? `&m=${m}` : ''}`, { headers: AUTH }));
  ws.on('message', (d) => { if (ws.readyState === WebSocket.OPEN) ws.send(`${name}:${d}`); });
  return ws;
}

/**
 * A stand-in agent: control socket on /agent[?m=…][&default=0]. `answer: false` leaves the clients pending.
 * Resolves after the relay's hello; rejects when the upgrade is refused (Error "Unexpected server response: N").
 */
async function agent(relay, name, { m = null, mayDefault = true, answer = true } = {}) {
  const q = [m ? `m=${m}` : null, mayDefault ? null : 'default=0'].filter(Boolean).join('&');
  const ws = track(new WebSocket(`${relay.url}/agent${q ? `?${q}` : ''}`, { headers: AUTH }));
  const msgs = [];
  const opens = [];
  const closed = closedOf(ws);
  ws.on('message', (d) => {
    const msg = JSON.parse(String(d));
    msgs.push(msg);
    if (msg.t === 'open') {
      opens.push(msg.id);
      if (answer) dataSocket(relay, msg.id, m, name);
    }
  });
  await opened(ws);
  const hello = await waitFor(() => msgs.find((x) => x.t === 'hello'), 5000, `${name}'s hello`);
  return {
    name,
    ws,
    msgs,
    opens,
    closed,
    hello,
    send: (obj) => ws.send(JSON.stringify(obj)),
    async close() {
      if (ws.readyState === WebSocket.OPEN) ws.close(1000);
      await closed;
    },
  };
}

let ipSeq = 0;
/** A phone: /ws<query> with its own X-Forwarded-For (the relay trusts it from loopback; keeps the rate limit apart). */
async function client(relay, query = '') {
  ipSeq += 1;
  const ws = track(new WebSocket(`${relay.url}/ws${query}`, { headers: { 'X-Forwarded-For': `198.51.${100 + Math.floor(ipSeq / 250)}.${(ipSeq % 250) + 1}` } }));
  const got = [];
  ws.on('message', (d) => got.push(String(d)));
  const closed = closedOf(ws);
  await opened(ws);
  return { ws, got, closed };
}

/** Where a client with `query` lands: the agent's name, or "close <code> <reason>". */
async function reach(relay, query = '') {
  const c = await client(relay, query);
  c.ws.send('hi');
  const r = await Promise.race([
    waitFor(() => c.got[0], 8000, `an echo for /ws${query}`).then((g) => g.split(':')[0]),
    c.closed.then(({ code, reason }) => `close ${code} ${reason}`),
  ]);
  if (c.ws.readyState === WebSocket.OPEN) c.ws.close(1000);
  return r;
}

async function health(relay, m) {
  const res = await fetch(`${relay.http}/healthz${m === undefined ? '' : `?m=${m}`}`);
  return { status: res.status, cors: res.headers.get('access-control-allow-origin'), cache: res.headers.get('cache-control'), body: await res.json() };
}

const readState = (relay) => {
  try {
    return JSON.parse(fs.readFileSync(path.join(relay.data, 'machines.json'), 'utf8'));
  } catch {
    return null;
  }
};

test('1 /healthz?m= per machine, with CORS; hello tells each PC its id and whether it is the default', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await agent(relay, 'A', { m: ID_A });
  const b = await agent(relay, 'B', { m: ID_B });
  assert.deepEqual(noSync(a.hello), { t: 'hello', relay: RELAY_VERSION, multi: true, machine: ID_A, isDefault: true });
  assert.deepEqual(noSync(b.hello), { t: 'hello', relay: RELAY_VERSION, multi: true, machine: ID_B, isDefault: false });
  assert.equal(RELAY_VERSION, '1.5.0');

  const ha = await health(relay, ID_A);
  assert.equal(ha.status, 200);
  assert.equal(ha.cors, '*');
  assert.equal(ha.cache, 'no-store');
  assert.equal(ha.body.ok, true);
  assert.equal(ha.body.relay, RELAY_VERSION);
  assert.equal(ha.body.multi, true);
  assert.equal(ha.body.online, true);
  assert.equal(ha.body.pcOnline, true);
  assert.equal(ha.body.default, true);
  assert.ok(Number.isFinite(ha.body.lastSeen));
  const hb = await health(relay, ID_B);
  assert.equal(hb.body.online, true);
  assert.equal(hb.body.default, false);
  // An unknown id looks like a never-seen one; an invalid id is a 400.
  const hc = await health(relay, ID_C);
  assert.deepEqual({ online: hc.body.online, lastSeen: hc.body.lastSeen, default: hc.body.default }, { online: false, lastSeen: null, default: false });
  const bad = await health(relay, 'bad!');
  assert.equal(bad.status, 400);
  assert.equal(bad.cors, '*');
  assert.deepEqual(bad.body, { ok: false });
  assert.equal((await health(relay, '')).status, 400);
  // Persisted: the default and both machines.
  const st = await waitFor(() => readState(relay), 3000, 'machines.json');
  assert.equal(st.default, ID_A);
  assert.deepEqual(Object.keys(st.machines).sort(), [ID_A, ID_B]);
});

test('2 /ws?m= reaches that PC; /ws reaches the default (first registered, never one with default=0); make-default', { skip: SKIP }, async () => {
  {
    const relay = await startRelay();
    await agent(relay, 'A', { m: ID_A });
    await agent(relay, 'B', { m: ID_B });
    assert.equal(await reach(relay, `?m=${ID_B}`), 'B');
    assert.equal(await reach(relay, `?m=${ID_A}`), 'A');
    assert.equal(await reach(relay, ''), 'A', 'the first PC that registered');
  }
  {
    const relay = await startRelay();
    const b = await agent(relay, 'B', { m: ID_B, mayDefault: false });
    assert.equal(b.hello.isDefault, false);
    assert.equal(await reach(relay, ''), 'close 4503 PC offline', 'a PC with default=0 never becomes the default');
    assert.equal((await health(relay)).body.pcOnline, false);
    const a = await agent(relay, 'A', { m: ID_A });
    assert.equal(a.hello.isDefault, true);
    assert.equal(await reach(relay, ''), 'A');
    assert.equal(await reach(relay, `?m=${ID_B}`), 'B');

    // "Old phone links open this PC": B asks to become the default; both PCs hear about it.
    b.send({ t: 'make-default' });
    await waitFor(() => b.msgs.find((x) => x.t === 'state' && x.isDefault === true), 5000, 'state to B');
    await waitFor(() => a.msgs.find((x) => x.t === 'state' && x.isDefault === false), 5000, 'state to A');
    assert.equal(await reach(relay, ''), 'B');
    assert.equal((await health(relay, ID_B)).body.default, true);
    await waitFor(() => readState(relay)?.default === ID_B, 3000, 'the new default persisted');
  }
});

test('3 legacy slot (agent without m): reached only while no default is online', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const legacy = await agent(relay, 'L');
  assert.deepEqual(noSync(legacy.hello), { t: 'hello', relay: RELAY_VERSION, multi: true, machine: null, isDefault: false });
  assert.equal(await reach(relay, ''), 'L', 'no default yet: the legacy agent');
  assert.equal((await health(relay)).body.pcOnline, true);

  const a = await agent(relay, 'A', { m: ID_A });
  assert.equal(a.hello.isDefault, true);
  assert.equal(await reach(relay, ''), 'A', 'an online default outranks the legacy slot');

  await a.close();
  await waitFor(async () => (await health(relay, ID_A)).body.online === false, 5000, 'A offline');
  assert.equal(await reach(relay, ''), 'L', 'default offline: the legacy agent');

  await legacy.close();
  await waitFor(async () => (await health(relay)).body.pcOnline === false, 5000, 'nothing online');
  assert.equal(await reach(relay, ''), 'close 4503 PC offline');
  // The legacy slot is never persisted nor the default.
  const st = readState(relay);
  assert.equal(st.default, ID_A);
  assert.deepEqual(Object.keys(st.machines), [ID_A]);
});

test('4 RELAY_DEFAULT_MACHINE wins; make-default is stored but isDefault follows the env', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { RELAY_DEFAULT_MACHINE: ID_B } });
  const a = await agent(relay, 'A', { m: ID_A });
  assert.equal(a.hello.isDefault, false);
  const b = await agent(relay, 'B', { m: ID_B });
  assert.equal(b.hello.isDefault, true);
  assert.equal(await reach(relay, ''), 'B');

  a.send({ t: 'make-default' });
  await waitFor(() => readState(relay)?.default === ID_A, 5000, 'make-default stored');
  await waitFor(() => a.msgs.find((x) => x.t === 'state'), 5000, 'state to A');
  assert.equal(a.msgs.find((x) => x.t === 'state').isDefault, false);
  assert.match(relay.out(), /make-default ignored: RELAY_DEFAULT_MACHINE is set/);
  assert.equal((await health(relay, ID_A)).body.default, false);
  assert.equal((await health(relay, ID_B)).body.default, true);
  assert.equal(await reach(relay, ''), 'B');

  // An invalid RELAY_DEFAULT_MACHINE stops the relay at once.
  const broken = await startRelay({ env: { RELAY_DEFAULT_MACHINE: 'bad id!' }, expectExit: true });
  assert.equal(await broken.exited, 1);
  assert.match(broken.out(), /RELAY_DEFAULT_MACHINE/);
});

test('5 a second control socket with the same m replaces the first (close 4000 replaced)', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const first = await agent(relay, 'A1', { m: ID_A });
  const second = await agent(relay, 'A2', { m: ID_A });
  assert.deepEqual(await first.closed, { code: 4000, reason: 'replaced' });
  assert.equal(second.hello.isDefault, true);
  assert.equal(await reach(relay, `?m=${ID_A}`), 'A2');
  assert.equal((await health(relay, ID_A)).body.online, true, 'the old socket closing does not unregister the new one');
});

test('6 a PC going offline closes only its own pending clients; spliced sessions survive a control drop', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await agent(relay, 'A', { m: ID_A, answer: false });
  const b = await agent(relay, 'B', { m: ID_B });
  const toA = await client(relay, `?m=${ID_A}`);
  await waitFor(() => a.opens.length === 1, 5000, 'the open for A');
  const toB = await client(relay, `?m=${ID_B}`);
  toB.ws.send('x');
  await waitFor(() => toB.got.includes('B:x'), 5000, 'B echo');

  await a.close();
  assert.deepEqual(await toA.closed, { code: 4503, reason: 'PC offline' });
  toB.ws.send('y');
  await waitFor(() => toB.got.includes('B:y'), 5000, 'B still spliced');
  assert.equal(toB.ws.readyState, WebSocket.OPEN);

  // B's control socket drops: the spliced session keeps working.
  await b.close();
  toB.ws.send('z');
  await waitFor(() => toB.got.includes('B:z'), 5000, 'session survives the control drop');
});

test('7 unknown PC, bad ids, pairing tags', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await agent(relay, 'A', { m: ID_A });
  assert.equal(await reach(relay, `?m=${ID_C}`), 'close 4503 unknown PC');
  await assert.rejects(client(relay, '?m=bad!'), /400/);
  await assert.rejects(client(relay, `?pair=${'A'.repeat(32)}`), /400/, 'tags are lower-case hex');
  const t1 = tagOf('7KQ2MX9PDA');
  const t2 = tagOf('0000000000');
  assert.equal(await reach(relay, `?pair=${t1}`), 'close 4404 unknown pairing code');

  a.send({ t: 'pair', tags: [t1] });
  assert.equal(await waitFor(async () => {
    const r = await reach(relay, `?pair=${t1}`);
    return r === 'A' ? r : null;
  }, 5000, 'the tag to route'), 'A');
  // Malformed sets are ignored (the old set stays).
  a.send({ t: 'pair', tags: [t2, 'not-a-tag'] });
  a.send({ t: 'pair', tags: [t2, t2, t2, t2] });
  a.send({ t: 'pair', tags: 'x' });
  await delay(200);
  assert.equal(await reach(relay, `?pair=${t1}`), 'A');
  // A new set replaces the old one.
  a.send({ t: 'pair', tags: [t2] });
  await waitFor(async () => (await reach(relay, `?pair=${t1}`)) === 'close 4404 unknown pairing code', 5000, 'old tag gone');
  assert.equal(await reach(relay, `?pair=${t2}`), 'A');
  // m wins over pair.
  assert.equal(await reach(relay, `?m=${ID_C}&pair=${t2}`), 'close 4503 unknown PC');

  await a.close();
  await waitFor(async () => (await health(relay, ID_A)).body.online === false, 5000, 'A offline');
  assert.equal(await reach(relay, `?pair=${t2}`), 'close 4404 unknown pairing code', 'tags go with the PC');
});

test('8 /agent/data must name the PC the client was routed to', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await agent(relay, 'A', { m: ID_A, answer: false });
  await agent(relay, 'B', { m: ID_B });
  const c = await client(relay, `?m=${ID_A}`);
  c.ws.send('queued');
  await waitFor(() => a.opens.length === 1, 5000, 'the open for A');
  const id = a.opens[0];

  const wrong = track(new WebSocket(`${relay.url}/agent/data?id=${encodeURIComponent(id)}&m=${ID_B}`, { headers: AUTH }));
  assert.deepEqual(await closedOf(wrong), { code: 4404, reason: 'unknown id' });
  const noM = track(new WebSocket(`${relay.url}/agent/data?id=${encodeURIComponent(id)}`, { headers: AUTH }));
  assert.deepEqual(await closedOf(noM), { code: 4404, reason: 'unknown id' }, 'no m = the legacy slot');

  const right = dataSocket(relay, id, ID_A, 'A');
  await waitFor(() => c.got.includes('A:queued'), 5000, 'the queued frame through the right data socket');
  assert.equal(right.readyState, WebSocket.OPEN);
});

test('9 /healthz without m; RELAY_MAX_MACHINES evicts the oldest offline PC, refuses when all are online', { skip: SKIP }, async () => {
  const relay = await startRelay({ env: { RELAY_MAX_MACHINES: '2' } });
  const h0 = await health(relay);
  assert.equal(h0.cors, '*');
  assert.deepEqual(h0.body, { ok: true, relay: RELAY_VERSION, multi: true, pcOnline: false, sync: 1 });

  const a = await agent(relay, 'A', { m: ID_A, mayDefault: false });
  await a.close();
  await waitFor(async () => (await health(relay, ID_A)).body.online === false, 5000, 'A offline');
  assert.ok(Number.isFinite((await health(relay, ID_A)).body.lastSeen), 'A is remembered');
  await agent(relay, 'B', { m: ID_B });
  assert.deepEqual((await health(relay)).body, { ok: true, relay: RELAY_VERSION, multi: true, pcOnline: true, sync: 1 });

  await agent(relay, 'C', { m: ID_C });
  const ha = await health(relay, ID_A);
  assert.deepEqual({ online: ha.body.online, lastSeen: ha.body.lastSeen }, { online: false, lastSeen: null }, 'A forgotten');
  assert.deepEqual(Object.keys(readState(relay).machines).sort(), [ID_B, ID_C]);

  await assert.rejects(agent(relay, 'D', { m: ID_D }), /503/);
  assert.equal((await health(relay, ID_D)).body.lastSeen, null);
  // A known PC can always come back (replace), and the legacy slot is not counted.
  await agent(relay, 'C2', { m: ID_C });
  await agent(relay, 'L');
});

test('10 a restarted relay keeps the default and lastSeen (RELAY_DATA); a damaged file is set aside', { skip: SKIP }, async () => {
  const data = path.join(tmpDir('tp-relay-restart-'), 'data');
  const r1 = await startRelay({ data });
  await agent(r1, 'A', { m: ID_A });
  await agent(r1, 'B', { m: ID_B });
  await waitFor(() => Object.keys(readState(r1)?.machines ?? {}).length === 2, 3000, 'both persisted');
  await r1.stop();

  const r2 = await startRelay({ data });
  const b = await agent(r2, 'B', { m: ID_B });
  assert.equal(b.hello.isDefault, false, 'B connected first but A stays the default');
  const ha = await health(r2, ID_A);
  assert.equal(ha.body.default, true);
  assert.equal(ha.body.online, false);
  assert.ok(Number.isFinite(ha.body.lastSeen));
  assert.equal(await reach(r2, ''), 'close 4503 PC offline', 'the default is offline: never another PC');
  const a = await agent(r2, 'A', { m: ID_A });
  assert.equal(a.hello.isDefault, true);
  assert.equal(await reach(r2, ''), 'A');
  await r2.stop();

  fs.writeFileSync(path.join(data, 'machines.json'), '{ not json');
  const r3 = await startRelay({ data });
  assert.ok(fs.existsSync(path.join(data, 'machines.json.corrupt')));
  const b3 = await agent(r3, 'B', { m: ID_B });
  assert.equal(b3.hello.isDefault, true, 'an empty state again');
});

test('11 RELAY_DATA inside WEB_ROOT: a warning, memory only, never served', { skip: SKIP }, async () => {
  const web = tmpDir('tp-relay-webdata-');
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>t</title>');
  const data = path.join(web, 'data');
  const relay = await startRelay({ web, data });
  assert.match(relay.out(), /WARN .*inside WEB_ROOT/);
  await agent(relay, 'A', { m: ID_A });
  assert.equal(await reach(relay, ''), 'A', 'routing works from memory');
  assert.equal((await fetch(`${relay.http}/data/machines.json`)).status, 404);
  assert.equal(fs.existsSync(path.join(data, 'machines.json')), false, 'nothing written there');
  assert.equal((await fetch(`${relay.http}/`)).status, 200, 'the PWA is still served');
});

test('12 at most 32 clients per PC (1013)', { skip: SKIP }, async () => {
  const relay = await startRelay();
  const a = await agent(relay, 'A', { m: ID_A, answer: false });
  const held = [];
  for (let i = 0; i < 32; i++) held.push(await client(relay, `?m=${ID_A}`));
  await waitFor(() => a.opens.length === 32, 5000, '32 opens');
  const extra = await client(relay, `?m=${ID_A}`);
  assert.deepEqual(await extra.closed, { code: 1013, reason: 'too many connections to this PC' });
  // Closing one frees a place.
  held[0].ws.close(1000);
  await held[0].closed;
  await delay(100);
  await client(relay, `?m=${ID_A}`);
  await waitFor(() => a.opens.length === 33, 5000, 'a new open after a place was freed');
});
