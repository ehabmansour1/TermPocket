// The engine's file-services forwarder (svcClient.js, PROTOCOL.md §10.5–10.12) against a FAKE services
// host written in JS: the pipe handshake, forwarding with the caller's client id, error codes on the wire,
// `to` routing of events, dynamic features, E_NOSVC / E_BUSY, and `ws` on pty.* (an in-process PTY manager
// with a fake spawn, so no shell starts and this runs on every OS without cargo).
//
// Isolation from a live install: an in-memory config on port 0, no loadConfig(), the in-process PTY core
// (no PTY host pipe), and a fake services pipe named termpocket-svc-test-<pid>-<random>.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { WebSocket } from 'ws';

import { createAgentServer, createPhoneRegistry, cleanDevice } from '../src/server.js';
import { createPtyManager } from '../src/pty.js';
import {
  createSvcForwarder,
  svcClientProof,
  svcProof,
  SVC_FEATURES,
  SVC_MAX_INFLIGHT,
  SVC_NS,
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
 * `workspace.resolve` with `{ws, roots:[root]}` (E_NOWS for UNKNOWN_WS); `fs.hang` never. `push(ev, p, to)`
 * sends an event. `badProof` makes the host prove a different secret. `features`: what `ready` advertises
 * (add 'sync' for an M4 host). `send(obj)` writes any line to every connection (e.g. a `{t:"net"}` request).
 */
async function startFakeSvc({ pipe, secret, root, badProof = false, features = SVC_FEATURES }) {
  const received = [];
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
        return send({ t: 'ready', protocol: 1, version: 'fake', features, ptyWs: {} });
      }
      if (msg.op !== 'call') return;
      const { id, m, p, client } = msg;
      if (m === 'fs.hang') return;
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
    ws.on('message', (data) => {
      const msg = JSON.parse(String(data));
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
// Fixture: a real agent server with an in-process PTY manager (fake spawn) and the forwarder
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
const spawned = [];
const clients = [];

function fakeSpawn(shell, args, opts) {
  let onExit = null;
  let onData = null;
  const proc = {
    pid: 4000 + spawned.length,
    cwd: opts.cwd,
    onData: (cb) => (onData = cb),
    /** Output of the fake shell. */
    emitData(d) {
      onData?.(d);
    },
    onExit: (cb) => (onExit = cb),
    write() {},
    resize() {},
    kill() {
      onExit?.({ exitCode: 0 });
    },
    exit(code) {
      onExit?.({ exitCode: code });
    },
  };
  spawned.push(proc);
  return proc;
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
  pty = createPtyManager({ config, log: quiet, registry, spawn: fakeSpawn });
  svc = createSvcForwarder({ log: quiet, registry, pty, hostname: 'TEST-PC', machineId: '01TESTMACHINE0000000000000', version: '9.9.9' });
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
    assert.deepEqual(eng, { op: 'engine', machineId: '01TESTMACHINE0000000000000', hostname: 'TEST-PC', version: '9.9.9' });
    // And reported the live terminals once the PTY manager was ready, and which of them rang the bell.
    const live = await waitFor(() => fake.ops('pty.live')[0], 5000, 'pty.live op');
    assert.ok(Array.isArray(live.sessions));
    const att = await waitFor(() => fake.ops('pty.attention')[0], 5000, 'pty.attention after ready');
    assert.deepEqual(att, { op: 'pty.attention', ids: [] });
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

  test('8. pty.create {ws} runs in the first root, pty.list {ws} filters, Session.ws, pty.assign', async () => {
    const watcher = await client();
    const s = await a.ok('pty.create', { ws: WS });
    assert.equal(s.cwd, root);
    assert.equal(s.ws, WS);
    assert.equal(spawned.at(-1).cwd, root, 'the shell started in the folder');
    // The first pty.changed that lists it already carries the workspace.
    const ch = await watcher.waitEvent('pty.changed', (p) => p.sessions.some((x) => x.id === s.id));
    assert.equal(ch.p.sessions.find((x) => x.id === s.id).ws, WS);

    // A relative cwd is the folder's, not the agent's.
    const s2 = await a.ok('pty.create', { ws: WS, cwd: 'sub' });
    assert.equal(s2.cwd, path.join(root, 'sub'));
    // A terminal of no workspace.
    const plain = await a.ok('pty.create', { cwd: root });
    assert.equal(plain.ws, null);

    const mine = await a.ok('pty.list', { ws: WS });
    assert.deepEqual(mine.map((x) => x.id).sort(), [s.id, s2.id].sort());
    const all = await a.ok('pty.list', {});
    assert.equal(all.find((x) => x.id === plain.id).ws, null);
    assert.equal(all.find((x) => x.id === s.id).ws, WS);
    const att = await a.ok('pty.attach', { id: s.id });
    assert.equal(att.session.ws, WS);

    // An unknown workspace: the services' E_NOWS reaches the client.
    const bad = await a.call('pty.create', { ws: UNKNOWN_WS });
    assert.equal(bad.code, 'E_NOWS');
    assert.equal((await a.call('pty.create', { ws: 5 })).code, 'E_BADPARAM');

    // Move out of the folder, and back in.
    const moved = await a.ok('pty.assign', { id: s2.id, ws: null });
    assert.equal(moved.ws, null);
    assert.deepEqual((await a.ok('pty.list', { ws: WS })).map((x) => x.id), [s.id]);
    const back = await a.ok('pty.assign', { id: plain.id, ws: WS });
    assert.equal(back.ws, WS);
    const unknown = await a.call('pty.assign', { id: 'p999', ws: null });
    assert.equal(unknown.ok, false);
    assert.equal(unknown.e, 'unknown terminal: p999');
    assert.equal((await a.call('pty.assign', { id: s.id, ws: UNKNOWN_WS })).code, 'E_NOWS');
    assert.equal((await a.call('pty.assign', { id: s.id })).code, 'E_BADPARAM');

    // 9. The host was told, with createdAt.
    const links = fake.ops('pty.link');
    const l1 = links.find((x) => x.id === s.id);
    assert.deepEqual(l1, { op: 'pty.link', id: s.id, ws: WS, createdAt: s.createdAt });
    assert.ok(Number.isFinite(l1.createdAt));
    assert.ok(links.some((x) => x.id === plain.id && x.ws === WS));
    assert.ok(fake.ops('pty.unlink').some((x) => x.id === s2.id));

    // An exited terminal: unlinked for the host (Recent counts running ones), still in its folder here.
    const proc = spawned.find((x) => x.pid === s.pid) ?? spawned[0];
    proc.exit(3);
    await a.waitEvent('pty.exit', (p) => p.id === s.id);
    await waitFor(() => fake.ops('pty.unlink').some((x) => x.id === s.id), 5000, 'pty.unlink on exit');
    const after = await a.ok('pty.list', { ws: WS });
    const ex = after.find((x) => x.id === s.id);
    assert.ok(ex && ex.exited && ex.ws === WS, 'the exited terminal stays in its folder');
    // Moving an exited terminal is local: the host's links count running terminals only.
    const linksBefore = fake.ops('pty.link').length;
    assert.equal((await a.ok('pty.assign', { id: s.id, ws: WS })).ws, WS);
    await delay(100);
    assert.equal(fake.ops('pty.link').length, linksBefore, 'no pty.link for an exited terminal');
    // Killed: it leaves the list and its link.
    await a.ok('pty.kill', { id: s.id });
    assert.ok(!(await a.ok('pty.list', { ws: WS })).some((x) => x.id === s.id));
  });

  test('a BEL rings: Session.attention and pty.attention {ids} to the host; pty.input clears it', async () => {
    const s = await a.ok('pty.create', { cwd: root });
    assert.equal(s.attention, false);
    const proc = spawned.find((x) => x.pid === s.pid) ?? spawned.at(-1);
    const sent = () => fake.ops('pty.attention');
    // A BEL that only ends an OSC string (a shell setting the title) is not a bell.
    proc.emitData('\x1b]0;my title\x07prompt> ');
    await delay(100);
    assert.equal((await a.ok('pty.list', {})).find((x) => x.id === s.id).attention, false);
    assert.ok(!sent().some((x) => x.ids.includes(s.id)));

    proc.emitData('build finished\x07');
    await a.waitEvent('pty.changed', (p) => p.sessions.some((x) => x.id === s.id && x.attention === true));
    await waitFor(() => sent().at(-1)?.ids.includes(s.id), 5000, 'pty.attention with the terminal');
    assert.equal((await a.ok('pty.attach', { id: s.id })).session.attention, true);
    const count = sent().length;
    proc.emitData('again\x07');
    await delay(100);
    assert.equal(sent().length, count, 'unchanged set: nothing sent');

    a.events.length = 0;
    await a.ok('pty.input', { id: s.id, d: 'x' });
    await a.waitEvent('pty.changed', (p) => p.sessions.some((x) => x.id === s.id && x.attention === false));
    await waitFor(() => sent().length > count && !sent().at(-1).ids.includes(s.id), 5000, 'pty.attention without it');
    await a.ok('pty.kill', { id: s.id });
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
    a.hung = hung;
  });

  test('7. the host goes away: pending calls fail with E_NOSVC, features.changed without fs', async () => {
    b.events.length = 0;
    await fake.kill();
    const frames = await Promise.all(a.hung);
    for (const f of frames) assert.equal(f.code, 'E_NOSVC');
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
    for (const m of ['sync.upload', 'sync.apply', 'sync.undo', 'sync.export', 'sync.import']) assert.equal(timeoutFor(m), 150_000, m);
    assert.equal(timeoutFor('sync.status'), 60_000);
    assert.equal(timeoutFor('sync.preview'), 60_000);
    assert.equal(timeoutFor('git.commit'), 70_000);
    for (const m of ['sync.dismiss', 'sync.list', 'fs.read', 'workspace.open', null]) assert.equal(timeoutFor(m), 30_000, String(m));
    assert.ok(SVC_NS.has('sync'));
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
