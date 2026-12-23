// Conformance 80: two PCs on one relay, end to end on one runner (m3-spec §10.5). A test relay
// (relay/server.js on 127.0.0.1 with a temp RELAY_DATA) and two full stacks (engine + tp-svc, temp homes,
// port 0, unique pipes): PC A is the relay's default machine, PC B registers with default=0. A "laptop"
// pairs with A by code through the relay (/ws?pair=<tag>), is approved over A's stdin (pair.decide), then
// works in a folder of A through /ws?m=A; an "old phone" uses A's master token on /ws without m.
// Revoke, legacy off and B going offline close the right sockets and nothing else.
// Skipped without TERMPOCKET_TEST_SVC_BIN or relay/node_modules (npm ci in relay/). Never the user's relay.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, delay, gitAvailable, IS_WIN, RELAY_AVAILABLE, rpc, sha256hex, SKIP, startRelay, startStack, waitFor, wsClient } from './lib.mjs';

const A_ID = '01REMOTEPC000000000000000A';
const B_ID = '01REMOTEPC000000000000000B';
// Client addresses as the relay forwards them (it trusts X-Forwarded-For from a loopback peer): each client
// gets its own, so the engines' per-address failure limits stay apart.
const LAPTOP_IP = '203.0.113.5';
const PHONE_IP = '203.0.113.9';
const OTHER_IP = '203.0.113.77';
const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
const STEP = { timeout: 30_000 };
const DEVICE_TOKEN_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}$/;
const DEVICE_ID_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}$/;
const CODE_RE = /^[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}$/;

const skip = SKIP || (!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)');

