// The Node PTY host (agent/test/legacy/ptyhost.js, PROTOCOL.md §7.1 "Terminal host pipe v1") and its client
// (legacy/ptyhostClient.js). Since M5 the engine no longer uses them, and since M6b (m5 D3) they are no longer
// shipped: the app's tp-services speaks this pipe only to termpocket-ptyd (which reproduces it). They stay in
// agent/test/legacy/ as the v1 reference (conformance 71/72 and this file keep it honest). The front door's
// side of terminals (crates/tp-door ptyfacade.rs) is tested in its Rust unit tests and the whole stack in
// conformance/70-pty and 73-pty2; the hub's clipboard.info in conformance/16-vscode-hub.
//
// Every test uses its own temp config dir and a unique pipe name, so the user's real terminal host
// (if one runs) is never contacted.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

import { createPtyCore } from './legacy/ptycore.js';
import { startPtyHost, defaultPipeName, hostProof, clientProof } from './legacy/ptyhost.js';
import { connectPtyHost, ensurePtyHost, shutdownPtyHost, readHostInfo, pidAlive, quoteWinArg } from './legacy/ptyhostClient.js';

const quietLog = { info() {}, warn() {}, error() {}, debug() {} };
const TEST_SHELL = process.platform === 'win32' ? 'cmd.exe' : 'sh';
const delay = (ms) => new Promise((r) => setTimeout(r, ms));

let tmp;
let seq = 0;
const pipeName = () =>
  process.platform === 'win32'
    ? `\\\\.\\pipe\\termpocket-ptyhost-test-${process.pid}-${Date.now().toString(36)}-${++seq}`
    : path.join(os.tmpdir(), `termpocket-ptyhost-test-${process.pid}-${++seq}.sock`);
const newHome = () => fs.mkdtempSync(path.join(tmp, 'home-'));

