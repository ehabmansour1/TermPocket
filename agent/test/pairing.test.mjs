// Pairing with a code, per-device tokens and the devices.* / pair.* / relay.share methods (PROTOCOL.md
// §10.13), end to end against an in-process createAgentServer.
//
// Every test builds its own stack: a temp config folder, port 0, a fake PTY spawn (no real shell), its own
// rate limiter. loadConfig() is never called, so the user's real config, agent and port are never touched.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { WebSocket, WebSocketServer } from 'ws';

import { createAgentServer, createPhoneRegistry, VERSION, LEGACY_OFF, agentProof, extensionProof } from '../src/server.js';
import { createDeviceStore, DEVICE_ID_RE, DEVICE_TOKEN_RE } from '../src/devices.js';
import { createPairing, normalizeCode, formatCode, pairTag, CODE_ALPHABET, E_DENIED_TIMEOUT, E_PAIR_USED } from '../src/pairing.js';
import { createRelayAdmin } from '../src/relayAdmin.js';
import { createPtyFacade } from '../src/ptyFacade.js';
import { createVscodeHub } from '../src/vscodeHub.js';
import { createLogRing } from '../src/monitor.js';

const TOKEN = crypto.randomBytes(32).toString('base64url');
const MACHINE_ID = '01JTESTMACHINE000000000000';
const RELAY = { url: 'wss://pc.example.com', key: 'k'.repeat(40), mayDefault: true, app: false };
const ROUTES = [{ kind: 'relay', url: 'https://pc.example.com' }];
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
/** Headers of a socket the relay bridge opens (loopback + X-TermPocket-Via: relay). */
const viaRelay = (ip = '203.0.113.9') => ({ 'X-Forwarded-For': ip, 'X-TermPocket-Via': 'relay' });

let tmp;
let seq = 0;
const cleanups = [];

before(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-pairing-'));
});
after(async () => {
  for (const c of cleanups.splice(0).reverse()) {
    try {
      await c();
    } catch {
      /* best effort */
    }
  }
  await delay(100);
  try {
    fs.rmSync(tmp, { recursive: true, force: true });
  } catch {
    /* Windows may still hold a handle briefly */
  }
});

async function waitFor(fn, timeoutMs = 5000, what = 'condition') {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(15);
  }
}

/** A minimal RPC peer: `call` resolves with the whole response frame; events are recorded. */
class Peer {
  static open(port, { pathname = '/ws', headers = {} } = {}) {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(`ws://127.0.0.1:${port}${pathname}`, { headers });
      const peer = new Peer(ws);
      ws.once('open', () => resolve(peer));
      ws.once('error', reject);
      // Refused at connect time (4429, legacy off on /vscode): resolve anyway, `closed` tells why.
      ws.once('close', () => resolve(peer));
    });
  }

  constructor(ws) {
    this.ws = ws;
    this.id = 0;
    this.waiting = new Map();
    this.events = [];
    this.closed = new Promise((resolve) => ws.once('close', (code, reason) => resolve({ code, reason: String(reason) })));
    ws.on('message', (data) => {
      const m = JSON.parse(String(data));
      if (m.t === 'res' && this.waiting.has(m.id)) {
        this.waiting.get(m.id)(m);
        this.waiting.delete(m.id);
      } else if (m.t === 'evt') this.events.push(m);
    });
    ws.on('close', () => {
      for (const r of this.waiting.values()) r({ t: 'res', ok: false, e: 'socket closed', closed: true });
      this.waiting.clear();
    });
  }

  call(m, p = {}) {
    return new Promise((resolve) => {
      if (this.ws.readyState !== WebSocket.OPEN) return resolve({ t: 'res', ok: false, e: 'socket closed', closed: true });
      const id = ++this.id;
      this.waiting.set(id, resolve);
      this.ws.send(JSON.stringify({ t: 'req', id, m, p }));
    });
  }

  /** The result of a successful call (throws with the error otherwise). */
  async ok(m, p) {
    const r = await this.call(m, p);
    if (!r.ok) throw Object.assign(new Error(`${m}: ${r.e}`), { code: r.code });
    return r.r;
  }

  waitEvent(ev, pred = () => true, timeoutMs = 5000) {
    return waitFor(() => this.events.find((e) => e.ev === ev && pred(e.p))?.p, timeoutMs, `event ${ev}`);
  }

  close() {
    this.ws.close();
    return this.closed;
  }
}

/**
 * One agent: {port, server, devices, pairing, lines (managed lines), logText(), secrets, local (an
 * authenticated socket of this PC), connect(opts), close()}.
 */
