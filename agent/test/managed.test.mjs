// Managed mode (`node agent/src/index.js --managed`, PROTOCOL.md §10): the TermPocket desktop app's
// "engine". JSON status lines on stdout, logs on stderr, a machineId persisted in config.json and sent in
// the `auth` result, a `fatal` line on a failed start, and a clean exit on stdin EOF / SIGTERM that leaves
// the PTY host (and every terminal in it) running. M3: pairing requests answered with a stdin
// `pair.decide` line (pair.request / pair.done / device.connected lines), secrets never on stderr.
//
// Every agent started here gets its own temp TERMPOCKET_HOME, port 0 (or a port this test owns) and a
// unique PTY-host pipe, so the user's real config, agent and PTY host are never touched.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocket, WebSocketServer } from 'ws';

import { generateMachineId, getConfigDir, loadConfig, macConfigDir, MACHINE_ID_RE } from '../src/config.js';
import { startRelayClient } from '../src/relayClient.js';
import { shutdownPtyHost, readHostInfo, pidAlive } from '../src/ptyhostClient.js';
import { PROTOCOL_VERSION, VERSION } from '../src/server.js';
import { DEVICE_TOKEN_RE } from '../src/devices.js';

const AGENT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'src', 'index.js');
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const quiet = { info() {}, warn() {}, error() {}, debug() {} };

let tmp;
let seq = 0;
const cleanups = [];
const pipeName = () =>
  process.platform === 'win32'
    ? `\\\\.\\pipe\\termpocket-managed-test-${process.pid}-${Date.now().toString(36)}-${++seq}`
    : path.join(os.tmpdir(), `termpocket-managed-test-${process.pid}-${++seq}.sock`);
const newHome = () => fs.mkdtempSync(path.join(tmp, 'home-'));

before(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-managed-'));
});
after(async () => {
  for (const c of cleanups.splice(0).reverse()) {
    try {
      await c();
    } catch {
      /* best effort */
    }
  }
  await delay(200);
  try {
    fs.rmSync(tmp, { recursive: true, force: true });
  } catch {
    /* Windows may still hold a handle briefly */
  }
});