describe('80 two PCs on one relay', { skip, timeout: 180_000 }, () => {
  let relay;
  let A;
  let B;
  let localA;
  let code;
  let paired;
  let laptop;
  let phone;
  let ws;
  let dir;

  const health = async (m) => (await fetch(`${relay.http}/healthz?m=${m}`)).json();
  const via = (ip) => ({ headers: { 'X-Forwarded-For': ip } });
  const recentEntry = async () => (await localA.call('workspace.recent', {})).find((e) => e.ws === ws);

  before(async () => {
    relay = await startRelay();
  });
  after(closeAll);

  test('1 both PCs register: A is the default, B (default=0) is not', { timeout: 120_000 }, async () => {
    A = await startStack({ machineId: A_ID, relay: { url: relay.url, key: relay.key } });
    const lineA = await A.nextLine((l) => l.t === 'relay' && l.state === 'connected' && l.isDefault === true, 'A: relay connected, isDefault');
    assert.equal(lineA.multi, true);
    assert.equal(lineA.url, relay.http, 'the relay line carries the https (here http) origin, never the key');
    assert.ok(!JSON.stringify(A.lines).includes(relay.key), 'the relay key never reaches stdout');
    B = await startStack({ machineId: B_ID, relay: { url: relay.url, key: relay.key, mayDefault: false } });
    const lineB = await B.nextLine((l) => l.t === 'relay' && l.state === 'connected' && l.isDefault === false && l.multi === true, 'B: relay connected, not default');
    assert.equal(lineB.version, lineA.version);
  });

  test('2 /healthz?m= shows both online', STEP, async () => {
    const ha = await health(A_ID);
    assert.equal(ha.online, true);
    assert.equal(ha.default, true);
    const hb = await health(B_ID);
    assert.equal(hb.online, true);
    assert.equal(hb.default, false);
  });

  test('3 a local client on A starts pairing', STEP, async () => {
    localA = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    assert.equal(localA.info.deviceId, 'local');
    assert.ok(localA.info.features.includes('devices'));
    const begin = await localA.call('pair.begin', {});
    assert.match(begin.code, CODE_RE);
    assert.equal(begin.machineId, A_ID);
    assert.ok(begin.link === null || begin.link.includes(`?m=${A_ID}#pair=`), begin.link);
    code = begin.code;
  });

  test('4 the laptop exchanges the code through the relay (/ws?pair=<tag>); A approves on stdin', { timeout: 60_000 }, async () => {
    const tag = sha256hex(`termpocket-pair\n${code.replace('-', '')}`).slice(0, 32);
    // The tag reaches the relay on A's control socket: retry while the relay does not know it yet (4404).
    const c = await waitFor(
      async () => {
        const s = await wsClient(`${relay.url}/ws?pair=${tag}`, via(LAPTOP_IP));
        const early = await Promise.race([s.closed, delay(300).then(() => null)]);
        return early ? null : s;
      },
      15_000,
      'the relay to route the pairing tag to A',
    );
    const result = c.request('pair.exchange', { code, name: 'LAPTOP-B', kind: 'computer', client: 'desktop' }, 60_000);
    const waiting = await c.waitEvent('pair.waiting', () => true, 15_000);
    assert.ok(Number.isFinite(waiting.p.expires));
    assert.equal(typeof waiting.p.pc, 'string');

    const req = await A.nextLine((l) => l.t === 'pair.request' && l.name === 'LAPTOP-B', 'the pair.request line');
    assert.equal(req.via, 'relay');
    assert.equal(req.kind, 'computer');
    assert.equal(req.ip, LAPTOP_IP);
    await localA.waitEvent('pair.pending', (p) => p.req === req.req, 10_000);
    A.control({ t: 'pair.decide', req: req.req, allow: true });

    const frame = await result;
    assert.equal(frame.ok, true, JSON.stringify(frame));
    paired = frame.r;
    assert.match(paired.token, DEVICE_TOKEN_RE);
    assert.match(paired.deviceId, DEVICE_ID_RE);
    assert.ok(paired.token.startsWith(`${paired.deviceId}.`));
    assert.equal(paired.machineId, A_ID);
    assert.equal(paired.scope, 'full');
    assert.ok(paired.routes.some((r) => r.kind === 'relay' && r.url === relay.http), JSON.stringify(paired.routes));
    assert.deepEqual(await c.closed, { code: 1000, reason: 'paired' });
    const done = await A.nextLine((l) => l.t === 'pair.done' && l.req === req.req, 'the pair.done line');
    assert.equal(done.result, 'allowed');
    assert.equal(done.deviceId, paired.deviceId);
    assert.ok(!JSON.stringify(A.lines).includes(paired.token), 'the device token never reaches stdout');
    assert.ok(!A.engineLog.includes(paired.token), 'nor stderr');
    assert.ok(!A.engineLog.includes(code) && !A.engineLog.includes(code.replace('-', '')), 'the code (either form) never reaches stderr');
    assert.ok(!JSON.stringify(A.lines).includes(code.replace('-', '')), 'nor stdout');
  });

  test('5 the laptop authenticates on /ws?m=A with its device token', STEP, async () => {
    laptop = await wsClient(`${relay.url}/ws?m=${A_ID}`, via(LAPTOP_IP));
    const info = await laptop.call('auth', { token: paired.token, client: 'desktop', device: 'NOT-THE-STORED-NAME' });
    assert.equal(info.deviceId, paired.deviceId);
    assert.equal(info.machineId, A_ID);
    assert.equal(info.scope, 'full');
    const ev = await localA.waitEvent('device.connected', (p) => p.deviceId === paired.deviceId, 10_000);
    assert.equal(ev.p.name, 'LAPTOP-B', 'the stored name wins');
    assert.equal(ev.p.via, 'relay');
    const line = await A.nextLine((l) => l.t === 'device.connected' && l.id === paired.deviceId, 'the device.connected line');
    assert.equal(line.name, 'LAPTOP-B');
    assert.equal(line.via, 'relay');
  });

  test('6 the laptop opens a folder of A: A hears about it, Recent shows it open on LAPTOP-B via relay', STEP, async () => {
    dir = path.join(A.work, 'proj');
    fs.mkdirSync(dir, { recursive: true });
    const before = localA.eventsOf('workspace.changed', (p) => p.reason === 'recent').length;
    ws = (await laptop.call('workspace.open', { path: dir })).ws;
    await waitFor(() => localA.eventsOf('workspace.changed', (p) => p.reason === 'recent').length > before, 10_000, 'workspace.changed {reason:recent} on A');
    const entry = await waitFor(async () => {
      const e = await recentEntry();
      return e && e.openOn.some((o) => o.deviceId === paired.deviceId) ? e : null;
    }, 10_000, 'openOn with the laptop');
    const mine = entry.openOn.filter((o) => o.deviceId === paired.deviceId);
    assert.equal(mine.length, 1, 'one entry per device');
    assert.equal(mine[0].device, 'LAPTOP-B');
    assert.equal(mine[0].via, 'relay');
    assert.ok(Number.isFinite(mine[0].since));
  });

  test('7 files and git over the relay', STEP, async (t) => {
    const content = 'written over the relay\n';
    await laptop.call('fs.write', { ws, path: 'hello.txt', content });
    assert.equal(fs.readFileSync(path.join(dir, 'hello.txt'), 'utf8'), content);
    const read = await laptop.call('fs.read', { ws, path: 'hello.txt' });
    assert.equal(read.content, content);
    if (!gitAvailable()) return t.skip('git is not installed on this runner');
    await laptop.call('git.init', { ws });
    const status = await waitFor(async () => {
      const st = await laptop.call('git.status', { ws });
      return Array.isArray(st.repos) && st.repos.length > 0 ? st : null;
    }, 15_000, 'git.status to list the new repository');
    assert.ok(status.repos.length >= 1);
  });

  test('8 a terminal created by the laptop is visible to A', STEP, async (t) => {
    let session;
    try {
      session = await laptop.call('pty.create', { ws, shell: SHELL, cols: 80, rows: 24 });
    } catch (err) {
      return t.skip(`no terminal can be started on this runner (${err.message})`);
    }
    await laptop.call('pty.input', { id: session.id, d: 'echo hi\r' });
    const attached = await localA.call('pty.attach', { id: session.id });
    const text = () => attached.buffer + localA.eventsOf('pty.data', (p) => p.id === session.id).map((e) => e.p.d).join('');
    await waitFor(() => text().includes('hi'), 15_000, '"hi" in the terminal on A');
    await waitFor(async () => (await recentEntry())?.terminals?.live === 1, 10_000, 'terminals.live = 1');
    await localA.call('pty.kill', { id: session.id });
  });

  test('9 an old phone without m reaches A (the default) with the master token; m=B never reaches A', STEP, async () => {
    phone = await wsClient(`${relay.url}/ws`, via(PHONE_IP));
    const info = await phone.call('auth', { token: A.token, client: 'pwa', device: 'Old phone' });
    assert.equal(info.deviceId, 'legacy');
    assert.equal(info.machineId, A_ID);
    // Routing proof (once: one failure on B's limiter only).
    const wrong = await wsClient(`${relay.url}/ws?m=${B_ID}`, via(OTHER_IP));
    const f = await wrong.request('auth', { token: A.token, client: 'pwa' });
    assert.equal(f.ok, false);
    assert.equal(f.e, 'bad token');
    assert.equal((await wrong.closed).code, 4401);
  });

  test('10 revoking the laptop closes its socket (4401 revoked); its token stops working', STEP, async () => {
    const r = await localA.call('devices.revoke', { id: paired.deviceId });
    assert.equal(r.revoked, true);
    assert.ok(r.closed >= 1);
    assert.deepEqual(await laptop.closed, { code: 4401, reason: 'revoked' });
    const again = await wsClient(`${relay.url}/ws?m=${A_ID}`, via(LAPTOP_IP));
    const f = await again.request('auth', { token: paired.token, client: 'desktop' });
    assert.equal(f.ok, false);
    assert.equal((await again.closed).code, 4401);
  });

  test('11 legacy pairing off: the old phone is closed and refused; This PC keeps the master token', STEP, async () => {
    const r = await localA.call('devices.legacy', { enabled: false });
    assert.equal(r.enabled, false);
    assert.deepEqual(await phone.closed, { code: 4401, reason: 'legacy pairing turned off' });
    const phone2 = await wsClient(`${relay.url}/ws`, via(PHONE_IP));
    const f = await phone2.request('auth', { token: A.token, client: 'pwa' });
    assert.equal(f.ok, false);
    const local2 = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    assert.equal(local2.info.deviceId, 'local');
  });

  test('12 B goes offline: /healthz?m=B says so, /ws?m=B gets 4503, A is unaffected', STEP, async () => {
    await B.stopEngine();
    const hb = await waitFor(async () => {
      const h = await health(B_ID);
      return h.online === false ? h : null;
    }, 15_000, 'B offline on the relay');
    assert.ok(Number.isFinite(hb.lastSeen));
    assert.equal(hb.default, false);
    const c = await wsClient(`${relay.url}/ws?m=${B_ID}`, via(OTHER_IP));
    assert.deepEqual(await c.closed, { code: 4503, reason: 'PC offline' });
    const ha = await health(A_ID);
    assert.equal(ha.online, true);
    assert.equal(ha.default, true);
    const list = await localA.call('devices.list', {});
    assert.equal(list.legacy.enabled, false);
    assert.ok(!list.devices.some((d) => d.id === paired.deviceId), 'the revoked laptop is gone');
  });
});