async function stack({ approvalMs = 120_000, now, rateLimit, pairingMode = 'code', relay = RELAY } = {}) {
  const dir = path.join(tmp, `s${++seq}`);
  const web = path.join(dir, 'web');
  fs.mkdirSync(web, { recursive: true });
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>fixture</title>');
  const config = {
    token: TOKEN,
    host: '127.0.0.1',
    port: 0,
    machineId: MACHINE_ID,
    configDir: dir,
    allowedHosts: [],
    publicUrl: undefined,
    defaultShell: process.platform === 'win32' ? 'cmd.exe' : 'sh',
    scrollbackBytes: 65536,
  };
  // Every log line, unredacted: no code path may log a secret (§5.4).
  const logLines = [];
  const ring = createLogRing(500);
  const mk = (scope) => {
    const write = (level) => (...args) => {
      const text = args.map((a) => (a instanceof Error ? a.message : typeof a === 'string' ? a : JSON.stringify(a))).join(' ');
      logLines.push(`${level} [${scope}] ${text}`);
      ring.push(level, scope, text);
    };
    return { info: write('INFO'), warn: write('WARN'), error: write('ERROR'), debug: write('DEBUG'), child: (s) => mk(s) };
  };
  const log = mk('test');
  const lines = [];
  const secrets = [];
  const devices = createDeviceStore({ file: path.join(dir, 'devices.json'), log: log.child('devices') });
  let server = null;
  const pairing = createPairing({
    devices,
    log: log.child('pairing'),
    hostname: 'TESTPC',
    machineId: MACHINE_ID,
    routes: () => ROUTES,
    linkBase: () => 'https://pc.example.com',
    onLine: (l) => lines.push(l),
    onLocalEvent: (ev, p) => server?.notifyLocal(ev, p),
    onSecret: (s) => {
      secrets.push(s);
      ring.addSecret(s);
    },
    approvalMs,
  });
  const registry = createPhoneRegistry();
  // The terminals of an engine without the app (D23): the pty.* methods exist, no terminal ever starts.
  const pty = createPtyFacade({ svc: null, registry, log: log.child('pty') });
  const hub = createVscodeHub({ log: log.child('vscode'), registry, pty, version: VERSION, callTimeoutMs: 400 });
  const relayAdmin = createRelayAdmin({ configDir: dir, devices, getRelay: () => relay, onChanged: () => server?.notifyLocal('devices.changed', {}), log: log.child('relay') });
  server = createAgentServer({
    config,
    log: log.child('server'),
    registry,
    handlerSets: [pty, hub, relayAdmin],
    webRoot: web,
    authTimeoutMs: 2000,
    devices,
    pairing,
    pairingMode,
    routes: () => ROUTES,
    onDeviceConnected: (d) => lines.push({ t: 'device.connected', ...d }),
    ...(now ? { now } : {}),
    ...(rateLimit ? { rateLimit } : {}),
  });
  const { port } = await server.listen(0, '127.0.0.1');
  const peers = [];
  const connect = async (opts = {}) => {
    const p = await Peer.open(port, opts);
    peers.push(p);
    return p;
  };
  /** A socket authenticated with `token`; resolves {peer, res} (res = the auth response frame). */
  const authed = async (token, { headers = {}, ...params } = {}) => {
    const peer = await connect({ headers });
    const res = await peer.call('auth', { token, client: 'test', ...params });
    return { peer, res };
  };
  const local = (await authed(TOKEN)).peer;
  const st = {
    port,
    config,
    server,
    devices,
    pairing,
    lines,
    secrets,
    ring,
    logText: () => logLines.join('\n'),
    local,
    connect,
    authed,
    async close() {
      for (const p of peers) p.ws.terminate();
      await server.close();
      await hub.dispose();
      await pty.dispose();
      pairing.dispose();
      devices.dispose();
    },
  };
  cleanups.push(() => st.close());
  return st;
}

/** Start a pairing on `st` with a code from pair.begin; resolves {phone, answer (promise), pending}. */
async function startExchange(st, { code, name = 'Pixel 9', kind = 'phone', headers = viaRelay() } = {}) {
  const c = code ?? (await st.local.ok('pair.begin', {})).code;
  const phone = await st.connect({ headers });
  const answer = phone.call('pair.exchange', { code: c, name, kind });
  const pending = await st.local.waitEvent('pair.pending', (p) => p.name === name);
  return { phone, answer, pending, code: c };
}

/** A complete pairing (approved on this PC) → {deviceId, token, code}. */
async function pairDevice(st, opts = {}) {
  const { answer, pending, code } = await startExchange(st, opts);
  assert.deepEqual(await st.local.ok('pair.approve', { req: pending.req, allow: true }), { result: 'allowed' });
  const res = await answer;
  assert.equal(res.ok, true, JSON.stringify(res));
  return { ...res.r, code };
}

function getText(port, pathname, headers = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path: pathname, headers: { Host: `127.0.0.1:${port}`, ...headers } }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, text: Buffer.concat(chunks).toString('utf8') }));
    });
    req.on('error', reject);
    req.end();
  });
}

const pageCode = (html) => html.match(/[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}/)?.[0] ?? null;