before(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-ptyhost-'));
});
after(async () => {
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

/** The output of one session that a host connection has seen (its `data` events), and every event. */
function watch(t) {
  const events = [];
  t.onEvent((e) => events.push(e));
  return {
    events,
    output: (sid) => events.filter((e) => e.ev === 'data' && e.sid === sid).map((e) => e.d).join(''),
  };
}

/** Splits a word so the shell's output differs from the echoed input: cmd's ^ escape, or '' in sh / bash / zsh. */
const SPLIT = process.platform === 'win32' ? '^' : "''";
const spawnArgs = (extra = {}) => ({ shell: TEST_SHELL, args: [], cwd: tmp, cols: 90, rows: 20, title: 'Long job', env: {}, ...extra });

// ------------------------------------------------------------------------------------------------

describe('pty host', () => {
  test('pipe name is per user and per config dir', () => {
    const a = defaultPipeName('C:\\Users\\u\\AppData\\Roaming\\TermPocket', 'u');
    assert.equal(a, defaultPipeName('c:\\users\\U\\appdata\\roaming\\termpocket', 'U'), 'case-insensitive');
    assert.notEqual(a, defaultPipeName('C:\\Temp\\home', 'u'));
    assert.notEqual(a, defaultPipeName('C:\\Users\\u\\AppData\\Roaming\\TermPocket', 'other'));
    if (process.platform === 'win32') assert.match(a, /^\\\\\.\\pipe\\termpocket-ptyhost-[0-9a-f]{16}$/);
    assert.equal(quoteWinArg('C:\\Program Files\\node.exe'), '"C:\\Program Files\\node.exe"');
    assert.equal(quoteWinArg('\\\\.\\pipe\\x'), '\\\\.\\pipe\\x');
    assert.equal(quoteWinArg('C:\\a b\\'), '"C:\\a b\\\\"');
  });

  test('a client restart: a new connection gets the session with its id, size and scrollback, input still works', async () => {
    const home = newHome();
    const pipe = pipeName();
    const host = await startPtyHost({ pipe, configDir: home, log: quietLog });
    const info = readHostInfo(home);
    assert.equal(info.pipe, pipe);
    assert.equal(info.pid, process.pid);
    assert.match(info.secret, /^[A-Za-z0-9_-]{43}$/);
    try {
      // ---- client #1 (an engine of M4, or tp-services in its fallback mode) ----
      const c1 = await connectPtyHost({ pipe, configDir: home });
      assert.equal(c1.hello.protocol, 1);
      assert.deepEqual(c1.hello.sessions, []);
      const w1 = watch(c1);
      const s = await c1.request('spawn', spawnArgs());
      assert.equal(s.id, 'p1');
      await c1.request('input', { sid: s.id, d: `echo bef${SPLIT}ore restart\r` });
      await waitFor(() => /before restart/.test(w1.output(s.id)), 15_000, 'output before restart');
      await c1.request('meta', { sid: s.id, title: 'Renamed job', mirrorWindowId: 'w1' });
      await c1.request('resize', { sid: s.id, cols: 100, rows: 28 });
      const pid = await waitFor(async () => (await c1.request('list')).sessions[0].pid, 5000, 'the pid');

      // The client goes away: only its connection ends.
      c1.close();
      await waitFor(() => host.status().clients === 0, 5000, 'host notices the client left');
      assert.equal(host.status().sessions, 1, 'the session survived its client');
      // Output produced while no client is connected is kept in the host's scrollback.
      host.core.handle('input', { sid: s.id, d: `echo whi${SPLIT}le away\r` });
      await delay(800);

      // ---- client #2 ----
      const c2 = await connectPtyHost({ pipe, configDir: home });
      const list = c2.hello.sessions;
      assert.equal(list.length, 1);
      assert.deepEqual(
        [list[0].id, list[0].title, list[0].cols, list[0].rows, list[0].pid, list[0].exited, list[0].mirrorWindowId],
        ['p1', 'Renamed job', 100, 28, pid, false, 'w1'],
      );
      assert.equal(c2.hello.nextId, 2);
      const w2 = watch(c2);
      const buf = await c2.request('buffer', { sid: 'p1' });
      assert.match(buf.buffer, /before restart/, 'scrollback from before the restart');
      assert.match(buf.buffer, /while away/, 'output produced while no client was connected');
      await c2.request('input', { sid: 'p1', d: `echo aft${SPLIT}er restart\r` });
      await waitFor(() => /after restart/.test(w2.output('p1')), 15_000, 'output after restart');

      // New sessions never reuse an id.
      const s2 = await c2.request('spawn', spawnArgs({ title: 'second' }));
      assert.equal(s2.id, 'p2');
      await c2.request('input', { sid: 'p2', d: 'exit 4\r' });
      await waitFor(() => w2.events.some((e) => e.ev === 'exit' && e.sid === 'p2' && e.exitCode === 4), 15_000, 'exit event');
      await c2.request('kill', { sid: 'p2' });
      await c2.request('kill', { sid: 'p1' });
      await waitFor(() => w2.events.some((e) => e.ev === 'exit' && e.sid === 'p1'), 5000, 'exit after kill');
      assert.equal(host.status().sessions, 0);
      c2.close();
    } finally {
      await host.close('test done');
    }
    assert.equal(readHostInfo(home), null, 'ptyhost.json removed on shutdown');
  });

  test('pipe authentication: wrong proofs are refused both ways; nothing is sent before auth', async () => {
    const home = newHome();
    const pipe = pipeName();
    const host = await startPtyHost({ pipe, configDir: home, log: quietLog });
    try {
      // A client without the secret gets the challenge only, then is dropped.
      const got = await new Promise((resolve) => {
        const sock = net.connect(pipe);
        let text = '';
        sock.setEncoding('utf8');
        sock.on('data', (d) => {
          text += d;
          if (text.includes('\n') && !sock.sentAuth) {
            sock.sentAuth = true;
            sock.write(`${JSON.stringify({ op: 'auth', proof: 'x'.repeat(43) })}\n`);
            sock.write(`${JSON.stringify({ id: 1, op: 'list' })}\n`);
          }
        });
        sock.on('close', () => resolve(text));
        sock.on('error', () => {});
        sock.write(`${JSON.stringify({ op: 'hello', nonce: crypto.randomBytes(32).toString('base64url') })}\n`);
      });
      const lines = got.trim().split('\n').map((l) => JSON.parse(l));
      assert.equal(lines.length, 1, 'only the challenge was answered');
      assert.equal(lines[0].t, 'hello');
      assert.ok(!('sessions' in lines[0]));

      // A request before hello: dropped at once.
      const early = await new Promise((resolve) => {
        const sock = net.connect(pipe);
        let text = '';
        sock.on('data', (d) => (text += d));
        sock.on('close', () => resolve(text));
        sock.on('error', () => {});
        sock.write(`${JSON.stringify({ id: 1, op: 'list' })}\n`);
      });
      assert.equal(early, '');

      // With a wrong secret in ptyhost.json the client refuses the host (EAUTH) — never sends its proof.
      const home2 = newHome();
      fs.writeFileSync(path.join(home2, 'ptyhost.json'), JSON.stringify({ pipe, secret: 'wrong-secret', pid: process.pid }));
      await assert.rejects(connectPtyHost({ pipe, configDir: home2 }), (err) => err.code === 'EAUTH');
      await assert.rejects(ensurePtyHost({ pipe, configDir: home2, autoSpawn: true, startTimeoutMs: 2000 }), (err) => err.code === 'EAUTH');

      // The real secret works.
      const t = await connectPtyHost({ pipe, configDir: home });
      assert.equal(t.kind, 'host');
      assert.deepEqual(t.hello.sessions, []);
      assert.equal((await t.request('status')).clients, 1);
      t.close();
    } finally {
      await host.close();
    }
  });

  test('an impostor on the pipe cannot get the client to authenticate', async () => {
    const home = newHome();
    const pipe = pipeName();
    fs.writeFileSync(path.join(home, 'ptyhost.json'), JSON.stringify({ pipe, secret: 'the-real-secret', pid: process.pid }));
    const received = [];
    const srv = net.createServer((sock) => {
      sock.setEncoding('utf8');
      sock.on('data', (d) => {
        received.push(d);
        const msg = JSON.parse(d.split('\n')[0]);
        if (msg.op === 'hello') sock.write(`${JSON.stringify({ t: 'hello', nonce: crypto.randomBytes(32).toString('base64url'), proof: 'forged' })}\n`);
      });
      sock.on('error', () => {});
    });
    await new Promise((r) => srv.listen(pipe, r));
    try {
      await assert.rejects(connectPtyHost({ pipe, configDir: home }), (err) => err.code === 'EAUTH');
      await delay(50);
      assert.equal(received.join('').split('\n').filter(Boolean).length, 1, 'only the hello was sent');
      assert.ok(!received.join('').includes('auth'));
    } finally {
      await new Promise((r) => srv.close(r));
    }
    // Proof helpers are direction-specific.
    assert.notEqual(hostProof('s', 'a', 'b'), clientProof('s', 'a', 'b'));
  });

  test('idle exit only without sessions AND without an agent', async () => {
    const home = newHome();
    const pipe = pipeName();
    let exited = null;
    let onData;
    const fakeSpawn = () => ({ pid: 77, onData: (cb) => (onData = cb), onExit: () => {}, write() {}, resize() {}, kill() {} });
    const host = await startPtyHost({ pipe, configDir: home, log: quietLog, idleMs: 300, spawn: fakeSpawn, onExit: (r) => (exited = r) });
    const t = await connectPtyHost({ pipe, configDir: home });
    await t.request('spawn', { shell: 'x', cwd: tmp });
    t.close();
    await delay(800);
    assert.equal(exited, null, 'a session keeps the host alive');
    onData('hello');
    const t2 = await connectPtyHost({ pipe, configDir: home });
    assert.equal(t2.hello.sessions.length, 1);
    const b = await t2.request('buffer', { sid: 'p1' });
    assert.equal(b.buffer, 'hello');
    await t2.request('kill', { sid: 'p1' });
    await delay(800);
    assert.equal(exited, null, 'a connected agent keeps the host alive');
    t2.close();
    await waitFor(() => exited, 3000, 'idle exit');
    assert.equal(exited, 'idle');
    assert.equal(readHostInfo(home), null);
    await host.close();
  });

  test('a host never takes over the ptyhost.json of another live host (different pipe)', async () => {
    const home = newHome();
    const pipe1 = pipeName();
    const fakeSpawn = () => ({ pid: 5, onData() {}, onExit() {}, write() {}, resize() {}, kill() {} });
    const host1 = await startPtyHost({ pipe: pipe1, configDir: home, log: quietLog, spawn: fakeSpawn });
    try {
      // Pretend host1 is another process (the guard ignores its own pid, as tests run hosts in-process).
      const info = readHostInfo(home);
      const file = path.join(home, 'ptyhost.json');
      fs.writeFileSync(file, JSON.stringify({ ...info, pid: process.ppid }));
      await assert.rejects(startPtyHost({ pipe: pipeName(), configDir: home, log: quietLog, spawn: fakeSpawn }), (err) => err.code === 'EOWNED');
      assert.equal(readHostInfo(home).secret, info.secret, 'the live host keeps its info file');
      // A stale file (its pid is gone) may be replaced.
      fs.writeFileSync(file, JSON.stringify({ ...info, pid: 2147483646 }));
      const host2 = await startPtyHost({ pipe: pipeName(), configDir: home, log: quietLog, spawn: fakeSpawn });
      assert.notEqual(readHostInfo(home).secret, info.secret);
      await host2.close();
    } finally {
      await host1.close();
    }
  });

  test('an unauthenticated connection cannot make the host buffer much', async () => {
    const home = newHome();
    const pipe = pipeName();
    const host = await startPtyHost({ pipe, configDir: home, log: quietLog, spawn: () => ({ pid: 1, onData() {}, onExit() {}, write() {}, resize() {}, kill() {} }) });
    try {
      const sock = net.connect(pipe);
      await new Promise((r) => sock.once('connect', r));
      const closed = new Promise((r) => sock.once('close', r));
      sock.on('error', () => {});
      sock.write('x'.repeat(64 * 1024));
      await Promise.race([closed, delay(3000).then(() => assert.fail('connection not closed'))]);
    } finally {
      await host.close();
    }
  });

  test('old exited sessions are pruned (event "removed"); exited sessions do not keep the host alive', async () => {
    const procs = [];
    const fakeSpawn = () => {
      const p = { pid: 9, cbs: {}, onData: (cb) => (p.cbs.data = cb), onExit: (cb) => (p.cbs.exit = cb), write() {}, resize() {}, kill() {} };
      procs.push(p);
      return p;
    };
    const core = createPtyCore({ spawn: fakeSpawn, log: quietLog, maxExited: 2 });
    const events = [];
    core.subscribe((e) => events.push(e));
    for (let i = 0; i < 4; i++) core.handle('spawn', { shell: 'x', cwd: tmp });
    procs[0].cbs.exit({ exitCode: 0 });
    procs[1].cbs.exit({ exitCode: 0 });
    assert.equal(core.size, 4);
    procs[2].cbs.exit({ exitCode: 0 });
    assert.deepEqual(events.filter((e) => e.ev === 'removed'), [{ ev: 'removed', sid: 'p1' }]);
    assert.deepEqual(core.handle('list').sessions.map((s) => s.id), ['p2', 'p3', 'p4']);
    assert.equal(core.liveCount, 1);
    core.dispose();

    // A real host: pruned sessions are announced to its clients, and only exited sessions do not keep it alive.
    const home = newHome();
    const pipe = pipeName();
    const hprocs = [];
    const hostSpawn = () => {
      const p = { pid: 10, cbs: {}, onData: (cb) => (p.cbs.data = cb), onExit: (cb) => (p.cbs.exit = cb), write() {}, resize() {}, kill() {} };
      hprocs.push(p);
      return p;
    };
    let exited = null;
    const host = await startPtyHost({ pipe, configDir: home, log: quietLog, spawn: hostSpawn, idleMs: 300, onExit: (r) => (exited = r) });
    try {
      const c = await connectPtyHost({ pipe, configDir: home });
      const w = watch(c);
      for (let i = 0; i < 34; i++) await c.request('spawn', spawnArgs());
      for (let i = 0; i < 33; i++) hprocs[i].cbs.exit({ exitCode: 0 });
      await waitFor(() => w.events.some((e) => e.ev === 'removed' && e.sid === 'p1'), 5000, 'the oldest exited session pruned');
      assert.equal((await c.request('list')).sessions.length, 33, 'at most 32 exited sessions are kept');
      hprocs[33].cbs.exit({ exitCode: 0 });
      c.close();
      // Only exited sessions left and no agent: the host exits after idleMs.
      await waitFor(() => exited, 5000, 'idle exit with only exited sessions');
    } finally {
      await host.close();
    }
  });

  test('host core: data/exit/pid/meta events; numbering starts at firstId', () => {
    const procs = [];
    const fakeSpawn = () => {
      const p = { pid: 0, cbs: {}, onData: (cb) => (p.cbs.data = cb), onExit: (cb) => (p.cbs.exit = cb), write() {}, resize() {}, kill() {} };
      procs.push(p);
      return p;
    };
    const core = createPtyCore({ spawn: fakeSpawn, firstId: 7, log: quietLog });
    const events = [];
    core.subscribe((e) => events.push(e));
    const m = core.handle('spawn', { shell: 'x', cwd: tmp, mirrorWindowId: 'w1' });
    assert.equal(m.id, 'p7');
    assert.equal(m.mirrorWindowId, 'w1');
    procs[0].pid = 1234;
    procs[0].cbs.data('abc');
    assert.deepEqual(events.slice(0, 2), [{ ev: 'pid', sid: 'p7', pid: 1234 }, { ev: 'data', sid: 'p7', d: 'abc' }]);
    core.handle('meta', { sid: 'p7', title: 'T', mirrorWindowId: null });
    assert.equal(events.at(-1).session.title, 'T');
    assert.equal(events.at(-1).session.mirrorWindowId, null);
    procs[0].cbs.exit({ exitCode: 2 });
    assert.deepEqual(events.at(-1), { ev: 'exit', sid: 'p7', exitCode: 2 });
    assert.throws(() => core.handle('input', { sid: 'p7', d: 'x' }), /exited/);
    assert.throws(() => core.handle('nope', {}), /unknown op/);
    assert.equal(core.handle('list').nextId, 8);
    core.dispose();
  });

  test('a real detached host process: spawned on demand, survives its client, shut down on request', { timeout: 90_000 }, async () => {
    const home = newHome();
    const pipe = pipeName();
    const method = process.env.TERMPOCKET_TEST_PTYHOST_SPAWN || (process.platform === 'win32' ? 'wmi' : 'node');
    const lines = [];
    const log = { info: (m) => lines.push(m), warn: (m) => lines.push(m), error: (m) => lines.push(m), debug() {} };
    try {
      const c1 = await ensurePtyHost({ pipe, configDir: home, spawnMethod: method, startTimeoutMs: 30_000, idleMs: 60_000, log });
      const pid = c1.hello.pid;
      assert.notEqual(pid, process.pid, 'a separate process');
      assert.ok(pidAlive(pid));
      assert.equal(readHostInfo(home)?.pid, pid);
      // Windows: created by the WMI service, outside the caller's job object (Stop-ScheduledTask ends the job).
      if (method === 'wmi') assert.ok(lines.some((l) => /via WMI/.test(l)), lines.join('\n'));
      const s = await c1.request('spawn', spawnArgs());
      await c1.request('input', { sid: s.id, d: `echo sur${SPLIT}vivor\r` });
      await delay(1500);
      c1.close();

      const c2 = await ensurePtyHost({ pipe, configDir: home, autoSpawn: false });
      assert.equal(c2.hello.pid, pid, 'same host process');
      assert.match((await c2.request('buffer', { sid: s.id })).buffer, /survivor/);
      c2.close();

      assert.equal(await shutdownPtyHost({ pipe, configDir: home }), true);
      await waitFor(() => !pidAlive(pid), 10_000, 'host exit');
      assert.equal(await shutdownPtyHost({ pipe, configDir: home }), false, 'nothing left to shut down');
    } finally {
      // Never leave a detached host (and its shell) behind when an assertion above fails.
      await shutdownPtyHost({ pipe, configDir: home }).catch(() => {});
    }
  });

  test('no host and no spawning: ensurePtyHost fails with ENOHOST at once', async () => {
    const home = newHome();
    await assert.rejects(ensurePtyHost({ pipe: pipeName(), configDir: home, autoSpawn: false, startTimeoutMs: 300 }), (err) => err.code === 'ENOHOST');
  });
});
