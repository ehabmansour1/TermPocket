// The engine's services forwarder (svcClient.js, PROTOCOL.md §10.5–10.12, §10.17) against a FAKE services
// host written in JS: the pipe handshake, forwarding with the caller's client id, error codes on the wire,
// `to` routing of events (also to the `vs:<windowId>` pseudo clients of the terminals facade), dynamic
// features (the `features` line, `pty2`), E_NOSVC / E_BUSY and the D22 exemption of keystroke-like calls, the
// D21 ordering (a reply reaches the phone before the events that followed it on the pipe), and `pty.*`
// forwarded through ptyFacade.js with `pty.list` answered from the engine's cache. No shell starts and this
// runs on every OS without cargo.
//
// Isolation from a live install: an in-memory config on port 0, no loadConfig(), no terminal host, and a
// fake services pipe named termpocket-svc-test-<pid>-<random>.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { WebSocket } from 'ws';

import { createAgentServer, createPhoneRegistry, cleanDevice } from '../src/server.js';
import { createPtyFacade, PTY_RECONNECTING } from '../src/ptyFacade.js';
import {
  createDoorHelperPart,
  createSvcForwarder,
  DOOR_BUFFERED_HIGH,
  DOOR_HELPER_METHODS,
  svcClientProof,
  svcProof,
  SVC_FEATURES,
  SVC_MAX_INFLIGHT,
  SVC_MAX_EXEMPT_INFLIGHT,
  SVC_NS,
  DOOR_PARTS,
  doorTimeoutFor,
  timeoutFor,
  wellFormedJson,
} from '../src/svcClient.js';
import { DEFAULT_LIMITS } from '../src/syncNet.js';

const quiet = { info() {}, warn() {}, error() {}, debug() {} };
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const WS = '0123456789abcdef';
const UNKNOWN_WS = 'ffffffffffffffff';

async function waitFor(fn, timeoutMs = 5000, what = 'condition') {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(15);
  }
}

const pipeName = () => {
  const tag = `termpocket-svc-test-${process.pid}-${crypto.randomBytes(6).toString('hex')}`;
  return process.platform === 'win32' ? `\\\\.\\pipe\\${tag}` : path.join(os.tmpdir(), `${tag}.sock`);
};

// ------------------------------------------------------------------------------------------------
// A fake services host (the Rust tp-services side of the pipe)
// ------------------------------------------------------------------------------------------------

/**
 * Speaks the host side of §10.12. Answers `call` with `{m, p, client}`; `fs.err` with an E_CONFLICT error;
 * `workspace.resolve` with `{ws, roots:[root]}` (E_NOWS for UNKNOWN_WS); `fs.hang` and any call with
 * `p.hang:true` never; `pty.list` with `sessions`; `fs.order` with its reply and `p.then` (lines) written in
 * ONE chunk. `push(ev, p, to)` sends an event. `badProof` makes the host prove a different secret. `features`:
 * what `ready` advertises (add 'sync' for an M4 host, 'pty2' for an M5 host with termpocket-ptyd). `send(obj)`
 * writes any line to every connection (e.g. a `{t:"net"}` request or a `{t:"features"}` line). `door`: the
 * parts the `ready` line offers (a door host, desktop app M6), or none.
 */
async function startFakeSvc({ pipe, secret, root, badProof = false, features = SVC_FEATURES, door = null }) {
  const received = [];
  /** What pty.list answers. */
  const sessions = [];
  /** Every line as it arrived on the pipe (before JSON.parse). */
  const rawLines = [];
  const socks = new Set();
  let connections = 0;
  const server = net.createServer((sock) => {
    connections += 1;
    socks.add(sock);
    sock.on('close', () => socks.delete(sock));
    sock.on('error', () => {});
    sock.setEncoding('utf8');
    let stage = 'hello';
    let cn = null;
    let sn = null;
    let buf = '';
    const send = (obj) => sock.write(`${JSON.stringify(obj)}\n`);
    sock.on('data', (d) => {
      buf += d;
      let nl;
      while ((nl = buf.indexOf('\n')) !== -1) {
        const line = buf.slice(0, nl);
        buf = buf.slice(nl + 1);
        rawLines.push(line);
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          sock.destroy();
          return;
        }
        received.push(msg);
        onMsg(msg);
      }
    });
    function onMsg(msg) {
      if (stage === 'hello') {
        if (msg.op !== 'hello' || typeof msg.nonce !== 'string') return sock.destroy();
        cn = msg.nonce;
        sn = crypto.randomBytes(32).toString('base64url');
        stage = 'auth';
        return send({ t: 'hello', nonce: sn, proof: svcProof(badProof ? `${secret}-not` : secret, cn, sn), protocol: 1, pid: process.pid });
      }
      if (stage === 'auth') {
        if (msg.op !== 'auth' || msg.proof !== svcClientProof(secret, cn, sn)) return sock.destroy();
        stage = 'open';
        return send({ t: 'ready', protocol: 1, version: 'fake', features, ...(door ? { door } : {}) });
      }
      if (msg.op !== 'call') return;
      const { id, m, p, client } = msg;
      if (m === 'fs.hang' || p?.hang === true) return;
      if (m === 'pty.list') return send({ t: 'res', id, ok: true, r: sessions });
      // A Session (as tp-services answers), with the call echoed in `echo`.
      if (m === 'pty.create') return send({ t: 'res', id, ok: true, r: { id: 'p9', title: 'sh', shell: 'sh', cwd: root, cols: 80, rows: 24, pid: 9, createdAt: 1, exited: false, exitCode: null, mirror: null, ws: p.ws ?? null, echo: { m, p, client } } });
      if (m === 'fs.order') {
        const lines = [{ t: 'res', id, ok: true, r: { m } }, ...(Array.isArray(p.then) ? p.then : [])];
        return sock.write(lines.map((x) => `${JSON.stringify(x)}\n`).join(''));
      }
      if (m === 'fs.err') return send({ t: 'res', id, ok: false, e: 'boom', code: 'E_CONFLICT', data: { hash: 'h' } });
      if (m === 'workspace.resolve') {
        if (p.ws === UNKNOWN_WS) return send({ t: 'res', id, ok: false, e: `unknown workspace ${p.ws}: open the folder again`, code: 'E_NOWS' });
        return send({ t: 'res', id, ok: true, r: { ws: p.ws, roots: [root] } });
      }
      return send({ t: 'res', id, ok: true, r: { m, p, client } });
    }
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(pipe, resolve);
  });
  return {
    received,
    rawLines,
    sessions,
    get connections() {
      return connections;
    },
    ops: (op) => received.filter((x) => x.op === op),
    push(ev, p, to) {
      for (const s of socks) s.write(`${JSON.stringify(to ? { t: 'evt', ev, p, to } : { t: 'evt', ev, p })}\n`);
    },
    /** Any message from the host to the engine. */
    send(obj) {
      for (const s of socks) s.write(`${JSON.stringify(obj)}\n`);
    },
    /** Kill the host: stop listening and drop every connection. */
    kill() {
      for (const s of socks) s.destroy();
      return new Promise((r) => server.close(() => r()));
    },
  };
}

// ------------------------------------------------------------------------------------------------
// A raw /ws client that keeps code / data
// ------------------------------------------------------------------------------------------------

class RawClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.events = [];
    /** Every frame in arrival order. */
    this.frames = [];
    ws.on('message', (data) => {
      const msg = JSON.parse(String(data));
      this.frames.push(msg);
      if (msg.t === 'res') {
        const p = this.pending.get(msg.id);
        if (p) {
          this.pending.delete(msg.id);
          p(msg);
        }
      } else if (msg.t === 'evt') this.events.push(msg);
    });
  }

  static async open(port, { device, headers } = {}) {
    const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`, headers ? { headers } : undefined);
    await new Promise((resolve, reject) => {
      ws.once('open', resolve);
      ws.once('error', reject);
    });
    const c = new RawClient(ws);
    c.info = await c.call('auth', { token: TOKEN, client: 'test', ...(device !== undefined ? { device } : {}) }).then((f) => f.r);
    return c;
  }

  /** The whole response frame. */
  frame(m, p = {}, timeoutMs = 10_000) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const t = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`no answer to ${m}`));
      }, timeoutMs);
      this.pending.set(id, (msg) => {
        clearTimeout(t);
        resolve(msg);
      });
      this.ws.send(JSON.stringify({ t: 'req', id, m, p }));
    });
  }

  call(m, p, timeoutMs) {
    return this.frame(m, p, timeoutMs);
  }

  /** `r` of a successful call; throws with the frame on an error. */
  async ok(m, p) {
    const f = await this.frame(m, p);
    if (!f.ok) throw Object.assign(new Error(f.e), { frame: f });
    return f.r;
  }

  waitEvent(ev, pred = () => true, timeoutMs = 5000) {
    return waitFor(() => this.events.find((e) => e.ev === ev && pred(e.p)), timeoutMs, ev);
  }

  close() {
    this.ws.close();
  }
}

// ------------------------------------------------------------------------------------------------
// Fixture: a real agent server with the terminals facade and the forwarder
// ------------------------------------------------------------------------------------------------

const TOKEN = crypto.randomBytes(32).toString('base64url');
let tmp;
let root;
let server;
let pty;
let svc;
let port;
let fake;
let pipe;
let secret;
const clients = [];

/** A Session as tp-services sends it (the keys the engine reads). */
function session(id, ws = null, extra = {}) {
  return { id, title: id, shell: 'sh', cwd: '/', cols: 80, rows: 24, pid: 100, createdAt: 1_790_000_000_000, exited: false, exitCode: null, mirror: null, attention: false, ws, ...extra };
}

async function client(opts) {
  const c = await RawClient.open(port, opts);
  clients.push(c);
  return c;
}

before(async () => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-svcpipe-'));
  root = fs.realpathSync.native(tmp);
  fs.mkdirSync(path.join(root, 'sub'));
  const config = { token: TOKEN, port: 0, host: '127.0.0.1', defaultShell: process.platform === 'win32' ? 'cmd.exe' : 'sh', scrollbackBytes: 65536 };
  const registry = createPhoneRegistry();
  svc = createSvcForwarder({ log: quiet, registry, hostname: 'TEST-PC', machineId: '01TESTMACHINE0000000000000', version: '9.9.9' });
  pty = createPtyFacade({ svc, registry, log: quiet });
  server = createAgentServer({ config, log: quiet, registry, handlerSets: [pty, svc], authTimeoutMs: 2000 });
  svc.setOnChange(() => registry.broadcast('features.changed', { features: server.features() }));
  ({ port } = await server.listen(0, '127.0.0.1'));
  pipe = pipeName();
  secret = crypto.randomBytes(32).toString('base64url');
  fake = await startFakeSvc({ pipe, secret, root });
});

after(async () => {
  for (const c of clients) c.close();
  svc?.dispose();
  await server?.close();
  await pty?.dispose();
  await fake?.kill().catch(() => {});
  try {
    fs.rmSync(tmp, { recursive: true, force: true });
  } catch {
    /* best effort */
  }
});

describe('services forwarder (fake host)', () => {
  let a;
  let b;

  test('auth.device is cleaned', () => {
    assert.equal(cleanDevice('  LAPTOP-A\u0007\n '), 'LAPTOP-A');
    // C1 controls too (the desktop host refuses a pair.request name with any control character).
    assert.equal(cleanDevice('LAP\u0085TOP\u009b-B\u007f'), 'LAPTOP-B');
    assert.equal(cleanDevice('x'.repeat(100)).length, 64);
    assert.equal(cleanDevice(42), '');
    assert.equal(cleanDevice(undefined), '');
    // Never half an emoji (a lone surrogate cannot cross the services pipe).
    const cut = cleanDevice(`${'x'.repeat(63)}\u{1F4F1}`);
    assert.equal(cut, 'x'.repeat(63));
    assert.equal(cleanDevice('Phone \u{1F4F1}'), 'Phone \u{1F4F1}');
    assert.equal(cleanDevice('a\ud800b\udc00c'), 'abc');
  });

  test('wellFormedJson: lone surrogate escapes become U+FFFD, everything else is untouched', () => {
    const text = (v) => wellFormedJson(JSON.stringify(v));
    assert.equal(JSON.parse(text({ s: 'a\ud800b' })).s, 'a\ufffdb');
    assert.equal(JSON.parse(text({ s: 'a\udfffb' })).s, 'a\ufffdb');
    assert.equal(JSON.parse(text({ s: 'x\u{1F4F1}y' })).s, 'x\u{1F4F1}y', 'a pair stays');
    assert.equal(JSON.parse(text({ s: '\\ud800' })).s, '\\ud800', 'an escaped backslash is text');
    assert.equal(JSON.parse(text({ s: '\\\ud800' })).s, '\\\ufffd');
    const plain = JSON.stringify({ a: 'plain', b: [1, 2] });
    assert.equal(wellFormedJson(plain), plain);
  });

  test('1. before the pipe connects: no fs feature, forwarded calls fail with E_NOSVC', async () => {
    a = await client({ device: 'Phone A' });
    assert.match(a.info.clientId, /^c\d+$/);
    assert.ok(!a.info.features.includes('fs'));
    assert.deepEqual(a.info.features, ['pty', 'vscode', 'devices']);
    const f = await a.call('fs.list', { ws: 'w' });
    assert.equal(f.ok, false);
    assert.equal(f.code, 'E_NOSVC');
    assert.match(f.e, /file services are starting/);
    assert.equal(f.data, undefined);
    // Not forwarded at all: still "unknown method", no code.
    const u = await a.call('nope.x', {});
    assert.equal(u.ok, false);
    assert.equal(u.e, 'unknown method: nope.x');
    assert.equal(u.code, undefined);
  });

  test('2. after connect: features.changed, and a new auth lists the services features', async () => {
    assert.equal(svc.start({ pipe, secret }), true);
    assert.equal(svc.start({ pipe: 'other', secret }), false, 'the first start wins');
    const ev = await a.waitEvent('features.changed', (p) => p.features.includes('fs'));
    assert.deepEqual(ev.p.features, ['pty', 'vscode', 'devices', ...SVC_FEATURES]);
    b = await client({ device: '' });
    for (const f of ['fs', 'git', 'workspace', 'state', 'buffer']) assert.ok(b.info.features.includes(f), f);
    assert.notEqual(b.info.clientId, a.info.clientId);
    // The engine introduced itself.
    const eng = await waitFor(() => fake.ops('engine')[0], 5000, 'engine op');
    assert.deepEqual(eng, { op: 'engine', machineId: '01TESTMACHINE0000000000000', hostname: 'TEST-PC', version: '9.9.9', delegate: [] });
    // The terminals facade loaded the list; the M3 terminal notifications are gone (tp-services owns them).
    await waitFor(() => fake.received.some((x) => x.op === 'call' && x.m === 'pty.list'), 5000, 'pty.list after ready');
    for (const op of ['pty.live', 'pty.attention', 'pty.link', 'pty.unlink']) assert.equal(fake.ops(op).length, 0, op);
    // A re-auth also returns the clientId and the live features.
    const re = await b.ok('auth', { token: TOKEN });
    assert.equal(re.clientId, b.info.clientId);
    assert.ok(re.features.includes('fs'));
  });

  test('3. a forwarded call carries the caller (client id, device, local)', async () => {
    const r = await a.ok('fs.list', { ws: 'w', path: 'src' });
    assert.equal(r.m, 'fs.list');
    assert.deepEqual(r.p, { ws: 'w', path: 'src' });
    assert.equal(r.client.id, a.info.clientId);
    assert.equal(r.client.device, 'Phone A');
    assert.equal(r.client.via, 'direct');
    assert.equal(r.client.name, 'test');
    assert.equal(r.client.local, true, 'a direct loopback socket without proxy headers');
    assert.equal(r.client.deviceId, 'local', 'this PC itself (PROTOCOL.md §10.13)');
    // Through tailscale serve (a loopback proxy with Tailscale-User-Login): via tailscale, another device.
    const ts = await client({ device: 'Phone T', headers: { 'X-Forwarded-For': '100.64.0.7', 'Tailscale-User-Login': 'someone@example.com' } });
    const rt = await ts.ok('fs.list', { ws: 'w' });
    assert.equal(rt.client.via, 'tailscale');
    assert.equal(rt.client.local, false);
    assert.equal(rt.client.deviceId, 'legacy', 'the master token from another device');
    // Through the relay bridge.
    const rl = await client({ headers: { 'X-Forwarded-For': '203.0.113.20', 'X-TermPocket-Via': 'relay' } });
    assert.equal((await rl.ok('fs.list', { ws: 'w' })).client.via, 'relay');
    ts.close();
    rl.close();
    const rb = await b.ok('git.status', { ws: 'w' });
    assert.equal(rb.client.id, b.info.clientId);
    assert.equal(rb.client.device, '');
  });

  test('4. an error keeps code and data on the wire', async () => {
    const f = await a.call('fs.err', { ws: 'w' });
    assert.deepEqual({ ok: f.ok, e: f.e, code: f.code, data: f.data }, { ok: false, e: 'boom', code: 'E_CONFLICT', data: { hash: 'h' } });
  });

  test('a lone surrogate in params reaches the host as U+FFFD (the line stays valid UTF-8)', async () => {
    const lines = fake.rawLines.length;
    // The ws library sends the frame as UTF-8 of JSON.stringify: the lone surrogate travels as "\ud800".
    const r = await a.ok('buffer.put', { ws: 'w', path: 'a.txt', content: 'x\ud800y' });
    assert.equal(r.p.content, 'x\ufffdy');
    const raw = fake.rawLines.slice(lines).find((l) => l.includes('"buffer.put"'));
    assert.ok(raw && !/\\ud800/i.test(raw), raw);
    assert.equal(svc.monitorStatus().svc.connected, true);
  });

  test('5. events: `to` reaches only those sockets; without `to`, every socket', async () => {
    fake.push('state.changed', { ws: 'w', rev: 1 }, [a.info.clientId]);
    fake.push('workspace.changed', { reason: 'recent' });
    await a.waitEvent('state.changed', (p) => p.rev === 1);
    await a.waitEvent('workspace.changed', (p) => p.reason === 'recent');
    await b.waitEvent('workspace.changed', (p) => p.reason === 'recent');
    await delay(50);
    assert.ok(!b.events.some((e) => e.ev === 'state.changed'), 'b never opened the workspace');
    // An unknown client id reaches nobody.
    fake.push('fs.changed', { ws: 'w', changes: [] }, ['c99999']);
    await delay(50);
    assert.ok(!a.events.some((e) => e.ev === 'fs.changed') && !b.events.some((e) => e.ev === 'fs.changed'));
  });

  test('8. pty.* is forwarded with the caller; pty.list answers from the cache and filters ws locally', async () => {
    const created = await a.ok('pty.create', { ws: WS, cwd: 'sub', cols: 90, rows: 30 });
    assert.equal(created.id, 'p9');
    assert.equal(created.ws, WS);
    const r = created.echo;
    assert.equal(r.m, 'pty.create', 'forwarded');
    assert.deepEqual(r.p, { ws: WS, cwd: 'sub', cols: 90, rows: 30 }, 'verbatim: the services resolve ws and cwd');
    assert.equal(r.client.id, a.info.clientId);
    for (const m of ['pty.attach', 'pty.assign', 'pty.rename', 'pty.claimSize', 'pty.setVisible', 'pty.procs', 'pty.restore', 'pty.policy']) {
      const x = await a.ok(m, { id: 'p1', ws: null });
      assert.equal(x.m, m);
      assert.equal(x.client.id, a.info.clientId, m);
    }
    // The services' broadcasts fill the engine's cache (and reach every phone unchanged).
    fake.push('pty.changed', { sessions: [session('p1', WS), session('p2'), session('p3', WS, { exited: true, exitCode: 0 })] });
    await b.waitEvent('pty.changed', (p) => p.sessions.length === 3);
    const before = fake.received.filter((x) => x.m === 'pty.list').length;
    assert.deepEqual((await a.ok('pty.list', { ws: WS })).map((x) => x.id), ['p1', 'p3']);
    assert.deepEqual((await a.ok('pty.list', {})).map((x) => x.id), ['p1', 'p2', 'p3']);
    assert.equal(fake.received.filter((x) => x.m === 'pty.list').length, before, 'pty.list never reaches the services');
    // pty.exit marks the cached session.
    fake.push('pty.exit', { id: 'p2', exitCode: 4 });
    await a.waitEvent('pty.exit', (p) => p.id === 'p2');
    const p2 = (await a.ok('pty.list', {})).find((x) => x.id === 'p2');
    assert.deepEqual([p2.exited, p2.exitCode], [true, 4]);
  });

  test('pty.data addressed to a phone reaches only it; to a vs: pseudo client, no phone', async () => {
    fake.push('pty.data', { id: 'p1', d: 'hello', seq: 5 }, [a.info.clientId, 'vs:w1']);
    await a.waitEvent('pty.data', (p) => p.d === 'hello');
    await delay(50);
    assert.ok(!b.events.some((e) => e.ev === 'pty.data'));
  });

  test('D21: a reply and the events after it in one chunk: the phone gets the reply first, events in order', async () => {
    for (let i = 0; i < 5; i++) {
      a.frames.length = 0;
      const tag = `round-${i}`;
      const then = [
        { t: 'evt', ev: 'pty.data', p: { id: 'p1', d: `${tag}-1` }, to: [a.info.clientId] },
        { t: 'evt', ev: 'pty.data', p: { id: 'p1', d: `${tag}-2` } },
      ];
      const f = await a.frame('fs.order', { ws: 'w', then });
      assert.equal(f.ok, true);
      // A second write right behind it: its events must not overtake the rest of the first chunk.
      fake.push('pty.data', { id: 'p1', d: `${tag}-3` }, [a.info.clientId]);
      await waitFor(() => a.frames.some((x) => x.p?.d === `${tag}-3`), 5000, 'the last event');
      const order = a.frames.map((x) => (x.t === 'res' ? 'res' : x.p?.d)).filter((x) => x === 'res' || String(x).startsWith(tag));
      assert.deepEqual(order, ['res', `${tag}-1`, `${tag}-2`, `${tag}-3`]);
    }
  });

  test('the features line: pty2 appears and goes with features.changed', async () => {
    b.events.length = 0;
    fake.send({ t: 'features', features: [...SVC_FEATURES, 'pty2', 'unknown-thing'] });
    const on = await b.waitEvent('features.changed', (p) => p.features.includes('pty2'));
    assert.deepEqual(on.p.features, ['pty', 'vscode', 'devices', ...SVC_FEATURES, 'pty2'], 'only the features the engine knows');
    assert.ok(svc.features().includes('pty2'));
    assert.equal(pty.hostStatus().mode, 'ptyd');
    const c = await client();
    assert.ok(c.info.features.includes('pty2'), 'a new auth lists it');
    // The same set again: no event.
    const changes = () => b.events.filter((e) => e.ev === 'features.changed').length;
    const n = changes();
    fake.send({ t: 'features', features: [...SVC_FEATURES, 'pty2'] });
    await delay(100);
    assert.equal(changes(), n);
    c.close();
    fake.send({ t: 'features', features: [...SVC_FEATURES] });
    await b.waitEvent('features.changed', (p) => !p.features.includes('pty2'));
    assert.ok(!svc.features().includes('pty2'));
  });

  test('the features line: syncAuto and gitClone are passed on while the host has them', async () => {
    b.events.length = 0;
    fake.send({ t: 'features', features: [...SVC_FEATURES, 'sync', 'syncAuto', 'gitClone'] });
    const on = await b.waitEvent('features.changed', (p) => p.features.includes('syncAuto'));
    assert.ok(on.p.features.includes('gitClone'));
    assert.ok(svc.features().includes('syncAuto'));
    fake.send({ t: 'features', features: [...SVC_FEATURES] });
    await b.waitEvent('features.changed', (p) => !p.features.includes('syncAuto'));
    assert.ok(!svc.features().includes('gitClone'));
  });

  test('a closed socket is reported to the host', async () => {
    const c = await client();
    const id = c.info.clientId;
    c.close();
    await waitFor(() => fake.ops('client.closed').some((x) => x.client?.id === id), 5000, 'client.closed');
  });

  test('10. at most 16 calls in flight per socket: the 17th gets E_BUSY', async () => {
    const hung = [];
    for (let i = 0; i < SVC_MAX_INFLIGHT; i++) hung.push(a.call('fs.hang', { ws: 'w', i }, 60_000));
    await waitFor(() => fake.received.filter((x) => x.m === 'fs.hang').length === SVC_MAX_INFLIGHT, 5000, '16 calls at the host');
    const f = await a.call('fs.hang', { ws: 'w', i: 16 });
    assert.equal(f.code, 'E_BUSY');
    assert.equal(f.e, 'too many requests');
    // Another socket is not affected.
    assert.equal((await b.call('fs.list', { ws: 'w' })).ok, true);
    // D22: keystroke-like terminal calls are not counted against those 16 (a separate cap of 256).
    for (let i = 0; i < 20; i++) hung.push(a.call(i % 2 ? 'pty.input' : 'pty.resize', { id: 'p1', d: 'x', cols: 80, rows: 24, hang: true, i }, 60_000));
    await waitFor(() => fake.received.filter((x) => (x.m === 'pty.input' || x.m === 'pty.resize') && x.p.hang).length === 20, 5000, '20 exempt calls at the host');
    a.hung = hung;
  });

  test('the exempt cap: 256 keystroke-like calls in flight per socket, then E_BUSY', async () => {
    const owner = { id: 'cap-test' };
    const calls = [];
    for (let i = 0; i < SVC_MAX_EXEMPT_INFLIGHT; i++) calls.push(svc.call('pty.input', { id: 'p1', d: 'x', hang: true }, owner).catch((e) => e));
    await assert.rejects(svc.call('pty.input', { id: 'p1', d: 'x' }, owner), (err) => err.code === 'E_BUSY');
    // Ordinary calls of the same owner still have their own 16.
    const plain = svc.call('fs.list', { ws: 'w' }, owner);
    assert.equal((await plain).m, 'fs.list');
    // A number as the 4th argument is still a timeout (pre-M5 callers).
    await assert.rejects(svc.call('fs.hang', { ws: 'w' }, owner, 50), (err) => err.code === 'E_TIMEOUT');
    a.capped = calls;
  });

  test('7. the host goes away: pending calls fail with E_NOSVC, features.changed without fs', async () => {
    b.events.length = 0;
    await fake.kill();
    const frames = await Promise.all(a.hung);
    for (const f of frames) assert.equal(f.code, 'E_NOSVC');
    for (const f of frames.filter((x) => x.e !== undefined && /terminal/.test(x.e))) assert.equal(f.e, PTY_RECONNECTING);
    for (const err of await Promise.all(a.capped)) assert.equal(err.code, 'E_NOSVC');
    // pty.list still answers, from the cache.
    assert.deepEqual((await b.ok('pty.list', {})).map((x) => x.id), ['p1', 'p2', 'p3']);
    assert.equal(pty.hostStatus().mode, 'none');
    const ev = await b.waitEvent('features.changed', (p) => !p.features.includes('fs'));
    assert.deepEqual(ev.p.features, ['pty', 'vscode', 'devices']);
    assert.equal((await b.call('fs.roots', {})).code, 'E_NOSVC');
    // The slots are free again.
    assert.equal(svc.monitorStatus().svc.connected, false);
    assert.equal(svc.monitorStatus().svc.pending, 0);
  });

  test('the forwarder reconnects when the host comes back', async () => {
    fake = await startFakeSvc({ pipe, secret, root });
    await b.waitEvent('features.changed', (p) => p.features.includes('fs'), 15_000);
    assert.equal((await a.ok('fs.list', { ws: 'w' })).client.id, a.info.clientId);
  });
});

describe('services forwarder: the host must prove the secret', () => {
  test('6. a wrong host proof: no auth is sent and the engine does not reconnect', async () => {
    const p = pipeName();
    const s = crypto.randomBytes(32).toString('base64url');
    const bad = await startFakeSvc({ pipe: p, secret: s, root: os.tmpdir(), badProof: true });
    const errors = [];
    const registry = createPhoneRegistry();
    const f = createSvcForwarder({ log: { ...quiet, error: (m) => errors.push(m) }, registry });
    let changes = 0;
    f.setOnChange(() => changes++);
    try {
      f.start({ pipe: p, secret: s });
      await waitFor(() => errors.length > 0, 5000, 'the wrong-proof error');
      assert.match(errors[0], /wrong proof \(not retried\)/);
      await delay(2500); // longer than the first reconnect delay
      assert.equal(bad.connections, 1, 'no reconnect');
      assert.equal(bad.ops('hello').length, 1);
      assert.equal(bad.ops('auth').length, 0, 'the engine never answered with its own proof');
      assert.equal(changes, 0);
      assert.deepEqual(f.features(), []);
      assert.ok(!errors.join('\n').includes(s), 'the secret is never logged');
    } finally {
      f.dispose();
      await bad.kill();
    }
  });

  test('a line over 4 KiB before auth drops the connection', async () => {
    const p = pipeName();
    const s = crypto.randomBytes(32).toString('base64url');
    let got = 0;
    const srv = net.createServer((sock) => {
      got += 1;
      sock.on('error', () => {});
      sock.once('data', () => sock.write(`${JSON.stringify({ t: 'hello', nonce: 'x'.repeat(5000) })}\n`));
    });
    await new Promise((r) => srv.listen(p, r));
    const f = createSvcForwarder({ log: quiet, registry: createPhoneRegistry() });
    try {
      f.start({ pipe: p, secret: s });
      await waitFor(() => got >= 2, 8000, 'a reconnect after the oversized line');
      assert.deepEqual(f.features(), []);
    } finally {
      f.dispose();
      await new Promise((r) => srv.close(() => r()));
    }
  });
});

// ------------------------------------------------------------------------------------------------
// Upload/Get (M4, PROTOCOL.md §10.15): `net` requests, sync.net, sync.push, the `sync` feature
// ------------------------------------------------------------------------------------------------

describe('services forwarder: Upload/Get transport (feature sync)', () => {
  const SYNC_STATE = {
    state: 'ok',
    url: 'https://pc.example.com',
    id: 's_0123456789abcdef01234567',
    dev: 's_0123456789abcdef01234567',
    epoch: '0123456789abcdef',
    limits: { obj: 1048576, log: 65536, have: 1024, records: 64, objs: 256 },
    used: 10,
    quota: 100,
    how: 'relay-key',
    push: true,
    detail: 'x',
  };
  let s;
  let f;
  let srv;
  let reg;
  let p;
  let sec;
  let host;
  let hostPlain;
  let sPort;
  const reqs = [];
  /** request() answers held until released (key: the request path). */
  const holds = new Map();
  const stub = {
    state: () => ({ ...SYNC_STATE }),
    request(req) {
      reqs.push(req);
      if (req?.path === '/sync/v1/hang') return new Promise((r) => holds.set(req.path, r));
      if (req?.path === '/sync/v1/throw') return Promise.reject(new Error('kaboom'));
      if (req?.path === '/sync/v1/weird') return Promise.resolve('nonsense');
      return Promise.resolve({ status: 200, json: { ok: true, echo: req } });
    },
  };

  before(async () => {
    const config = { token: TOKEN, port: 0, host: '127.0.0.1', defaultShell: 'sh', scrollbackBytes: 65536 };
    reg = createPhoneRegistry();
    f = createSvcForwarder({ log: quiet, registry: reg, hostname: 'TEST-PC', machineId: '01TESTMACHINE0000000000000', version: '9.9.9', syncNet: stub });
    srv = createAgentServer({ config, log: quiet, registry: reg, handlerSets: [f], authTimeoutMs: 2000 });
    f.setOnChange(() => reg.broadcast('features.changed', { features: srv.features() }));
    ({ port: sPort } = await srv.listen(0, '127.0.0.1'));
    p = pipeName();
    sec = crypto.randomBytes(32).toString('base64url');
    host = await startFakeSvc({ pipe: p, secret: sec, root, features: [...SVC_FEATURES, 'sync'] });
    f.start({ pipe: p, secret: sec });
    await waitFor(() => f.features().includes('fs'), 8000, 'the pipe');
  });

  after(async () => {
    for (const r of holds.values()) r({ status: 0, e: 'test over' });
    f?.dispose();
    await srv?.close();
    await host?.kill().catch(() => {});
    await hostPlain?.kill().catch(() => {});
  });

  test('timeoutFor: sync.* writes 150 s, status/preview 60 s, git.* 70 s, the rest 30 s; sync.* is forwarded', () => {
    for (const m of ['sync.upload', 'sync.apply', 'sync.undo', 'sync.export', 'sync.import', 'sync.auto']) assert.equal(timeoutFor(m), 150_000, m);
    // Auto-sync's other calls are quick; a clone may run 30 minutes at the host.
    for (const m of ['sync.link', 'sync.links', 'sync.hold']) assert.equal(timeoutFor(m), 30_000, m);
    assert.equal(timeoutFor('git.clone'), 31 * 60_000);
    assert.equal(timeoutFor('sync.status'), 60_000);
    assert.equal(timeoutFor('sync.preview'), 60_000);
    assert.equal(timeoutFor('git.commit'), 70_000);
    for (const m of ['sync.dismiss', 'sync.list', 'fs.read', 'workspace.open', 'pty.attach', 'pty.input', null]) assert.equal(timeoutFor(m), 30_000, String(m));
    assert.equal(timeoutFor('pty.create'), 25_000);
    assert.equal(timeoutFor('pty.restore'), 25_000);
    assert.ok(SVC_NS.has('sync'));
    assert.ok(SVC_NS.has('pty'));
    assert.equal(typeof f.forward('pty.input'), 'function');
    assert.equal(f.forward('pty.list'), null, 'pty.list is answered by the engine (ptyFacade.js)');
    assert.equal(typeof f.forward('sync.status'), 'function');
    assert.equal(f.forward('syncnet.status'), null, 'syncnet.* is answered by the engine, never forwarded');
  });

  test('a host with `sync`: the auth features list sync; sync.net follows ready with exactly the documented fields', async () => {
    const c = await RawClient.open(sPort);
    try {
      assert.deepEqual(c.info.features, ['pty', 'vscode', 'devices', ...SVC_FEATURES, 'sync']);
    } finally {
      c.close();
    }
    const ready = await waitFor(() => host.ops('sync.net')[0], 5000, 'sync.net');
    assert.deepEqual(ready, { op: 'sync.net', state: 'ok', dev: SYNC_STATE.dev, epoch: SYNC_STATE.epoch, limits: SYNC_STATE.limits, push: true });
    // It comes after the `engine` op (the host knows which engine it is talking to first).
    const ops = host.received.map((m) => m.op);
    assert.ok(ops.indexOf('engine') !== -1 && ops.indexOf('engine') < ops.indexOf('sync.net'));
    assert.ok(!host.rawLines.some((l) => l.includes('pc.example.com')), 'never the relay url');
  });

  test('syncState(): every change reaches the host; odd input falls back to safe defaults', async () => {
    const before = host.ops('sync.net').length;
    assert.equal(f.syncState({ state: 'revoked', dev: '', epoch: '', limits: DEFAULT_LIMITS, push: false }), true);
    await waitFor(() => host.ops('sync.net').length === before + 1, 5000, 'sync.net');
    assert.deepEqual(host.ops('sync.net').at(-1), { op: 'sync.net', state: 'revoked', dev: '', epoch: '', limits: { ...DEFAULT_LIMITS }, push: false });
    f.syncState({ state: 'none', dev: 5, epoch: null, limits: null, push: 'yes' });
    await waitFor(() => host.ops('sync.net').length === before + 2, 5000, 'sync.net');
    assert.deepEqual(host.ops('sync.net').at(-1), { op: 'sync.net', state: 'none', dev: '', epoch: '', limits: { ...DEFAULT_LIMITS }, push: true });
  });

  test('{t:"net"} is answered {op:"net.res"} with the same id; a bad id is ignored; errors become status 0', async () => {
    const n = reqs.length;
    host.send({ t: 'net', id: 7, req: { method: 'GET', path: '/sync/v1/usage' } });
    const res = await waitFor(() => host.ops('net.res').find((m) => m.id === 7), 5000, 'net.res 7');
    assert.deepEqual(res, { op: 'net.res', id: 7, status: 200, json: { ok: true, echo: { method: 'GET', path: '/sync/v1/usage' } } });
    assert.deepEqual(reqs[n], { method: 'GET', path: '/sync/v1/usage' });
    for (const id of ['7', 1.5, null, -0.5, 2 ** 60]) host.send({ t: 'net', id, req: { method: 'GET', path: '/sync/v1/usage' } });
    host.send({ t: 'net', id: 8, req: { method: 'GET', path: '/sync/v1/throw' } });
    host.send({ t: 'net', id: 9, req: { method: 'GET', path: '/sync/v1/weird' } });
    const thrown = await waitFor(() => host.ops('net.res').find((m) => m.id === 8), 5000, 'net.res 8');
    assert.deepEqual(thrown, { op: 'net.res', id: 8, status: 0, e: 'kaboom' });
    const weird = await waitFor(() => host.ops('net.res').find((m) => m.id === 9), 5000, 'net.res 9');
    assert.deepEqual(weird, { op: 'net.res', id: 9, status: 0, e: 'no answer' });
    await delay(100);
    assert.equal(reqs.length, n + 3, 'the bad ids never reached syncNet');
    assert.equal(host.ops('net.res').filter((m) => typeof m.id !== 'number' || !Number.isSafeInteger(m.id)).length, 0);
  });

  test('pushSync(): the relay push and a reset reach the host', async () => {
    assert.equal(f.pushSync({ seq: 42, tags: ['d70bb4348da240ef48f3c0c3697b9a99'], dev: 's_0123456789abcdef01234567' }), true);
    assert.equal(f.pushSync({ seq: 43, tags: null, epoch: '0123456789abcdef', hello: true }), true);
    assert.equal(f.pushSync({ reset: true, epoch: 'fedcba9876543210' }), true);
    assert.equal(f.pushSync(null), false);
    await waitFor(() => host.ops('sync.push').length === 3, 5000, 'three pushes');
    assert.deepEqual(host.ops('sync.push'), [
      { op: 'sync.push', seq: 42, tags: ['d70bb4348da240ef48f3c0c3697b9a99'] },
      { op: 'sync.push', seq: 43, tags: null, epoch: '0123456789abcdef' },
      { op: 'sync.push', reset: true, epoch: 'fedcba9876543210' },
    ]);
  });

  test('an answer for a link that is gone is dropped (the next host never sees it)', async () => {
    host.send({ t: 'net', id: 77, req: { method: 'GET', path: '/sync/v1/hang' } });
    await waitFor(() => holds.has('/sync/v1/hang'), 5000, 'the held request');
    await host.kill();
    host = await startFakeSvc({ pipe: p, secret: sec, root, features: [...SVC_FEATURES, 'sync'] });
    await waitFor(() => host.ops('sync.net').length === 1, 15_000, 'sync.net on the new link');
    holds.get('/sync/v1/hang')({ status: 200, json: { ok: true } });
    holds.delete('/sync/v1/hang');
    await delay(200);
    assert.equal(host.ops('net.res').length, 0);
  });

  test('a host without `sync`: no sync feature, no sync.net, pushes are not sent, net is still answered', async () => {
    await host.kill();
    host = null;
    hostPlain = await startFakeSvc({ pipe: p, secret: sec, root });
    await waitFor(() => hostPlain.ops('auth').length === 1 && f.features().includes('fs'), 15_000, 'the plain host');
    assert.deepEqual(f.features(), [...SVC_FEATURES]);
    const c = await RawClient.open(sPort);
    try {
      assert.ok(!c.info.features.includes('sync'));
    } finally {
      c.close();
    }
    assert.equal(f.pushSync({ seq: 1, tags: null }), false);
    assert.equal(f.syncState(SYNC_STATE), false);
    hostPlain.send({ t: 'net', id: 3, req: { method: 'GET', path: '/sync/v1/usage' } });
    await waitFor(() => hostPlain.ops('net.res').length === 1, 5000, 'net.res');
    await delay(100);
    assert.equal(hostPlain.ops('sync.net').length, 0);
    assert.equal(hostPlain.ops('sync.push').length, 0);
  });

  test('an engine without a transport answers "sync is not available in this engine"', async () => {
    const p2 = pipeName();
    const s2 = crypto.randomBytes(32).toString('base64url');
    const h = await startFakeSvc({ pipe: p2, secret: s2, root, features: [...SVC_FEATURES, 'sync'] });
    const g = createSvcForwarder({ log: quiet, registry: createPhoneRegistry() });
    try {
      g.start({ pipe: p2, secret: s2 });
      const net0 = await waitFor(() => h.ops('sync.net')[0], 8000, 'sync.net');
      assert.deepEqual(net0, { op: 'sync.net', state: 'none', dev: '', epoch: '', limits: { ...DEFAULT_LIMITS }, push: false });
      h.send({ t: 'net', id: 1, req: { method: 'GET', path: '/sync/v1/usage' } });
      const r = await waitFor(() => h.ops('net.res')[0], 5000, 'net.res');
      assert.deepEqual(r, { op: 'net.res', id: 1, status: 0, e: 'sync is not available in this engine' });
    } finally {
      g.dispose();
      await h.kill();
    }
  });
});

// ------------------------------------------------------------------------------------------------
// The door (desktop app M6, PROTOCOL.md §10.19): a host whose ready offers "relay"
// ------------------------------------------------------------------------------------------------

describe('services forwarder: a door host (M6)', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tp-svcpipe-door-'));
  after(() => fs.rmSync(root, { recursive: true, force: true }));

  async function doorPair({ fallback = [], door = ['relay', 'helper'] } = {}) {
    const pipe = pipeName();
    const secret = crypto.randomBytes(32).toString('base64url');
    const host = await startFakeSvc({ pipe, secret, root, features: [...SVC_FEATURES, 'sync', 'pty2'], door });
    const seen = { delegate: [], relay: [], log: [] };
    const stub = { state: () => ({ state: 'none', dev: '', epoch: '', limits: { ...DEFAULT_LIMITS }, push: false }), request: async () => ({ status: 0, e: 'x' }) };
    const registry = createPhoneRegistry();
    const f = createSvcForwarder({
      log: quiet,
      registry,
      hostname: 'TEST-PC',
      machineId: '01TESTMACHINE0000000000000',
      version: '9.9.9',
      syncNet: stub,
      delegable: DOOR_PARTS,
      fallback,
      onDelegate: (parts) => seen.delegate.push(parts),
      doorTap: { relay: (m) => seen.relay.push(m), log: (m) => seen.log.push(m) },
    });
    return { host, f, seen, pipe, secret, stub, registry };
  }

  /** A phone socket for the registry: records text and binary messages in order; `buffered` is its bufferedAmount. */
  function fakeSocket(id) {
    const sock = {
      id,
      got: [],
      buffered: 0,
      open: true,
      sendText(text) {
        sock.got.push({ kind: 'text', msg: JSON.parse(text) });
      },
      sendBinary(buf) {
        sock.got.push({ kind: 'bin', buf: Buffer.from(buf) });
      },
      get bufferedAmount() {
        return sock.buffered;
      },
      isOpen() {
        return sock.open;
      },
    };
    return sock;
  }

  test('ready.door → relay and helper delegated once; engine op with delegate/port/host/pid; relay.tags; no sync.net', async () => {
    const { host, f, seen, pipe, secret, stub } = await doorPair();
    try {
      assert.deepEqual(DOOR_PARTS, ['relay', 'helper']);
      f.setPairTags(['t1', 't2', 't3', 't4']);
      const decided = f.whenDecided(5000);
      f.start({ pipe, secret });
      assert.deepEqual(await decided, ['relay', 'helper']);
      assert.deepEqual(seen.delegate, [['relay', 'helper']]);
      assert.deepEqual(f.delegated(), ['relay', 'helper']);
      assert.equal(f.hostPid(), process.pid, 'the pid of the host hello');
      const eng = await waitFor(() => host.ops('engine')[0], 5000, 'engine op');
      assert.deepEqual(eng, { op: 'engine', machineId: '01TESTMACHINE0000000000000', hostname: 'TEST-PC', version: '9.9.9', delegate: ['relay', 'helper'] });
      const tags = await waitFor(() => host.ops('relay.tags')[0], 5000, 'relay.tags');
      assert.deepEqual(tags, { op: 'relay.tags', tags: ['t1', 't2', 't3'] }, 'at most 3, after the engine op');
      f.setEngineInfo({ port: 4321, host: '127.0.0.1', pid: 77 });
      const eng2 = await waitFor(() => host.ops('engine')[1], 5000, 'second engine op');
      assert.deepEqual(eng2, { op: 'engine', machineId: '01TESTMACHINE0000000000000', hostname: 'TEST-PC', version: '9.9.9', port: 4321, host: '127.0.0.1', pid: 77, delegate: ['relay', 'helper'] });
      f.setPairTags([]);
      await waitFor(() => host.ops('relay.tags').some((x) => x.tags.length === 0), 5000, 'empty relay.tags');
      // RC1: while the door runs the relay, the engine never reports its own sync transport.
      assert.equal(f.syncState({ state: 'ok' }), false);
      assert.equal(f.pushSync({ seq: 1, tags: null }), false);
      f.setSyncNet(stub);
      await delay(100);
      assert.equal(host.ops('sync.net').length, 0);
      assert.equal(host.ops('sync.push').length, 0);
      // The door's lines.
      host.send({ t: 'relay', state: 'connected', url: 'https://pc.example.com', version: '1.2.0', multi: true });
      host.send({ t: 'door', relay: { configured: true, url: 'https://pc.example.com', connected: true }, helper: { running: true, pid: 4242, restarts: 0, lastError: null }, screen: { streams: 1 }, streaming: ['c9'] });
      host.send({ t: 'log', at: 1, level: 'INFO', scope: 'relay', msg: 'relay: connected' });
      await waitFor(() => seen.relay.length === 1 && seen.log.length === 1 && f.doorStatus(), 5000, 'door lines');
      assert.equal(seen.relay[0].url, 'https://pc.example.com');
      assert.equal(f.doorStatus().relay.connected, true);
      assert.deepEqual(f.doorStatus().helper, { running: true, pid: 4242, restarts: 0, lastError: null });
      assert.deepEqual(f.doorStatus().streaming, ['c9']);
      // A door call carries the caller (kind included) and is not counted against the per-client cap.
      const r = await f.callDoor('relay.share', {}, { id: 'c9', via: 'relay', clientName: 'Laptop', device: 'Laptop', local: false, deviceId: 'd_0123456789ABCDEFGHJKMNPQRS', deviceKind: 'computer' });
      assert.equal(r.m, 'relay.share');
      assert.deepEqual(r.client, { id: 'c9', via: 'relay', name: 'Laptop', device: 'Laptop', local: false, deviceId: 'd_0123456789ABCDEFGHJKMNPQRS', kind: 'computer' });
      // The host restarts without a door (an older app): the engine takes the relay back (shrinks only).
      await host.kill();
      const plain = await startFakeSvc({ pipe, secret, root, features: SVC_FEATURES });
      try {
        await waitFor(() => seen.delegate.length === 2, 10_000, 'delegation shrinks');
        assert.deepEqual(seen.delegate[1], []);
        assert.deepEqual(f.delegated(), []);
      } finally {
        await plain.kill();
      }
      const again = await startFakeSvc({ pipe, secret, root, features: SVC_FEATURES, door: ['relay'] });
      try {
        const eng3 = await waitFor(() => again.ops('engine')[0], 10_000, 'engine op after a reconnect');
        assert.deepEqual(eng3.delegate, [], 'never grows again');
        assert.deepEqual(f.delegated(), []);
      } finally {
        await again.kill();
      }
    } finally {
      f.dispose();
      await host.kill().catch(() => {});
    }
  });

  test('config.json nodeFallback ["relay"]: the engine keeps the relay (delegate ["helper"], its own sync.net)', async () => {
    const { host, f, seen, pipe, secret } = await doorPair({ fallback: ['relay'] });
    try {
      f.start({ pipe, secret });
      assert.deepEqual(await f.whenDecided(5000), ['helper']);
      assert.deepEqual(seen.delegate, [['helper']]);
      const eng = await waitFor(() => host.ops('engine')[0], 5000, 'engine op');
      assert.deepEqual(eng.delegate, ['helper']);
      await waitFor(() => host.ops('sync.net')[0], 5000, 'sync.net');
      assert.equal(host.ops('relay.tags').length, 0);
    } finally {
      f.dispose();
      await host.kill();
    }
  });

  test('config.json nodeFallback ["relay","helper"]: nothing is delegated', async () => {
    const { host, f, seen, pipe, secret } = await doorPair({ fallback: ['relay', 'helper'] });
    try {
      f.start({ pipe, secret });
      assert.deepEqual(await f.whenDecided(5000), []);
      assert.deepEqual(seen.delegate, [[]]);
      const eng = await waitFor(() => host.ops('engine')[0], 5000, 'engine op');
      assert.deepEqual(eng.delegate, []);
    } finally {
      f.dispose();
      await host.kill();
    }
  });

  test('{t:"bin"} → a binary message to the "to" sockets only, after the meta event that precedes it', async () => {
    const { host, f, pipe, secret, registry } = await doorPair();
    const a = fakeSocket('c1');
    const b = fakeSocket('c2');
    registry.add(a);
    registry.add(b);
    try {
      f.start({ pipe, secret });
      await f.whenDecided(5000);
      const frame = Buffer.from([0x01, 0, 0, 0, 7, 0xff, 0xff, 0xff, 0xd8, 0xff, 0xd9]);
      host.send({ t: 'evt', ev: 'screen.meta', p: { seq: 7, monitor: -1, width: 2, height: 2, cursor: null }, to: ['c1'] });
      host.send({ t: 'bin', to: ['c1'], b64: frame.toString('base64') });
      await waitFor(() => a.got.length === 2, 5000, 'the meta and the frame');
      assert.equal(a.got[0].kind, 'text');
      assert.equal(a.got[0].msg.ev, 'screen.meta');
      assert.equal(a.got[1].kind, 'bin');
      assert.deepEqual(a.got[1].buf, frame);
      // Malformed lines are ignored; a frame for both reaches both.
      host.send({ t: 'bin', b64: frame.toString('base64') });
      host.send({ t: 'bin', to: ['c1'], b64: 5 });
      host.send({ t: 'bin', to: [], b64: frame.toString('base64') });
      host.send({ t: 'bin', to: ['c1', 'c2', 'nobody'], b64: frame.toString('base64') });
      await waitFor(() => b.got.length === 1, 5000, 'the frame for both');
      await delay(100);
      assert.equal(a.got.length, 3);
      assert.deepEqual(b.got[0].buf, frame);
      assert.equal(host.ops('client.buffered').length, 0, 'never backed up: no report');
    } finally {
      f.dispose();
      await host.kill();
    }
  });

  test('client.buffered: only the edges, high after a frame crossed 4 MiB, low once it drains; none after a close', async () => {
    const { host, f, pipe, secret, registry } = await doorPair();
    const a = fakeSocket('c1');
    registry.add(a);
    const bin = { t: 'bin', to: ['c1'], b64: Buffer.from([1, 0, 0, 0, 1, 0, 0, 0xff, 0xd8]).toString('base64') };
    try {
      f.start({ pipe, secret });
      await f.whenDecided(5000);
      a.buffered = DOOR_BUFFERED_HIGH; // not above: not backed up
      host.send(bin);
      await waitFor(() => a.got.length === 1, 5000, 'frame 1');
      await delay(150);
      assert.equal(host.ops('client.buffered').length, 0);
      a.buffered = DOOR_BUFFERED_HIGH + 1;
      host.send(bin);
      host.send(bin);
      await waitFor(() => host.ops('client.buffered').length === 1, 5000, 'the high edge');
      assert.deepEqual(host.ops('client.buffered')[0], { op: 'client.buffered', client: { id: 'c1' }, high: true });
      await delay(200);
      assert.equal(host.ops('client.buffered').length, 1, 'one report per edge');
      a.buffered = 1024;
      await waitFor(() => host.ops('client.buffered').length === 2, 5000, 'the low edge');
      assert.deepEqual(host.ops('client.buffered')[1], { op: 'client.buffered', client: { id: 'c1' }, high: false });
      // Backed up again, then the socket closes: client.closed, and no low edge for a closed socket.
      a.buffered = 8 * 1024 * 1024;
      host.send(bin);
      await waitFor(() => host.ops('client.buffered').length === 3, 5000, 'high again');
      a.open = false;
      registry.delete(a);
      f.onClientClose(a);
      await waitFor(() => host.ops('client.closed').some((x) => x.client.id === 'c1'), 5000, 'client.closed');
      a.buffered = 0;
      await delay(200);
      assert.equal(host.ops('client.buffered').length, 3);
    } finally {
      f.dispose();
      await host.kill();
    }
  });

  test('lockDelegate: no host in time → nothing delegated, and a later door ready does not change it', async () => {
    const { host, f, seen, pipe, secret } = await doorPair();
    try {
      assert.equal(await f.whenDecided(50), null, 'not decided yet');
      assert.deepEqual(f.lockDelegate([]), []);
      assert.deepEqual(seen.delegate, [[]]);
      f.start({ pipe, secret });
      const eng = await waitFor(() => host.ops('engine')[0], 5000, 'engine op');
      assert.deepEqual(eng.delegate, []);
      assert.deepEqual(seen.delegate, [[]], 'decided once');
    } finally {
      f.dispose();
      await host.kill();
    }
  });

  test('doorTimeoutFor: §10.19 timeouts', () => {
    assert.equal(doorTimeoutFor('relay.set', {}), 30_000);
    assert.equal(doorTimeoutFor('relay.share', {}), 30_000);
    assert.equal(doorTimeoutFor('syncnet.enroll', {}), 70_000);
    assert.equal(doorTimeoutFor('sys.info', {}), 70_000);
    assert.equal(doorTimeoutFor('door.clipFormats', {}), 70_000);
    assert.equal(doorTimeoutFor('input.text', { text: 'abcd' }), 60_020);
    assert.equal(doorTimeoutFor(42, {}), 30_000);
  });
});

describe('the helper part (M6b, createDoorHelperPart)', () => {
  /** A forwarder stand-in: records callDoor, says what the door's t:"door" line and the host said. */
  function fakeSvc({ hostPid = 7001, pty = { mode: 'ptyd', pid: 7002 }, door = null } = {}) {
    const calls = [];
    return {
      calls,
      door,
      callDoor: async (m, p, client) => {
        calls.push({ m, p, client });
        return { door: m };
      },
      doorStatus() {
        return this.door;
      },
      hostPid: () => hostPid,
      ptyInfo: () => pty,
    };
  }
  /** A local set like system.js / screen.js: answers {local: m}. */
  function localSet(names) {
    const seen = [];
    const closed = [];
    return {
      seen,
      closed,
      methods: Object.fromEntries(names.map((m) => [m, async (p, client) => {
        seen.push({ m, p, client });
        return { local: m };
      }])),
      onClientClose(client) {
        closed.push(client);
      },
      monitorStatus: () => ({ screen: { streams: 3 } }),
      describeClient: (client) => ({ streaming: client?.id === 'c1' }),
    };
  }

  test('lists every helper method; waits for the decision; then local or the door', async () => {
    const svc = fakeSvc();
    const sys = localSet(['sys.info', 'proc.kill']);
    const scr = localSet(['screen.start', 'input.mouse']);
    let delegated = false;
    let settle;
    const decided = new Promise((r) => (settle = r));
    const part = createDoorHelperPart({ svc, sets: [sys, null, scr], decided: () => decided, delegated: () => delegated });
    assert.deepEqual(Object.keys(part.methods).sort(), [...DOOR_HELPER_METHODS].sort());
    for (const m of ['sys.info', 'proc.list', 'proc.kill', 'power', 'clip.get', 'clip.set', 'sys.open', 'screen.monitors', 'screen.start', 'screen.ack', 'screen.stop', 'screen.snapshot', 'input.mouse', 'input.key', 'input.keyraw', 'input.releaseAll', 'input.text']) {
      assert.ok(DOOR_HELPER_METHODS.includes(m), m);
    }
    const client = { id: 'c1' };
    let answered = false;
    const pending = part.methods['sys.info']({}, client).then((r) => {
      answered = true;
      return r;
    });
    await delay(50);
    assert.equal(answered, false, 'no answer before the delegation is decided');
    settle();
    assert.deepEqual(await pending, { local: 'sys.info' });
    assert.deepEqual(await part.methods['input.mouse']({ x: 1 }, client), { local: 'input.mouse' });
    await assert.rejects(part.methods['proc.list']({}, client), { message: 'unknown method: proc.list' });
    delegated = true;
    assert.deepEqual(await part.methods['proc.list']({ limit: 5 }, client), { door: 'proc.list' });
    assert.deepEqual(svc.calls, [{ m: 'proc.list', p: { limit: 5 }, client }]);
    assert.equal(sys.seen.length, 1, 'the local sets are not called while delegated');
  });

  test('proc.kill while this engine runs the helper: the host and ptyd pids are refused, the rest goes to system.js', async () => {
    const svc = fakeSvc();
    const sys = localSet(['proc.kill']);
    const part = createDoorHelperPart({ svc, sets: [sys], delegated: () => false });
    const kill = (p) => part.methods['proc.kill'](p, null);
    await assert.rejects(kill({ pid: 7001 }), { message: 'refusing to kill the TermPocket agent' });
    await assert.rejects(kill({ pid: 7002, force: true }), { message: 'refusing to kill the TermPocket terminal host' });
    // Invalid params and pid ≤ 4 are system.js's to answer (its messages, its order).
    for (const p of [{ pid: 7001, force: 'x' }, { pid: 3 }, { pid: '7001' }, { pid: 99 }]) assert.deepEqual(await kill(p), { local: 'proc.kill' });
    assert.equal(sys.seen.length, 4);
    // A terminal host that is not ptyd is not refused here.
    const other = createDoorHelperPart({ svc: fakeSvc({ pty: { mode: 'none', pid: 7002 } }), sets: [sys], delegated: () => false });
    assert.deepEqual(await other.methods['proc.kill']({ pid: 7002 }, null), { local: 'proc.kill' });
    // Delegated: the door applies the rules itself.
    const door = fakeSvc();
    const dpart = createDoorHelperPart({ svc: door, sets: [sys], delegated: () => true });
    assert.deepEqual(await dpart.methods['proc.kill']({ pid: 7001 }, null), { door: 'proc.kill' });
  });

  test('status: the door cache while delegated (screen, streaming), else the local sets; onClientClose only locally', async () => {
    const svc = fakeSvc({ door: { screen: { streams: 2 }, streaming: ['c7'] } });
    const scr = localSet(['screen.start']);
    let delegated = false;
    const part = createDoorHelperPart({ svc, sets: [scr], delegated: () => delegated });
    assert.deepEqual(part.monitorStatus(), { screen: { streams: 3 } });
    assert.deepEqual(part.describeClient({ id: 'c1' }), { streaming: true });
    await part.onClientClose({ id: 'c1' });
    assert.equal(scr.closed.length, 1);
    delegated = true;
    assert.deepEqual(part.monitorStatus(), { screen: { streams: 2 } });
    assert.deepEqual(part.describeClient({ id: 'c7' }), { streaming: true });
    assert.deepEqual(part.describeClient({ id: 'c1' }), { streaming: false });
    await part.onClientClose({ id: 'c7' });
    assert.equal(scr.closed.length, 1, 'the door hears of it through client.closed');
    svc.door = null;
    assert.deepEqual(part.monitorStatus(), { screen: { streams: 0 } });
    assert.deepEqual(part.describeClient({ id: 'c7' }), { streaming: false });
  });
});