describe('pairing with a code', () => {
  test('1. pair.begin from this PC: code and link; from a proxied socket: E_FORBIDDEN', async () => {
    const st = await stack();
    const r = await st.local.ok('pair.begin', {});
    assert.match(r.code, /^[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}$/);
    assert.match(r.pairId, /^pp_/);
    assert.equal(r.machineId, MACHINE_ID);
    assert.equal(r.name, 'TESTPC');
    assert.deepEqual(r.routes, ROUTES);
    assert.ok(r.expiresAt > Date.now() + 9 * 60_000);
    assert.equal(r.link, `https://pc.example.com/?m=${MACHINE_ID}#pair=${r.code.replace('-', '')}`);
    assert.deepEqual((await st.local.call('pair.begin', { scope: 'view' })).code, 'E_BADPARAM');

    const { peer: proxied, res } = await st.authed(TOKEN, { headers: { 'X-Forwarded-For': '203.0.113.7' } });
    assert.equal(res.ok, true, 'legacy pairing is on: the master token works from another device');
    assert.equal(res.r.deviceId, 'legacy');
    const refused = await proxied.call('pair.begin', {});
    assert.equal(refused.ok, false);
    assert.equal(refused.code, 'E_FORBIDDEN');
    assert.equal((await proxied.call('pair.approve', { req: 'r_whatever00', allow: true })).code, 'E_FORBIDDEN');
    assert.equal((await proxied.call('devices.legacy', { enabled: false })).code, 'E_FORBIDDEN');
  });

  test('2. exchange over the relay: pair.waiting, pair.pending, approve → token; auth → d_…, routes, stored name', async () => {
    const st = await stack();
    const { phone, answer, pending, code } = await startExchange(st, { name: 'Pixel 9', kind: 'phone' });
    const waiting = await phone.waitEvent('pair.waiting');
    assert.equal(waiting.pc, 'TESTPC');
    assert.ok(waiting.expires > Date.now());
    assert.match(pending.req, /^r_[A-Za-z0-9_-]{8,40}$/);
    assert.equal(pending.kind, 'phone');
    assert.equal(pending.via, 'relay');
    assert.equal(pending.ip, '203.0.113.9');
    assert.equal(st.server.status().devices.pending, 1);
    assert.deepEqual((await st.local.ok('devices.list', {})).pending.map((x) => x.req), [pending.req]);
    assert.deepEqual(st.lines.find((l) => l.t === 'pair.request'), { t: 'pair.request', ...pending });

    assert.deepEqual(await st.local.ok('pair.approve', { req: pending.req, allow: true }), { result: 'allowed' });
    const res = await answer;
    assert.equal(res.ok, true);
    assert.match(res.r.deviceId, DEVICE_ID_RE);
    assert.match(res.r.token, DEVICE_TOKEN_RE);
    assert.equal(res.r.machineId, MACHINE_ID);
    assert.equal(res.r.name, 'TESTPC');
    assert.equal(res.r.scope, 'full');
    assert.deepEqual(res.r.routes, ROUTES);
    assert.deepEqual(await phone.closed, { code: 1000, reason: 'paired' });
    const done = await st.local.waitEvent('pair.done', (p) => p.req === pending.req);
    assert.deepEqual(done, { req: pending.req, result: 'allowed', deviceId: res.r.deviceId, name: 'Pixel 9' });
    assert.deepEqual(st.lines.find((l) => l.t === 'pair.done'), { t: 'pair.done', req: pending.req, result: 'allowed', deviceId: res.r.deviceId });
    await st.local.waitEvent('devices.changed');
    // A second answer changes nothing.
    assert.equal((await st.local.call('pair.approve', { req: pending.req, allow: false })).code, 'E_PAIR');

    // The device connects with its token; the stored name wins over what auth says.
    const { peer, res: auth } = await st.authed(res.r.token, { headers: viaRelay(), device: 'DESKTOP-PC' });
    assert.equal(auth.ok, true, JSON.stringify(auth));
    assert.equal(auth.r.deviceId, res.r.deviceId);
    assert.equal(auth.r.scope, 'full');
    assert.deepEqual(auth.r.routes, ROUTES);
    assert.ok(auth.r.features.includes('devices'));
    const phoneRow = st.server.status().phones.find((x) => x.deviceId === res.r.deviceId);
    assert.equal(phoneRow.device, 'Pixel 9');
    assert.equal(phoneRow.via, 'relay');
    const list = await st.local.ok('devices.list', {});
    const row = list.devices.find((d) => d.id === res.r.deviceId);
    assert.equal(row.name, 'Pixel 9');
    assert.equal(row.online, true);
    assert.equal(row.via, 'relay');
    assert.equal(row.relayKeyShared, false);
    assert.equal(list.legacy.enabled, true);
    assert.equal(list.you, 'local');
    // The device sees itself as `current` and no pending requests.
    const own = await peer.ok('devices.list', {});
    assert.equal(own.you, res.r.deviceId);
    assert.equal(own.devices.find((d) => d.id === res.r.deviceId).current, true);
    assert.deepEqual(own.pending, []);
    assert.equal(own.devices[0].relayKeyShared, undefined);
    // Re-auth with the same token: same device; with the master token on that socket: refused.
    assert.equal((await peer.ok('auth', { token: res.r.token })).deviceId, res.r.deviceId);
    assert.equal((await peer.call('auth', { token: TOKEN })).ok, false);
    // The code is spent.
    assert.equal(normalizeCode(code), code.replace('-', ''));
  });

  test('3. deny → E_DENIED, close 4403; nobody answers → E_DENIED, pair.done expired', async () => {
    const st = await stack({ approvalMs: 300 });
    const a = await startExchange(st, { name: 'Denied' });
    assert.deepEqual(await st.local.ok('pair.approve', { req: a.pending.req, allow: false }), { result: 'denied' });
    const res = await a.answer;
    assert.equal(res.ok, false);
    assert.equal(res.code, 'E_DENIED');
    assert.equal((await a.phone.closed).code, 4403);
    assert.ok(st.lines.some((l) => l.t === 'pair.done' && l.req === a.pending.req && l.result === 'denied'));

    const b = await startExchange(st, { name: 'Timeout' });
    const res2 = await b.answer;
    assert.equal(res2.ok, false);
    assert.equal(res2.code, 'E_DENIED');
    assert.equal(res2.e, E_DENIED_TIMEOUT);
    assert.match(res2.e, /nobody answered/);
    assert.equal((await b.phone.closed).code, 4403);
    assert.deepEqual(st.lines.find((l) => l.t === 'pair.done' && l.req === b.pending.req), { t: 'pair.done', req: b.pending.req, result: 'expired' });
    assert.equal(st.devices.list().length, 0);

    // A device that goes away while waiting: cancelled; a late Allow adds nothing.
    const c = await startExchange(st, { name: 'Gone' });
    c.phone.ws.terminate();
    await waitFor(() => st.lines.some((l) => l.t === 'pair.done' && l.req === c.pending.req && l.result === 'cancelled'), 5000, 'cancelled');
    assert.equal((await st.local.call('pair.approve', { req: c.pending.req, allow: true })).code, 'E_PAIR');
    assert.equal(st.devices.list().length, 0);
  });

  test('4. wrong codes: E_PAIR, 4401, counted; 10 void the live code; the 11th from that IP → 4429', async () => {
    const st = await stack();
    const { code } = await st.local.ok('pair.begin', {});
    const wrong = code === '00000-00000' ? '11111-11111' : '00000-00000';
    const before = st.server.status().security.authFailures;
    for (let i = 0; i < 10; i++) {
      const p = await st.connect({ headers: viaRelay('203.0.113.50') });
      const res = await p.call('pair.exchange', { code: wrong, name: 'Guess', kind: 'phone' });
      assert.equal(res.ok, false);
      assert.equal(res.code, 'E_PAIR');
      assert.deepEqual(await p.closed, { code: 4401, reason: 'bad pairing code' });
    }
    assert.equal(st.server.status().security.authFailures, before + 10);
    // A malformed code is a typo, not a guess: E_BADPARAM, nothing counted.
    const typo = await st.connect({ headers: viaRelay('203.0.113.51') });
    assert.equal((await typo.call('pair.exchange', { code: 'ABC', name: 'x' })).code, 'E_BADPARAM');
    assert.equal((await typo.closed).code, 4401);
    assert.equal(st.server.status().security.authFailures, before + 10);
    // The 11th attempt from the same IP: refused at once.
    const blocked = await st.connect({ headers: viaRelay('203.0.113.50') });
    assert.equal((await blocked.closed).code, 4429);
    // The right code from elsewhere: voided after 10 wrong codes.
    const late = await st.connect({ headers: viaRelay('203.0.113.52') });
    const res = await late.call('pair.exchange', { code, name: 'Late', kind: 'phone' });
    assert.equal(res.code, 'E_PAIR');
    assert.equal(st.pairing.pending().length, 0);
  });

  test('5. a code works once; three pending requests → E_BUSY', async () => {
    const st = await stack();
    const first = await pairDevice(st, { name: 'First' });
    const again = await st.connect({ headers: viaRelay('203.0.113.60') });
    const res = await again.call('pair.exchange', { code: first.code, name: 'Second', kind: 'phone' });
    assert.equal(res.code, 'E_PAIR');
    assert.equal(res.e, E_PAIR_USED);

    const a = await startExchange(st, { name: 'A' });
    const b = await startExchange(st, { name: 'B' });
    const c = await startExchange(st, { name: 'C' });
    const { code } = await st.local.ok('pair.begin', {});
    const busy = await st.connect({ headers: viaRelay('203.0.113.61') });
    const r = await busy.call('pair.exchange', { code, name: 'D', kind: 'phone' });
    assert.equal(r.code, 'E_BUSY');
    assert.deepEqual(await busy.closed, { code: 4401, reason: 'busy' });
    for (const x of [a, b, c]) await st.local.ok('pair.approve', { req: x.pending.req, allow: false });
    // E_BUSY did not burn the code (7d).
    const d = await startExchange(st, { code, name: 'D' });
    await st.local.ok('pair.approve', { req: d.pending.req, allow: true });
    assert.equal((await d.answer).ok, true);
  });

  test('6. devices.revoke: closes the device (4401 revoked), its token fails; self-revoke; not another device', async () => {
    const st = await stack();
    const one = st.devices.mint({ name: 'One', kind: 'phone', via: 'relay' });
    const two = st.devices.mint({ name: 'Two', kind: 'computer', via: 'relay' });
    const three = st.devices.mint({ name: 'Three', kind: 'browser', via: 'relay' });
    const { peer: p1 } = await st.authed(one.token, { headers: viaRelay() });
    const { peer: p3 } = await st.authed(three.token, { headers: viaRelay() });
    // A device cannot revoke another one.
    assert.equal((await p3.call('devices.revoke', { id: two.device.id })).code, 'E_FORBIDDEN');
    assert.equal((await p3.call('devices.kick', { id: one.device.id })).code, 'E_FORBIDDEN');
    // This PC revokes One.
    const r = await st.local.ok('devices.revoke', { id: one.device.id });
    assert.deepEqual(r, { revoked: true, closed: 1, relayKeyShared: false });
    assert.deepEqual(await p1.closed, { code: 4401, reason: 'revoked' });
    const { peer: retry, res } = await st.authed(one.token, { headers: viaRelay() });
    assert.equal(res.ok, false);
    assert.equal((await retry.closed).code, 4401);
    assert.equal((await st.local.call('devices.revoke', { id: one.device.id })).code, 'E_NODEVICE');
    // Three revokes itself: it gets the answer, then the close.
    assert.deepEqual(await p3.ok('devices.revoke', { id: three.device.id }), { revoked: true, closed: 1, relayKeyShared: false });
    assert.deepEqual(await p3.closed, { code: 4401, reason: 'revoked' });
    assert.deepEqual(st.devices.list().map((d) => d.name), ['Two']);
  });

  test('7. legacy off: other devices lose the master token (also /vscode); this PC and the self-test keep it', async () => {
    const st = await stack();
    const dev = st.devices.mint({ name: 'Tab', kind: 'browser', via: 'tailscale' });
    const { peer: oldPhone, res } = await st.authed(TOKEN, { headers: { 'X-Forwarded-For': '203.0.113.70' } });
    assert.equal(res.r.deviceId, 'legacy');
    // A /vscode connection over a TCP forward (no proxy header, a .ts.net Host): allowed while legacy is on.
    const remoteExt = await vscodeHello(st.port, { Host: 'pc.tailnet.ts.net' }, 'remote-window');
    assert.equal(remoteExt.res.ok, true, JSON.stringify(remoteExt.res));

    const off = await st.local.ok('devices.legacy', { enabled: false });
    assert.equal(off.enabled, false);
    assert.equal(off.closed, 2);
    assert.deepEqual(await oldPhone.closed, { code: 4401, reason: LEGACY_OFF });
    assert.deepEqual(await remoteExt.peer.closed, { code: 4401, reason: LEGACY_OFF });
    assert.equal(st.server.status().devices.legacyEnabled, false);
    assert.equal(JSON.parse(fs.readFileSync(path.join(st.config.configDir, 'devices.json'), 'utf8')).legacy.enabled, false);

    // A proxied master token: refused with the reason.
    const { peer: refused, res: r1 } = await st.authed(TOKEN, { headers: { 'X-Forwarded-For': '203.0.113.71' } });
    assert.equal(r1.ok, false);
    assert.deepEqual(await refused.closed, { code: 4401, reason: LEGACY_OFF });
    // This PC: still fine.
    const { res: r2 } = await st.authed(TOKEN);
    assert.equal(r2.r.deviceId, 'local');
    // A loopback socket without proxy headers but with a .ts.net Host (a TCP forward): not this PC.
    const { peer: tcp, res: r3 } = await st.authed(TOKEN, { headers: { Host: 'pc.tailnet.ts.net' } });
    assert.equal(r3.ok, false);
    assert.equal((await tcp.closed).code, 4401);
    const { peer: tcpDev, res: r4 } = await st.authed(dev.token, { headers: { Host: 'pc.tailnet.ts.net' } });
    assert.equal(r4.ok, true, 'a device token works through the forward');
    assert.equal((await tcpDev.call('pair.begin', {})).code, 'E_FORBIDDEN', 'and it is not this PC');
    assert.equal(st.server.status().phones.find((x) => x.deviceId === dev.device.id).via, 'tailscale');
    // /vscode: refused through the forward (before the challenge), fine from 127.0.0.1.
    const blocked = await Peer.open(st.port, { pathname: '/vscode', headers: { Host: 'pc.tailnet.ts.net' } });
    assert.deepEqual(await blocked.closed, { code: 4401, reason: LEGACY_OFF });
    const localExt = await vscodeHello(st.port, {}, 'local-window');
    assert.equal(localExt.res.ok, true, JSON.stringify(localExt.res));

    // The self-test's public round trip (a marked socket through a proxy) still works.
    const proxy = await startProxy(st.port);
    st.config.publicUrl = proxy.url;
    st.config.allowedHosts = [proxy.url];
    try {
      const r = await new Promise((resolve, reject) => {
        const req = http.request(
          { host: '127.0.0.1', port: st.port, method: 'POST', path: '/status/selftest', headers: { Host: `127.0.0.1:${st.port}`, 'X-TermPocket-Monitor': '1' } },
          (res) => {
            let text = '';
            res.on('data', (c) => (text += c));
            res.on('end', () => resolve(JSON.parse(text)));
          },
        );
        req.on('error', reject);
        req.end();
      });
      assert.equal(r.ok, true, JSON.stringify(r));
      assert.ok(proxy.connections() > 0, 'the round trip went through the proxy');
    } finally {
      await proxy.close();
    }
    // Back on: the master token works from other devices again.
    await st.local.ok('devices.legacy', { enabled: true });
    assert.equal((await st.authed(TOKEN, { headers: { 'X-Forwarded-For': '203.0.113.72' } })).res.ok, true);
  });

  test('7b. rename is for this PC only; relay.share: never a phone, a computer gets the key and is marked', async () => {
    const st = await stack();
    const phone = st.devices.mint({ name: 'Phone', kind: 'phone', via: 'relay' });
    const laptop = st.devices.mint({ name: 'Laptop', kind: 'computer', via: 'relay' });
    const { peer: pp } = await st.authed(phone.token, { headers: viaRelay() });
    const { peer: lp } = await st.authed(laptop.token, { headers: viaRelay() });
    assert.equal((await lp.call('devices.rename', { id: laptop.device.id, name: 'DESKTOP-PC' })).code, 'E_FORBIDDEN');
    assert.equal((await pp.call('relay.share', {})).code, 'E_FORBIDDEN');
    const { res: legacy } = await st.authed(TOKEN, { headers: viaRelay() });
    assert.equal(legacy.r.deviceId, 'legacy');
    assert.equal(st.devices.get(laptop.device.id).relayKeyShared, false);

    const shared = await lp.ok('relay.share', {});
    assert.deepEqual(shared, { url: RELAY.url, key: RELAY.key });
    const row = (await st.local.ok('devices.list', {})).devices.find((d) => d.id === laptop.device.id);
    assert.equal(row.relayKeyShared, true);
    assert.ok(!st.logText().includes(RELAY.key), 'the key is never logged');
    // This PC renames; the open socket shows the new name.
    assert.equal((await st.local.ok('devices.rename', { id: laptop.device.id, name: 'Work laptop' })).name, 'Work laptop');
    assert.equal(st.server.status().phones.find((x) => x.deviceId === laptop.device.id).device, 'Work laptop');
    const revoked = await st.local.ok('devices.revoke', { id: laptop.device.id });
    assert.equal(revoked.relayKeyShared, true);
    // relay.set / makeDefault: this PC only.
    assert.equal((await pp.call('relay.set', { url: 'wss://pc.example.com', key: 'x'.repeat(40) })).code, 'E_FORBIDDEN');
    assert.equal((await pp.call('relay.makeDefault', {})).code, 'E_FORBIDDEN');
    assert.equal((await st.local.call('relay.set', { url: 'https://pc.example.com', key: 'x'.repeat(40) })).code, 'E_BADPARAM');
    assert.equal((await st.local.call('relay.set', { url: 'wss://pc.example.com/path', key: 'x'.repeat(40) })).code, 'E_BADPARAM');
    assert.equal((await st.local.call('relay.set', { url: 'wss://pc.example.com', key: 'short' })).code, 'E_BADPARAM');
    // url:null removes only a relay.json the app wrote (renamed to relay.json.removed).
    const relayFile = path.join(st.config.configDir, 'relay.json');
    fs.writeFileSync(relayFile, JSON.stringify({ url: RELAY.url, key: RELAY.key }));
    assert.equal((await st.local.call('relay.set', { url: null })).code, 'E_FORBIDDEN', 'relay.json not written by the app');
    assert.ok(fs.existsSync(relayFile));
    fs.writeFileSync(relayFile, JSON.stringify({ url: RELAY.url, key: RELAY.key, app: true }));
    assert.deepEqual(await st.local.ok('relay.set', { url: null }), { url: null });
    assert.ok(!fs.existsSync(relayFile));
    assert.ok(fs.existsSync(`${relayFile}.removed`));
  });

  test('7c. auth {probe:true}: no device.connected, no devices.changed, lastSeen updated', async () => {
    const st = await stack();
    const dev = st.devices.mint({ name: 'Laptop', kind: 'computer', via: 'relay' });
    st.local.events.length = 0;
    const { peer, res } = await st.authed(dev.token, { headers: viaRelay(), probe: true });
    assert.equal(res.ok, true);
    await peer.close();
    await delay(800);
    assert.deepEqual(st.local.events.filter((e) => e.ev === 'device.connected' || e.ev === 'devices.changed'), []);
    assert.ok(!st.lines.some((l) => l.t === 'device.connected'));
    assert.ok(Number.isFinite(st.devices.get(dev.device.id).lastSeen));
    // Without probe: both.
    await st.authed(dev.token, { headers: viaRelay() });
    await st.local.waitEvent('device.connected', (p) => p.deviceId === dev.device.id);
    await st.local.waitEvent('devices.changed');
  });

  test('7d. GET /pair?new=1 from another site: 403, the code on screen stays', async () => {
    const st = await stack();
    const first = await getText(st.port, '/pair');
    assert.equal(first.status, 200);
    const code = pageCode(first.text);
    assert.ok(code);
    assert.equal(pageCode((await getText(st.port, '/pair')).text), code, 'a reload shows the same code');
    const cross = await getText(st.port, '/pair?new=1', { 'Sec-Fetch-Site': 'cross-site' });
    assert.equal(cross.status, 403);
    assert.equal(pageCode((await getText(st.port, '/pair')).text), code);
    const fresh = await getText(st.port, '/pair?new=1', { 'Sec-Fetch-Site': 'same-origin' });
    assert.notEqual(pageCode(fresh.text), code, 'New code from the page itself');
  });

  test('8. device.connected reaches this PC once per device per 10 min, never for this PC', async () => {
    let t = 1_000_000;
    const st = await stack({ now: () => t });
    const dev = st.devices.mint({ name: 'Phone', kind: 'phone', via: 'relay' });
    const count = () => st.local.events.filter((e) => e.ev === 'device.connected').length;
    await st.authed(dev.token, { headers: viaRelay() });
    const ev = await st.local.waitEvent('device.connected');
    assert.deepEqual(ev, { deviceId: dev.device.id, name: 'Phone', kind: 'phone', via: 'relay' });
    assert.deepEqual(st.lines.filter((l) => l.t === 'device.connected'), [{ t: 'device.connected', id: dev.device.id, name: 'Phone', kind: 'phone', via: 'relay' }]);
    await st.authed(dev.token, { headers: viaRelay() });
    t += 9 * 60_000;
    await st.authed(dev.token, { headers: viaRelay() });
    await st.authed(TOKEN); // this PC
    await delay(200);
    assert.equal(count(), 1);
    t += 61_000;
    await st.authed(dev.token, { headers: viaRelay() });
    await waitFor(() => count() === 2, 5000, 'second device.connected');
    // A device that is not this PC's own window never receives it.
    const { peer } = await st.authed(dev.token, { headers: viaRelay() });
    await delay(200);
    assert.ok(!peer.events.some((e) => e.ev === 'device.connected' || e.ev === 'devices.changed'));
  });

  test('9. /pair: the code page (no master token) in code mode, the old page in legacy mode', async () => {
    const st = await stack();
    const page = await getText(st.port, '/pair');
    assert.equal(page.status, 200);
    assert.equal(page.headers['cache-control'], 'no-store');
    assert.match(page.headers['content-security-policy'], /default-src 'none'/);
    assert.match(page.text, /Pair a device/);
    assert.ok(pageCode(page.text));
    assert.match(page.text, /pc\.example\.com/);
    assert.ok(!page.text.includes(TOKEN));
    assert.ok(!/#token=/.test(page.text));
    assert.ok(!/<script/i.test(page.text));
    assert.equal((await getText(st.port, '/pair', { 'X-Forwarded-For': '203.0.113.80' })).status, 404, 'this PC only');

    const old = await stack({ pairingMode: 'legacy' });
    const legacyPage = await getText(old.port, '/pair');
    assert.equal(legacyPage.status, 200);
    assert.ok(legacyPage.text.includes(TOKEN), 'the old token QR page');
    assert.equal(pageCode(legacyPage.text), null);
    await old.local.ok('devices.legacy', { enabled: false });
    assert.match((await getText(old.port, '/pair')).text, /Legacy pairing is turned off/);
  });

  test('10. no code, token or #pair= link in the log (raw lines or the ring)', async () => {
    const st = await stack();
    const dev = await pairDevice(st, { name: 'Logged' });
    await st.authed(dev.token, { headers: viaRelay() });
    const page = await getText(st.port, '/pair');
    const shown = pageCode(page.text);
    const wrong = await st.connect({ headers: viaRelay('203.0.113.90') });
    await wrong.call('pair.exchange', { code: shown === '22222-22222' ? '33333-33333' : '22222-22222', name: 'x' });
    await wrong.closed;
    const text = st.logText();
    assert.match(text, /pairing request r_/, 'the log does say what happened');
    const secrets = [TOKEN, dev.token, dev.token.split('.')[1], dev.code, dev.code.replace('-', ''), shown, shown.replace('-', '')];
    for (const s of secrets) assert.ok(!text.includes(s), `a secret reached the log: ${s.slice(0, 4)}…`);
    assert.ok(!/#pair=/.test(text));
    const ring = JSON.stringify(st.ring.entries());
    for (const s of secrets) assert.ok(!ring.includes(s));
    // The pairing module hands every code (both spellings) and token to the redaction list.
    for (const s of [dev.code, dev.code.replace('-', ''), dev.token]) assert.ok(st.secrets.includes(s));
  });
});

/** /vscode handshake (challenge, then hello with a proof) with extra headers → {peer, res}. */
async function vscodeHello(port, headers, windowId) {
  const peer = await Peer.open(port, { pathname: '/vscode', headers });
  const cn = crypto.randomBytes(32).toString('base64url');
  const ch = await peer.call('hello.challenge', { nonce: cn });
  if (!ch.ok) return { peer, res: ch };
  assert.equal(ch.r.proof, agentProof(TOKEN, cn, ch.r.nonce));
  const res = await peer.call('hello', {
    proof: extensionProof(TOKEN, cn, ch.r.nonce),
    windowId,
    name: 'proj',
    folders: [process.platform === 'win32' ? 'E:\\proj' : '/proj'],
    vscodeVersion: '1.145.0',
    pid: 1234,
  });
  return { peer, res };
}

/** A stand-in for tailscale serve / the relay: forwards /ws to the agent with an X-Forwarded-For header. */
async function startProxy(agentPort) {
  const srv = http.createServer((req, res) => {
    // /healthz: forwarded as is.
    const fwd = http.request({ host: '127.0.0.1', port: agentPort, path: req.url, method: req.method, headers: { ...req.headers, host: `127.0.0.1:${agentPort}`, 'x-forwarded-for': '198.51.100.5' } }, (r) => {
      res.writeHead(r.statusCode, r.headers);
      r.pipe(res);
    });
    fwd.on('error', () => res.destroy());
    req.pipe(fwd);
  });
  const wss = new WebSocketServer({ server: srv, path: '/ws' });
  let n = 0;
  wss.on('connection', (client, req) => {
    n += 1;
    const up = new WebSocket(`ws://127.0.0.1:${agentPort}/ws`, {
      headers: { 'X-Forwarded-For': '198.51.100.5', Host: `127.0.0.1:${agentPort}`, ...(req.headers.origin ? { Origin: req.headers.origin } : {}) },
    });
    const queue = [];
    client.on('message', (d, bin) => (up.readyState === WebSocket.OPEN ? up.send(d, { binary: bin }) : queue.push([d, bin])));
    up.on('open', () => queue.splice(0).forEach(([d, bin]) => up.send(d, { binary: bin })));
    up.on('message', (d, bin) => client.send(d, { binary: bin }));
    up.on('close', (code, reason) => client.close(code >= 1000 && code < 5000 && code !== 1005 && code !== 1006 ? code : 1000, reason));
    client.on('close', () => up.close());
    up.on('error', () => client.terminate());
  });
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  return {
    url: `http://127.0.0.1:${srv.address().port}`,
    connections: () => n,
    close: () =>
      new Promise((r) => {
        for (const c of wss.clients) c.terminate();
        wss.close();
        srv.close(() => r());
      }),
  };
}

describe('pairing codes (pairing.js)', () => {
  test('normalizeCode / formatCode / pairTag', () => {
    assert.equal(normalizeCode(' 7kq2m-x9pda '), '7KQ2MX9PDA');
    assert.equal(normalizeCode('oil00 ILo11'), '0110011011', 'O→0, I and L→1, spaces removed');
    assert.equal(normalizeCode('7KQ2M-X9PD'), null, 'too short');
    assert.equal(normalizeCode('7KQ2M-X9PDU'), null, 'U is not in the alphabet');
    assert.equal(normalizeCode(42), null);
    assert.equal(formatCode('7KQ2MX9PDA'), '7KQ2M-X9PDA');
    assert.equal(pairTag('7KQ2MX9PDA'), crypto.createHash('sha256').update('termpocket-pair\n7KQ2MX9PDA').digest('hex').slice(0, 32));
  });

  test('pairing code vectors (test/vectors/pairing-codes.json)', () => {
    const V = JSON.parse(fs.readFileSync(new URL('./vectors/pairing-codes.json', import.meta.url), 'utf8')).cases;
    assert.equal(V.alphabet[0].alphabet, CODE_ALPHABET);
    for (const c of V.normalize) assert.equal(normalizeCode(c.in), c.out, `normalizeCode(${JSON.stringify(c.in)}) ${c.why ?? ''}`);
    for (const c of V.format) assert.equal(formatCode(c.in), c.out);
    for (const c of V.tags) assert.equal(pairTag(c.code), c.tag, `pairTag(${c.code})`);
  });

  test('the relay gets the tags of the live unused codes (≤3), and loses a code when it expires', async () => {
    const sent = [];
    const p = createPairing({ devices: createDeviceStore({ file: null }), setPairTags: (t) => sent.push(t), codeMs: 300 });
    try {
      const a = p.begin({});
      assert.deepEqual(sent.at(-1), [pairTag(normalizeCode(a.code))]);
      p.begin({});
      p.begin({});
      const d = p.begin({});
      assert.equal(sent.at(-1).length, 3, 'at most 3 live codes');
      assert.ok(!sent.at(-1).includes(pairTag(normalizeCode(a.code))), 'the oldest was dropped');
      assert.ok(sent.at(-1).includes(pairTag(normalizeCode(d.code))));
      p.republish();
      assert.deepEqual(sent.at(-1), sent.at(-2), 'republish re-sends the same set');
      await waitFor(() => sent.at(-1).length === 0, 3000, 'expired codes dropped from the relay');
    } finally {
      p.dispose();
    }
  });
});

describe('relay.set (relayAdmin.js)', () => {
  /** A stand-in relay /healthz answering `body`. */
  async function healthz(body) {
    const srv = http.createServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(body));
    });
    await new Promise((r) => srv.listen(0, '127.0.0.1', r));
    cleanups.push(() => new Promise((r) => srv.close(() => r())));
    return `ws://127.0.0.1:${srv.address().port}`;
  }

  function admin(restart) {
    const dir = path.join(tmp, `ra${++seq}`);
    fs.mkdirSync(dir);
    const calls = { restart: [], invalidate: 0 };
    const a = createRelayAdmin({
      configDir: dir,
      devices: createDeviceStore({ file: null }),
      getRelay: () => null,
      restart: (cfg) => {
        calls.restart.push(cfg);
        return restart?.(cfg);
      },
      invalidateHosts: () => (calls.invalidate += 1),
    });
    return { dir, calls, set: (p) => a.methods['relay.set'](p, { local: true }) };
  }

  test('a 1.1 relay: relay.json written with app:true (default off unless asked), hosts invalidated, restarted', async () => {
    const url = await healthz({ ok: true, relay: '1.1.0', multi: true, pcOnline: false });
    const { dir, calls, set } = admin(() => Promise.resolve({ state: 'connected', detail: null }));
    fs.writeFileSync(path.join(dir, 'relay.json'), JSON.stringify({ url: 'wss://old.example.com', key: 'o'.repeat(40) }));
    const r = await set({ url: `${url}/`, key: 'n'.repeat(40) });
    assert.deepEqual(r, { url, version: '1.1.0', multi: true });
    const saved = JSON.parse(fs.readFileSync(path.join(dir, 'relay.json'), 'utf8'));
    assert.deepEqual(saved, { url, key: 'n'.repeat(40), default: false, app: true });
    assert.equal(JSON.parse(fs.readFileSync(path.join(dir, 'relay.json.bak'), 'utf8')).url, 'wss://old.example.com', 'the hand-made file is kept');
    assert.equal(calls.invalidate, 1);
    assert.equal(calls.restart.length, 1);
    assert.equal(calls.restart[0].url, url);
    assert.equal(calls.restart[0].app, true);
    await set({ url, key: 'n'.repeat(40), default: true });
    assert.equal(JSON.parse(fs.readFileSync(path.join(dir, 'relay.json'), 'utf8')).default, undefined);
  });

  test('a 1.0 relay → E_RELAY_OLD; no relay → E_RELAY; a refused key → E_RELAY (HTTP 401)', async () => {
    const old = await healthz({ ok: true, relay: '1.0.3', pcOnline: true });
    const a = admin();
    await assert.rejects(a.set({ url: old, key: 'n'.repeat(40) }), (e) => e.code === 'E_RELAY_OLD' && /1\.0\.3/.test(e.message));
    assert.equal(fs.existsSync(path.join(a.dir, 'relay.json')), false);
    await assert.rejects(a.set({ url: 'ws://127.0.0.1:1', key: 'n'.repeat(40) }), (e) => e.code === 'E_RELAY');
    const good = await healthz({ ok: true, relay: '1.1.0', multi: true });
    const b = admin(() => Promise.resolve({ state: 'error', detail: 'relay refused the connection: HTTP 401 (wrong key in relay.json?)' }));
    await assert.rejects(b.set({ url: good, key: 'n'.repeat(40) }), (e) => e.code === 'E_RELAY' && /refused the key/.test(e.message));
  });

  test('the desktop app runs the relay (M6): relay.* go to the door; the engine still guards and marks the share', async () => {
    const devices = createDeviceStore({ file: null });
    const lap = devices.mint({ name: 'Laptop', kind: 'computer' }).device;
    const phone = devices.mint({ name: 'Phone', kind: 'phone' }).device;
    const doorCalls = [];
    let changed = 0;
    const a = createRelayAdmin({
      configDir: path.join(tmp, 'never-read'),
      devices,
      getRelay: () => null,
      restart: () => assert.fail('the engine never restarts a relay it does not run'),
      onChanged: () => (changed += 1),
      delegated: () => true,
      callDoor: async (m, p, client) => {
        doorCalls.push({ m, p, client });
        return m === 'relay.share' ? { url: 'wss://pc.example.com', key: 'k'.repeat(40) } : { ok: m };
      },
    });
    const viaPhone = { local: false, deviceId: phone.id };
    assert.throws(() => a.methods['relay.share']({}, viaPhone), (e) => e.code === 'E_FORBIDDEN');
    await assert.rejects(async () => a.methods['relay.set']({ url: null }, viaPhone), (e) => e.code === 'E_FORBIDDEN');
    assert.equal(doorCalls.length, 0, 'refused here, never forwarded');
    const r = await a.methods['relay.share']({}, { local: false, deviceId: lap.id });
    assert.deepEqual(r, { url: 'wss://pc.example.com', key: 'k'.repeat(40) });
    assert.equal(devices.get(lap.id).relayKeyShared, true);
    assert.equal(changed, 1);
    assert.deepEqual(await a.methods['relay.set']({ url: null }, { local: true }), { ok: 'relay.set' });
    assert.deepEqual(await a.methods['relay.makeDefault']({}, { local: true }), { ok: 'relay.makeDefault' });
    assert.deepEqual(doorCalls.map((c) => c.m), ['relay.share', 'relay.set', 'relay.makeDefault']);
    assert.equal(fs.existsSync(path.join(tmp, 'never-read')), false);
    devices.dispose();
  });
});