async function waitFor(fn, timeoutMs = 10_000, what = 'condition') {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out waiting for ${what}`);
    await delay(20);
  }
}

/** The environment of a test agent: the inherited one minus every TERMPOCKET_ / VSCONTROL_ setting. */
function agentEnv(home, extra = {}) {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) if (!/^(TERMPOCKET|VSCONTROL)_/i.test(k)) env[k] = v;
  return {
    ...env,
    TERMPOCKET_HOME: home,
    TERMPOCKET_PORT: '0',
    TERMPOCKET_HOST: '127.0.0.1',
    TERMPOCKET_PTYHOST: 'inprocess', // no detached process unless a test asks for one
    TERMPOCKET_PTYHOST_PIPE: pipeName(),
    TERMPOCKET_DRYRUN_INPUT: '1',
    ...extra,
  };
}

/**
 * Start `index.js --managed`. Returns {child, lines (parsed stdout JSON), raw (every stdout line), stderr(),
 * next(pred) (resolves with the first line matching pred), exited (promise of {code, signal})}.
 */
function startManaged(env) {
  const child = spawn(process.execPath, [AGENT, '--managed'], { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  const lines = [];
  const raw = [];
  let err = '';
  let buf = '';
  child.stdout.setEncoding('utf8');
  child.stdout.on('data', (d) => {
    buf += d;
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i).replace(/\r$/, '');
      buf = buf.slice(i + 1);
      raw.push(line);
      try {
        lines.push(JSON.parse(line));
      } catch {
        /* asserted on below: stdout must hold JSON only */
      }
    }
  });
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', (d) => (err += d));
  const exited = new Promise((resolve) => child.on('exit', (code, signal) => resolve({ code, signal })));
  cleanups.push(async () => {
    if (child.exitCode === null && child.signalCode === null) {
      child.kill();
      await exited;
    }
  });
  const next = (pred, what = 'status line', timeoutMs = 20_000) =>
    waitFor(() => lines.find(pred) ?? (child.exitCode !== null ? Promise.reject(new Error(`agent exited (${child.exitCode}) before ${what}:\n${err}`)) : null), timeoutMs, `${what}\n${err}`);
  return { child, lines, raw, stderr: () => err, next, exited };
}

/** Phone-socket auth against a running agent; resolves with the auth result. */
function authenticate(port, token) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
    const t = setTimeout(() => {
      ws.terminate();
      reject(new Error('auth timed out'));
    }, 10_000);
    ws.on('open', () => ws.send(JSON.stringify({ t: 'req', id: 1, m: 'auth', p: { token, client: 'test' } })));
    ws.on('message', (d) => {
      const m = JSON.parse(String(d));
      if (m.t !== 'res' || m.id !== 1) return;
      clearTimeout(t);
      ws.close(1000);
      if (m.ok) resolve(m.r);
      else reject(new Error(m.e));
    });
    ws.on('error', (e) => {
      clearTimeout(t);
      reject(e);
    });
  });
}

const readConfig = (home) => JSON.parse(fs.readFileSync(path.join(home, 'config.json'), 'utf8'));

/**
 * A raw /ws socket: `send(m, p)` sends a request and resolves with its response frame; `events` collects
 * every event; `closed` resolves {code, reason}.
 */
function rawSocket(port) {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
    let id = 0;
    const waiting = new Map();
    const events = [];
    const closed = new Promise((r) => ws.on('close', (code, reason) => r({ code, reason: String(reason) })));
    ws.on('message', (d) => {
      const m = JSON.parse(String(d));
      if (m.t === 'res' && waiting.has(m.id)) {
        waiting.get(m.id)(m);
        waiting.delete(m.id);
      } else if (m.t === 'evt') events.push(m);
    });
    ws.once('error', reject);
    ws.once('open', () =>
      resolve({
        ws,
        events,
        closed,
        send: (m, p = {}) =>
          new Promise((r) => {
            const n = ++id;
            waiting.set(n, r);
            ws.send(JSON.stringify({ t: 'req', id: n, m, p }));
          }),
      }),
    );
  });
}

// ------------------------------------------------------------------------------------------------
// config.js: machineId, config folder
// ------------------------------------------------------------------------------------------------

describe('config: machineId and the config folder', () => {
  test('generateMachineId: 26 Crockford base32 chars, time-ordered, unique', () => {
    const a = generateMachineId(1_700_000_000_000);
    const b = generateMachineId(1_700_000_000_001);
    assert.match(a, MACHINE_ID_RE);
    assert.equal(a.length, 26);
    assert.ok(a.slice(0, 10) < b.slice(0, 10), 'the time part sorts by creation time');
    assert.notEqual(generateMachineId(5), generateMachineId(5), 'random part');
    assert.doesNotMatch(generateMachineId(), /[ILOU]/);
  });

  test('loadConfig creates a machineId once, keeps it, and never replaces a sane existing one', () => {
    const home = newHome();
    const c1 = loadConfig({ env: { TERMPOCKET_HOME: home } });
    assert.match(c1.machineId, MACHINE_ID_RE);
    assert.equal(readConfig(home).machineId, c1.machineId, 'persisted');
    assert.equal(loadConfig({ env: { TERMPOCKET_HOME: home } }).machineId, c1.machineId, 'stable');

    // An existing config without one (an older agent's file, with a BOM): added, everything else kept.
    const home2 = newHome();
    fs.writeFileSync(path.join(home2, 'config.json'), '\ufeff' + JSON.stringify({ port: 9999, token: 't'.repeat(43), custom: 1 }));
    const c2 = loadConfig({ env: { TERMPOCKET_HOME: home2 } });
    const f2 = readConfig(home2);
    assert.match(f2.machineId, MACHINE_ID_RE);
    assert.equal(c2.machineId, f2.machineId);
    assert.equal(f2.token, 't'.repeat(43));
    assert.equal(f2.port, 9999);
    assert.equal(f2.custom, 1);

    // Hand-set id kept; garbage replaced.
    const home3 = newHome();
    fs.writeFileSync(path.join(home3, 'config.json'), JSON.stringify({ token: 't'.repeat(43), machineId: 'my-desk-pc' }));
    assert.equal(loadConfig({ env: { TERMPOCKET_HOME: home3 } }).machineId, 'my-desk-pc');
    fs.writeFileSync(path.join(home3, 'config.json'), JSON.stringify({ token: 't'.repeat(43), machineId: 'a b/c' }));
    assert.match(loadConfig({ env: { TERMPOCKET_HOME: home3 } }).machineId, MACHINE_ID_RE);
  });

  test('TERMPOCKET_HOME wins on every platform; macOS defaults to ~/Library/Application Support/TermPocket', () => {
    const home = path.join(tmp, 'explicit');
    for (const platform of ['win32', 'darwin', 'linux']) {
      assert.equal(getConfigDir({ TERMPOCKET_HOME: home }, platform), path.resolve(home));
      assert.equal(getConfigDir({ VSCONTROL_HOME: home }, platform), path.resolve(home));
    }
    assert.equal(getConfigDir({}, 'darwin'), fs.existsSync(path.join(os.homedir(), 'AppData', 'Roaming', 'TermPocket', 'config.json')) ? path.join(os.homedir(), 'AppData', 'Roaming', 'TermPocket') : macConfigDir());
    assert.equal(macConfigDir(), path.join(os.homedir(), 'Library', 'Application Support', 'TermPocket'));
    assert.equal(getConfigDir({ APPDATA: path.join(tmp, 'ad') }, 'darwin'), path.join(tmp, 'ad', 'TermPocket'));
    assert.equal(getConfigDir({ APPDATA: path.join(tmp, 'ad') }, 'win32'), path.join(tmp, 'ad', 'TermPocket'));
  });
});

// ------------------------------------------------------------------------------------------------
// relayClient onState (the source of the managed `relay` lines)
// ------------------------------------------------------------------------------------------------

describe('relay client state reports', () => {
  test('connecting → connected → error (kept while retrying) → connected', async () => {
    const srv = http.createServer();
    const wss = new WebSocketServer({ noServer: true });
    let refuse = false;
    srv.on('upgrade', (req, sock, head) => {
      if (refuse) {
        sock.end('HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n');
        return;
      }
      wss.handleUpgrade(req, sock, head, (ws) => ws.on('message', () => {}));
    });
    await new Promise((r) => srv.listen(0, '127.0.0.1', r));
    const states = [];
    const key = 'k'.repeat(40);
    const client = startRelayClient({ relay: { url: `ws://127.0.0.1:${srv.address().port}`, key }, port: 1, log: quiet, onState: (s, d) => states.push([s, d]) });
    try {
      await waitFor(() => states.some(([s]) => s === 'connected'), 5000, 'connected');
      assert.deepEqual(states.slice(0, 2), [['connecting', null], ['connected', null]]);

      // The relay restarts: refused for a while, then back.
      refuse = true;
      for (const c of wss.clients) c.terminate();
      await waitFor(() => states.length >= 3, 5000, 'error');
      assert.equal(states[2][0], 'error');
      await waitFor(() => states.some(([s, d]) => s === 'error' && /HTTP 503/.test(d)), 6000, '503 error');
      refuse = false;
      await waitFor(() => states.at(-1)[0] === 'connected', 8000, 'reconnected');
      assert.ok(!states.slice(2).some(([s]) => s === 'connecting'), `no flicker back to connecting: ${JSON.stringify(states)}`);
      for (let i = 1; i < states.length; i++) assert.notDeepEqual(states[i], states[i - 1], 'no duplicate reports');
      assert.ok(!JSON.stringify(states).includes(key), 'the key never appears');
    } finally {
      client.dispose();
      for (const c of wss.clients) c.terminate();
      await new Promise((r) => srv.close(r));
    }
    const n = states.length;
    await delay(100);
    assert.equal(states.length, n, 'nothing reported after dispose');
  });
});

// ------------------------------------------------------------------------------------------------
// The agent process in managed mode
// ------------------------------------------------------------------------------------------------

describe('index.js --managed', () => {
  test('ready line, machineId persisted and in the auth result, JSON-only stdout, clean exit on stdin EOF', { timeout: 60_000 }, async () => {
    const home = newHome();
    // A stand-in relay so the relay lines can be checked end to end (accepts the control socket).
    const relaySrv = http.createServer();
    const relayWss = new WebSocketServer({ server: relaySrv });
    relayWss.on('connection', (ws) => ws.on('message', () => {}));
    await new Promise((r) => relaySrv.listen(0, '127.0.0.1', r));
    cleanups.push(() => new Promise((r) => { for (const c of relayWss.clients) c.terminate(); relaySrv.close(() => r()); }));
    fs.writeFileSync(path.join(home, 'relay.json'), JSON.stringify({ url: `ws://127.0.0.1:${relaySrv.address().port}`, key: 'r'.repeat(40) }));

    const a = startManaged(agentEnv(home));
    const ready = await a.next((l) => l.t === 'ready', 'ready');
    assert.equal(ready.version, VERSION);
    assert.equal(ready.host, '127.0.0.1');
    assert.ok(Number.isInteger(ready.port) && ready.port > 0, 'the bound port, not 0');
    assert.match(ready.machineId, MACHINE_ID_RE);
    assert.equal(readConfig(home).machineId, ready.machineId, 'machineId persisted in config.json');

    const pair = await a.next((l) => l.t === 'pair', 'pair');
    assert.equal(pair.url, `http://127.0.0.1:${ready.port}/pair`);
    const page = await fetch(pair.url);
    assert.equal(page.status, 200, 'the pair URL serves the pairing page');
    const connected = await a.next((l) => l.t === 'relay' && l.state === 'connected', 'relay connected');
    // M3: the relay line names the relay (its https origin, never the key); not written by the app.
    assert.equal(connected.url, `http://127.0.0.1:${relaySrv.address().port}`);
    assert.equal(connected.app, undefined);
    assert.ok(!JSON.stringify(a.lines).includes('r'.repeat(40)), 'the relay key never reaches stdout');
    const ts = await a.next((l) => l.t === 'tailscale', 'tailscale', 15_000);
    assert.ok(ts.state === 'off' || ts.state === 'on');

    const auth = await authenticate(ready.port, readConfig(home).token);
    assert.equal(auth.machineId, ready.machineId);
    assert.equal(auth.protocol, PROTOCOL_VERSION);
    assert.equal(auth.protocol, 2);
    assert.ok(Array.isArray(auth.features));

    // stdin EOF: the app went away.
    a.child.stdin.end();
    const { code } = await a.exited;
    assert.equal(code, 0, a.stderr());
    assert.ok(a.raw.length > 0);
    for (const line of a.raw) assert.doesNotThrow(() => JSON.parse(line), `stdout line is not JSON: ${line}`);
    assert.ok(a.lines.every((l) => typeof l.t === 'string'));
    assert.ok(!a.lines.some((l) => l.t === 'fatal'));
    assert.ok(!a.raw.join('\n').includes(readConfig(home).token), 'the token never reaches stdout');
    assert.match(a.stderr(), /shutting down \(stdin closed\)/);

    // Second start: same machineId, relay off once relay.json is gone.
    fs.rmSync(path.join(home, 'relay.json'));
    const b = startManaged(agentEnv(home));
    const ready2 = await b.next((l) => l.t === 'ready', 'ready (2nd)');
    assert.equal(ready2.machineId, ready.machineId);
    assert.deepEqual(await b.next((l) => l.t === 'relay', 'relay (2nd)'), { t: 'relay', state: 'off' });
    b.child.stdin.end();
    assert.equal((await b.exited).code, 0);
  });

  test('pairing: pair.request line, pair.decide on stdin, pair.done, device.connected; no secret on stderr', { timeout: 60_000 }, async () => {
    const home = newHome();
    const a = startManaged(agentEnv(home));
    const ready = await a.next((l) => l.t === 'ready', 'ready');
    const token = readConfig(home).token;

    // This PC asks for a code (the app's Pair dialog).
    const pc = await rawSocket(ready.port);
    assert.equal((await pc.send('auth', { token, client: 'app' })).ok, true);
    const begun = await pc.send('pair.begin', {});
    assert.equal(begun.ok, true, JSON.stringify(begun));
    assert.match(begun.r.code, /^[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}$/);
    assert.equal(begun.r.machineId, ready.machineId);
    const code = begun.r.code;

    // A new device sends the code; the app gets a pair.request line and answers on stdin.
    const phone = await rawSocket(ready.port);
    const answer = phone.send('pair.exchange', { code: code.toLowerCase(), name: 'Test phone', kind: 'phone' });
    const request = await a.next((l) => l.t === 'pair.request', 'pair.request');
    assert.match(request.req, /^r_[A-Za-z0-9_-]{8,40}$/);
    assert.equal(request.name, 'Test phone');
    assert.equal(request.kind, 'phone');
    assert.equal(request.via, 'local');
    assert.ok(request.expires > Date.now());
    await waitFor(() => phone.events.find((e) => e.ev === 'pair.waiting'), 5000, 'pair.waiting');
    // Garbage and unknown requests are ignored.
    a.child.stdin.write('{"t":"pair.decide","req":"nope","allow":true}\n{"t":"pair.decide","req":"r_unknown123","allow":true}\nnot json\n');
    a.child.stdin.write(`${JSON.stringify({ t: 'pair.decide', req: request.req, allow: true })}\n`);
    const res = await answer;
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.match(res.r.token, DEVICE_TOKEN_RE);
    assert.equal(res.r.machineId, ready.machineId);
    assert.equal(res.r.scope, 'full');
    assert.deepEqual(await phone.closed, { code: 1000, reason: 'paired' });
    const doneLine = await a.next((l) => l.t === 'pair.done' && l.req === request.req, 'pair.done');
    assert.deepEqual(doneLine, { t: 'pair.done', req: request.req, result: 'allowed', deviceId: res.r.deviceId });
    // A second answer to the same request changes nothing.
    a.child.stdin.write(`${JSON.stringify({ t: 'pair.decide', req: request.req, allow: false })}\n`);

    // The new device connects with its own token: one device.connected line.
    const auth = await authenticate(ready.port, res.r.token);
    assert.equal(auth.deviceId, res.r.deviceId);
    const seen = await a.next((l) => l.t === 'device.connected', 'device.connected');
    assert.equal(seen.id, res.r.deviceId);
    assert.equal(seen.name, 'Test phone');
    assert.equal(seen.kind, 'phone');
    assert.ok(Number.isFinite(seen.at));
    await authenticate(ready.port, res.r.token);
    await delay(200);
    assert.equal(a.lines.filter((l) => l.t === 'device.connected').length, 1, 'at most once per device per 10 min');

    // A denied request: close 4403, pair.done denied.
    const code2 = (await pc.send('pair.begin', {})).r.code;
    const phone2 = await rawSocket(ready.port);
    const answer2 = phone2.send('pair.exchange', { code: code2, name: 'Other', kind: 'browser' });
    const request2 = await a.next((l) => l.t === 'pair.request' && l.req !== request.req, 'second pair.request');
    a.child.stdin.write(`${JSON.stringify({ t: 'pair.decide', req: request2.req, allow: false })}\n`);
    const res2 = await answer2;
    assert.equal(res2.ok, false);
    assert.equal(res2.code, 'E_DENIED');
    assert.equal((await phone2.closed).code, 4403);
    assert.deepEqual(await a.next((l) => l.t === 'pair.done' && l.req === request2.req, 'pair.done (denied)'), { t: 'pair.done', req: request2.req, result: 'denied' });

    pc.ws.close();
    a.child.stdin.end();
    assert.equal((await a.exited).code, 0, a.stderr());

    // devices.json keeps only the token's hash; no secret reached stdout or stderr.
    const stored = fs.readFileSync(path.join(home, 'devices.json'), 'utf8');
    assert.ok(stored.includes(res.r.deviceId));
    assert.ok(!stored.includes(res.r.token));
    const out = a.raw.join('\n');
    for (const secret of [token, res.r.token, code, code.replace('-', ''), code2, code2.replace('-', '')]) {
      assert.ok(!out.includes(secret), 'no secret on stdout');
      assert.ok(!a.stderr().includes(secret), 'no secret on stderr');
    }
    assert.match(a.stderr(), /pairing request r_[A-Za-z0-9_-]+ \(Test phone\): allowed/);
  });

  test('port in use: a fatal line, then a non-zero exit', { timeout: 30_000 }, async () => {
    const blocker = net.createServer();
    await new Promise((r) => blocker.listen(0, '127.0.0.1', r));
    cleanups.push(() => new Promise((r) => blocker.close(() => r())));
    const port = blocker.address().port;
    const a = startManaged(agentEnv(newHome(), { TERMPOCKET_PORT: String(port) }));
    const { code } = await a.exited;
    assert.notEqual(code, 0);
    const fatal = a.lines.find((l) => l.t === 'fatal');
    assert.ok(fatal, `fatal line expected; stdout: ${a.raw.join('\n')}\nstderr: ${a.stderr()}`);
    assert.equal(fatal.code, 'EADDRINUSE');
    assert.equal(fatal.port, port);
    assert.match(fatal.message, /already in use/);
    assert.ok(!a.lines.some((l) => l.t === 'ready'));
  });

  test('a config.json that is not JSON: fatal line, non-zero exit, the file left alone', { timeout: 30_000 }, async () => {
    const home = newHome();
    fs.writeFileSync(path.join(home, 'config.json'), '{ nope');
    const a = startManaged(agentEnv(home));
    const { code } = await a.exited;
    assert.notEqual(code, 0);
    const fatal = a.lines.find((l) => l.t === 'fatal');
    assert.ok(fatal, a.stderr());
    assert.equal(fatal.code, 'ECONFIG');
    assert.equal(fs.readFileSync(path.join(home, 'config.json'), 'utf8'), '{ nope');
  });

  test('SIGTERM: clean exit', { timeout: 30_000, skip: process.platform === 'win32' && 'Windows has no SIGTERM delivery (the app closes stdin instead)' }, async () => {
    const a = startManaged(agentEnv(newHome()));
    await a.next((l) => l.t === 'ready', 'ready');
    a.child.kill('SIGTERM');
    const { code } = await a.exited;
    assert.equal(code, 0, a.stderr());
    assert.match(a.stderr(), /shutting down \(SIGTERM\)/);
  });

  test('exiting leaves the PTY host running (terminals survive the engine)', { timeout: 90_000 }, async () => {
    const home = newHome();
    const pipe = pipeName();
    // A real detached PTY host on a test-only pipe and config dir (spawned as a plain detached child, so
    // no WMI process is created; the WMI path itself is covered by ptyhost.test.mjs).
    const env = agentEnv(home, { TERMPOCKET_PTYHOST: '', TERMPOCKET_PTYHOST_PIPE: pipe, TERMPOCKET_PTYHOST_SPAWN: 'node' });
    try {
      const a = startManaged(env);
      await a.next((l) => l.t === 'ready', 'ready');
      const info = await waitFor(() => readHostInfo(home), 30_000, 'ptyhost.json');
      assert.equal(info.pipe, pipe);
      assert.notEqual(info.pid, a.child.pid);
      await waitFor(() => /using pty host pid/.test(a.stderr()), 30_000, 'agent connected to the pty host');
      a.child.stdin.end();
      assert.equal((await a.exited).code, 0, a.stderr());
      await delay(300);
      assert.ok(pidAlive(info.pid), 'the PTY host outlives the agent');
      assert.equal(await shutdownPtyHost({ pipe, configDir: home }), true);
      await waitFor(() => !pidAlive(info.pid), 10_000, 'pty host exit');
    } finally {
      // Never leave a detached host behind when an assertion above fails.
      await shutdownPtyHost({ pipe, configDir: home }).catch(() => {});
    }
  });
});
