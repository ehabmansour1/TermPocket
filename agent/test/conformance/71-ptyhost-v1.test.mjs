// Pipe v1 conformance (PROTOCOL.md §7.1; m5 §3.1, §11.3) against both terminal hosts:
//   node: `node agent/test/legacy/ptyhost.js --pipe P --home H`                    (the reference)
//   ptyd: `$TERMPOCKET_TEST_PTYD_BIN --pipe P --home H --data D --v1-info H/ptyhost.json --no-adopt --no-legacy --test`
// Both run the same black-box assertions; then a scripted exchange recorded from both must be byte-identical
// after masking (§11.3-6). The ptyd parts are skipped unless TERMPOCKET_TEST_PTYD_BIN is set.
//
// Every host is a child process with its own temp home/data and a unique pipe; nothing here touches the
// user's real config, data, or live terminal host (see ptylib.mjs).

import { describe, test, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';

import { hostProof, clientProof, defaultPipeName } from '../legacy/ptyhost.js';
import { connectPtyHost, ensurePtyHost } from '../legacy/ptyhostClient.js';
import {
  IS_WIN,
  PTYD_BIN,
  SKIP_PTYD,
  TEST_SHELL,
  NODE_HOST_ENTRY,
  RawClient,
  startNodeHost,
  startPtyd,
  runToExit,
  newDir,
  pipeName,
  cleanup,
  closesWithin,
  delay,
  waitFor,
  echoLine,
  nodeProgram,
} from './ptylib.mjs';

after(cleanup);

const nonce = () => crypto.randomBytes(32).toString('base64url');
const META1_KEYS = ['id', 'title', 'shell', 'cwd', 'cols', 'rows', 'pid', 'createdAt', 'exited', 'exitCode', 'mirrorWindowId'];
const READY_KEYS = ['t', 'pid', 'version', 'protocol', 'startedAt', 'sessions', 'nextId'];
const STATUS_KEYS = ['pid', 'startedAt', 'version', 'protocol', 'sessions', 'live', 'clients'];
const SHELL_TITLE = IS_WIN ? 'Command Prompt' : 'sh';

/** The two implementations. `start(opts)` → HostProc; opts: {home, data, pipe, args}. */
const HOSTS = [
  {
    kind: 'node',
    skip: false,
    start: ({ home, pipe, args } = {}) => startNodeHost({ home, pipe, args }),
    /** The command line of a second host for the exit-code checks. */
    argv: ({ home, pipe, args = [] }) => [process.execPath, [NODE_HOST_ENTRY, '--pipe', pipe, '--home', home, ...args]],
  },
  {
    kind: 'ptyd',
    skip: SKIP_PTYD,
    start: ({ home, data, pipe, args } = {}) => startPtyd({ home, data, pipe, args, v1Info: true }),
    argv: ({ home, data, pipe, args = [] }) => [
      PTYD_BIN,
      ['--pipe', pipe, '--home', home, '--data', data, '--v1-info', path.join(home, 'ptyhost.json'), '--no-adopt', '--no-legacy', '--test', ...args],
    ],
  },
];

/** v1 credentials from `<home>/ptyhost.json` (what every v1 client reads). */
function v1creds(host) {
  const i = host.v1Info();
  assert.ok(i, 'ptyhost.json written');
  return { pipe: i.pipe, secret: i.secret };
}

async function v1client(host) {
  const { pipe, secret } = v1creds(host);
  const c = await RawClient.open(pipe);
  await c.handshake(secret);
  return c;
}

const spawnArgs = (cwd, extra = {}) => ({ shell: TEST_SHELL, args: [], cwd, cols: 90, rows: 20, title: 'Conformance', ...extra });

/** Send raw text on a fresh connection; resolve with everything received when the host closes it. */
function rawExchange(pipe, steps, timeoutMs = 10_000) {
  return new Promise((resolve, reject) => {
    const sock = net.connect(pipe);
    let text = '';
    const timer = setTimeout(() => {
      sock.destroy();
      reject(new Error('the host did not close the connection'));
    }, timeoutMs);
    sock.setEncoding('utf8');
    sock.on('data', (d) => {
      text += d;
      steps.onData?.(sock, text);
    });
    sock.on('error', () => {});
    sock.on('close', () => {
      clearTimeout(timer);
      resolve(text);
    });
    sock.once('connect', () => steps.onConnect(sock));
  });
}

for (const H of HOSTS) {
  describe(`pipe v1 conformance: ${H.kind} host`, { skip: H.skip }, () => {
    test('handshake: hello keys and proof, ready keys, Meta1 key order', async () => {
      const host = await H.start();
      const { pipe, secret } = v1creds(host);
      const c = await RawClient.open(pipe);
      const cn = nonce();
      c.send({ op: 'hello', nonce: cn });
      const hello = await c.next((m) => m?.t === 'hello');
      assert.deepEqual(Object.keys(hello), ['t', 'nonce', 'proof', 'pid', 'protocol']);
      assert.equal(hello.protocol, 1);
      assert.equal(hello.pid, host.pid);
      assert.match(hello.nonce, /^[A-Za-z0-9_-]{43}$/);
      assert.equal(hello.proof, hostProof(secret, cn, hello.nonce));
      c.send({ op: 'auth', proof: clientProof(secret, cn, hello.nonce) });
      const ready = await c.next((m) => m?.t === 'ready');
      assert.deepEqual(Object.keys(ready), READY_KEYS);
      assert.equal(ready.protocol, 1);
      assert.equal(ready.pid, host.pid);
      assert.deepEqual(ready.sessions, []);
      assert.equal(typeof ready.startedAt, 'number');
      // `want:2` on the Node host (and any v1-only host) still answers protocol 1.
      if (H.kind === 'node') {
        const c2 = await RawClient.open(pipe);
        await c2.handshake(secret, { want: 2 });
        assert.equal(c2.hello.protocol, 1);
        assert.ok(!('host' in c2.ready));
        c2.close();
      }
      c.close();
    });

    test('handshake: wrong proof, early request, bad nonce, malformed line, oversize pre-auth, auth deadline', async () => {
      const host = await H.start();
      const { pipe, secret } = v1creds(host);
      // A wrong client proof: only the hello line is answered, then the connection is closed.
      const wrong = await rawExchange(pipe, {
        onConnect: (s) => s.write(`${JSON.stringify({ op: 'hello', nonce: nonce() })}\n`),
        onData: (s, text) => {
          if (text.includes('\n') && !s.sentAuth) {
            s.sentAuth = true;
            s.write(`${JSON.stringify({ op: 'auth', proof: 'x'.repeat(43) })}\n${JSON.stringify({ id: 1, op: 'list' })}\n`);
          }
        },
      });
      const lines = wrong.trim().split('\n').map((l) => JSON.parse(l));
      assert.equal(lines.length, 1, 'only the challenge was answered');
      assert.equal(lines[0].t, 'hello');
      // A request before hello: closed, nothing sent.
      assert.equal(await rawExchange(pipe, { onConnect: (s) => s.write(`${JSON.stringify({ id: 1, op: 'list' })}\n`) }), '');
      // A nonce that does not match /^[A-Za-z0-9_-]{22,128}$/: closed.
      assert.equal(await rawExchange(pipe, { onConnect: (s) => s.write(`${JSON.stringify({ op: 'hello', nonce: 'short' })}\n`) }), '');
      // A malformed line before auth, and a non-object: closed.
      assert.equal(await rawExchange(pipe, { onConnect: (s) => s.write('{nope\n') }), '');
      assert.equal(await rawExchange(pipe, { onConnect: (s) => s.write('42\n') }), '');
      // 64 KiB without a newline before auth: closed.
      assert.equal(await rawExchange(pipe, { onConnect: (s) => s.write('x'.repeat(64 * 1024)) }), '');
      // A malformed line after auth: closed.
      const c = await RawClient.open(pipe);
      await c.handshake(secret);
      c.sendRaw('{"id":1,"op":\n');
      assert.ok(await closesWithin(c, 5000), 'not closed after a malformed line');
      // Blank lines and a trailing \r are tolerated.
      const c2 = await RawClient.open(pipe);
      await c2.handshake(secret);
      c2.sendRaw(`\r\n   \n${JSON.stringify({ id: 'x-1', op: 'list' })}\r\n`);
      const res = await c2.next((m) => m?.t === 'res');
      assert.deepEqual(res, { t: 'res', id: 'x-1', ok: true, r: { sessions: [], nextId: 1 } });
      // Any JSON id is echoed verbatim; no id (or null) → no reply.
      c2.send({ op: 'list', id: null });
      c2.send({ op: 'list' });
      c2.send({ op: 'list', id: { a: [1] } });
      const res2 = await c2.next((m) => m?.t === 'res' && typeof m.id === 'object');
      assert.deepEqual(res2.id, { a: [1] });
      assert.equal(c2.msgs.filter((m) => m?.t === 'res').length, 2);
      c2.close();
      // No auth within 5 s: closed.
      const t0 = Date.now();
      const silent = await rawExchange(pipe, { onConnect: (s) => s.write(`${JSON.stringify({ op: 'hello', nonce: nonce() })}\n`) }, 15_000);
      const took = Date.now() - t0;
      assert.equal(silent.trim().split('\n').length, 1);
      assert.ok(took >= 4500 && took < 12_000, `closed after ${took} ms`);
    });

    test('an impostor on the pipe gets EAUTH from ptyhostClient, and the client sent only hello', async () => {
      const host = await H.start();
      const { secret } = v1creds(host);
      const home2 = newDir('home');
      const fake = pipeName('ptyhost');
      fs.writeFileSync(path.join(home2, 'ptyhost.json'), JSON.stringify({ pid: host.pid, pipe: fake, secret }));
      const received = [];
      const srv = net.createServer((sock) => {
        sock.setEncoding('utf8');
        sock.on('error', () => {});
        sock.on('data', (d) => {
          received.push(d);
          sock.write(`${JSON.stringify({ t: 'hello', nonce: nonce(), proof: 'forged', pid: host.pid, protocol: 1 })}\n`);
        });
      });
      await new Promise((r) => srv.listen(fake, r));
      try {
        await assert.rejects(connectPtyHost({ pipe: fake, configDir: home2 }), (err) => err.code === 'EAUTH');
        await delay(100);
        const sent = received.join('').split('\n').filter(Boolean).map((l) => JSON.parse(l));
        assert.equal(sent.length, 1);
        assert.equal(sent[0].op, 'hello');
      } finally {
        await new Promise((r) => srv.close(r));
      }
    });

    test('ready honours --first-id 7; Meta1 keys in order', async () => {
      const host = await H.start({ args: ['--first-id', '7'] });
      const c = await v1client(host);
      assert.equal(c.ready.nextId, 7);
      const cwd = newDir('cwd');
      const s = await c.request('spawn', spawnArgs(cwd));
      assert.equal(s.id, 'p7');
      assert.deepEqual(Object.keys(s), META1_KEYS);
      assert.equal(s.cwd, cwd);
      assert.equal(s.shell, TEST_SHELL);
      assert.equal(s.exited, false);
      assert.equal(s.exitCode, null);
      const c2 = await v1client(host);
      assert.equal(c2.ready.nextId, 8);
      assert.equal(c2.ready.sessions.length, 1);
      assert.deepEqual(Object.keys(c2.ready.sessions[0]), META1_KEYS);
      await c.request('kill', { sid: 'p7' });
      c.close();
      c2.close();
    });

    test('ops: I1, echo, resize/meta events, kill → exit, status', async () => {
      const host = await H.start();
      const c = await v1client(host);
      const cwd = newDir('cwd');
      const s = await c.request('spawn', spawnArgs(cwd));
      // (I1) the spawn reply precedes every event of the new sid.
      await c.waitEvent('data', s.id);
      const resAt = c.msgs.findIndex((m) => m?.t === 'res' && m.r?.id === s.id);
      const firstEvt = c.msgs.findIndex((m) => m?.t === 'evt' && m.sid === s.id);
      assert.ok(resAt >= 0 && firstEvt > resAt, `reply at ${resAt}, first event at ${firstEvt}`);
      // Echo through input (with and without an id).
      assert.equal(await c.request('input', { sid: s.id, d: echoLine('hello71') }), true);
      await c.waitOutput(s.id, /hello71/);
      c.notify('input', { sid: s.id, d: echoLine('quiet71') });
      await c.waitOutput(s.id, /quiet71/);
      // resize to the same size → no meta; a new size → meta.
      const metas = () => c.events('meta', s.id).length;
      const m0 = metas();
      assert.equal(await c.request('resize', { sid: s.id, cols: 90, rows: 20 }), true);
      await c.request('status');
      assert.equal(metas(), m0, 'no meta for the same size');
      await c.request('resize', { sid: s.id, cols: 100, rows: 28 });
      const ev = c.events('meta', s.id).at(-1);
      assert.equal(metas(), m0 + 1);
      assert.deepEqual([ev.session.cols, ev.session.rows], [100, 28]);
      assert.deepEqual(Object.keys(ev.session), META1_KEYS);
      // The meta op always emits, even without a change.
      await c.request('meta', { sid: s.id });
      assert.equal(metas(), m0 + 2);
      // status
      const st = await c.request('status');
      assert.deepEqual(Object.keys(st).slice(0, 7), STATUS_KEYS);
      assert.equal(st.pid, host.pid);
      assert.equal(st.protocol, 1);
      assert.equal(st.sessions, 1);
      assert.equal(st.live, 1);
      assert.equal(st.clients, 1);
      // kill → exit; the session is gone from list.
      assert.equal(await c.request('kill', { sid: s.id }), true);
      await c.waitEvent('exit', s.id);
      assert.deepEqual((await c.request('list')).sessions, []);
      c.close();
    });

    test('I2: buffer holds exactly the data events received before its reply', async () => {
      const host = await H.start();
      const c = await v1client(host);
      const cwd = newDir('cwd');
      const s = await c.request('spawn', { ...spawnArgs(cwd), ...nodeProgram("let i=0;setInterval(()=>process.stdout.write(String(i++)+' '),5)") });
      await waitFor(() => c.output(s.id).length > 50, 15_000, 'counter output');
      for (let round = 0; round < 5; round++) {
        const id = `i2-${round}`;
        c.send({ id, op: 'buffer', sid: s.id });
        const res = await c.next((m) => m?.t === 'res' && m.id === id);
        const at = c.msgs.indexOf(res);
        const before = c.msgs.slice(0, at).filter((m) => m?.t === 'evt' && m.ev === 'data' && m.sid === s.id).map((m) => m.d).join('');
        assert.equal(res.r.buffer, before, `round ${round}`);
        assert.deepEqual(Object.keys(res.r), ['session', 'buffer']);
        await delay(60);
      }
      await c.request('kill', { sid: s.id });
      c.close();
    });

    test('error strings, clampInt coercions, title and mirror rules', async () => {
      const host = await H.start();
      const c = await v1client(host);
      const cwd = newDir('cwd');
      for (const op of ['input', 'resize', 'kill', 'buffer', 'meta']) {
        await assert.rejects(c.request(op, { sid: 'p999', d: 'x', cols: 10, rows: 10 }), { message: 'no such session: p999' });
      }
      await assert.rejects(c.request('nope'), { message: 'unknown op: nope' });
      if (IS_WIN) {
        const missing = path.join(cwd, 'definitely-missing-shell.exe');
        await assert.rejects(c.request('spawn', spawnArgs(cwd, { shell: missing })), (err) => err.message.startsWith(`failed to start ${missing}: `));
      }
      // Defaults: cols/rows that are not numbers → 120×30; a blank title → the shell's title.
      const s = await c.request('spawn', spawnArgs(cwd, { cols: 'abc', rows: undefined, title: '   ' }));
      assert.deepEqual([s.cols, s.rows, s.title], [120, 30, SHELL_TITLE]);
      await assert.rejects(c.request('input', { sid: s.id, d: 5 }), { message: 'd must be a string' });
      await assert.rejects(c.request('input', { sid: s.id, d: 'a'.repeat(1_048_577) }), { message: 'input too large' });
      await assert.rejects(c.request('input', { sid: s.id, d: '\u{1F600}'.repeat(524_289) }), { message: 'input too large' }, 'UTF-16 units');
      await assert.rejects(c.request('resize', { sid: s.id, cols: 'x', rows: 10 }), { message: 'cols and rows must be numbers' });
      await assert.rejects(c.request('resize', { sid: s.id, cols: 'Infinity', rows: 10 }), { message: 'cols and rows must be numbers' });
      await assert.rejects(c.request('resize', { sid: s.id, cols: {}, rows: 10 }), { message: 'cols and rows must be numbers' });
      // clampInt with JS Number() semantics.
      const cases = [
        [{ cols: '100.7', rows: '1e2' }, [100, 100]],
        [{ cols: null, rows: true }, [2, 1]],
        [{ cols: [50], rows: ' 40 ' }, [50, 40]],
        [{ cols: 5000, rows: -3 }, [1000, 1]],
        [{ cols: 80.9, rows: '24' }, [80, 24]],
        [{ cols: '0x40', rows: '' }, [64, 1]],
        [{ cols: false, rows: 501 }, [2, 500]],
      ];
      for (const [args, want] of cases) {
        await c.request('resize', { sid: s.id, ...args });
        const m = (await c.request('list')).sessions.find((x) => x.id === s.id);
        assert.deepEqual([m.cols, m.rows], want, JSON.stringify(args));
      }
      // Titles: trimmed, ≤ 200 UTF-16 units; blank keeps the old one. Mirror: string ≤ 200, null clears, others ignored.
      await c.request('meta', { sid: s.id, title: '  Long job  ', mirrorWindowId: 'w'.repeat(300) });
      let m = (await c.request('list')).sessions[0];
      assert.equal(m.title, 'Long job');
      assert.equal(m.mirrorWindowId, 'w'.repeat(200));
      await c.request('meta', { sid: s.id, title: '   ', mirrorWindowId: 5 });
      m = (await c.request('list')).sessions[0];
      assert.equal(m.title, 'Long job');
      assert.equal(m.mirrorWindowId, 'w'.repeat(200));
      await c.request('meta', { sid: s.id, title: 't'.repeat(250), mirrorWindowId: null });
      m = (await c.request('list')).sessions[0];
      assert.equal(m.title, 't'.repeat(200));
      assert.equal(m.mirrorWindowId, null);
      const t2 = await c.request('spawn', spawnArgs(cwd, { title: 'x'.repeat(300), mirrorWindowId: 'win-1' }));
      assert.equal(t2.title.length, 200);
      assert.equal(t2.mirrorWindowId, 'win-1');
      // Input on an exited session.
      await c.request('input', { sid: t2.id, d: 'exit\r' });
      await c.waitEvent('exit', t2.id);
      await assert.rejects(c.request('input', { sid: t2.id, d: 'x' }), { message: 'session has exited' });
      await c.request('kill', { sid: s.id });
      c.close();
    });

    test('34 short-lived sessions: 32 kept, the oldest removed, exit before removed', { timeout: 180_000 }, async () => {
      const host = await H.start();
      const c = await v1client(host);
      const cwd = newDir('cwd');
      const ids = [];
      for (let i = 0; i < 34; i++) {
        const s = await c.request('spawn', { ...spawnArgs(cwd), ...nodeProgram('') });
        ids.push(s.id);
        await c.waitEvent('exit', s.id, () => true, 20_000);
      }
      await waitFor(() => c.events('removed').length >= 2, 20_000, 'two removed events');
      await delay(500);
      const removed = c.events('removed').map((e) => e.sid);
      assert.deepEqual(removed, ids.slice(0, 2));
      for (const sid of removed) {
        const exitAt = c.msgs.findIndex((m) => m?.t === 'evt' && m.ev === 'exit' && m.sid === sid);
        const removedAt = c.msgs.findIndex((m) => m?.t === 'evt' && m.ev === 'removed' && m.sid === sid);
        assert.ok(exitAt >= 0 && exitAt < removedAt, `${sid}: exit before removed`);
      }
      const list = (await c.request('list')).sessions;
      assert.equal(list.length, 32);
      assert.deepEqual(list.map((s) => s.id).sort(), ids.slice(2).sort());
      assert.ok(list.every((s) => s.exited));
      c.close();
    });

    test('process: a second host on the pipe → 3, EOWNED → 4, idle exit, shutdown', { timeout: 120_000 }, async () => {
      const home = newDir('home');
      const data = newDir('data');
      const pipe = pipeName(H.kind === 'node' ? 'ptyhost' : 'ptyd');
      const host = await H.start({ home, data, pipe });
      // The same pipe → 3.
      const [f1, a1] = H.argv({ home: newDir('home'), data: newDir('data'), pipe });
      assert.equal(await runToExit(f1, a1), 3, 'pipe in use');
      if (H.kind === 'ptyd') {
        // The same --data and version (lock held) → 3, before touching anything.
        const [f2, a2] = H.argv({ home: newDir('home'), data, pipe: pipeName('ptyd') });
        assert.equal(await runToExit(f2, a2), 3, 'instance lock');
      }
      // ptyhost.json of a live host on another pipe → EOWNED → 4.
      const [f3, a3] = H.argv({ home, data: newDir('data'), pipe: pipeName(H.kind === 'node' ? 'ptyhost' : 'ptyd') });
      assert.equal(await runToExit(f3, a3), 4, 'EOWNED');
      assert.equal(host.v1Info().pid, host.pid, 'the live host keeps its info file');
      // shutdown → true, then gone, info file removed.
      const c = await v1client(host);
      assert.equal(await c.request('shutdown'), true);
      assert.equal(await host.waitExit(), 0);
      assert.equal(host.v1Info(), null, 'ptyhost.json removed');
      if (H.kind === 'ptyd') assert.equal(host.ptydInfo(), null, 'ptyd info file removed');
      // --idle-ms 300 → exits on its own, info file removed.
      const idle = await H.start({ args: ['--idle-ms', '300'] });
      assert.equal(await idle.waitExit(15_000), 0);
      assert.equal(idle.v1Info(), null);
    });

    test('ptyhostClient (the M4 engine client) works against the host', async () => {
      const host = await H.start();
      const t = await ensurePtyHost({ pipe: host.pipe, configDir: host.home, autoSpawn: false });
      assert.equal(t.hello.protocol, 1);
      const out = [];
      t.onEvent((e) => out.push(e));
      const s = await t.request('spawn', spawnArgs(newDir('cwd')));
      await t.request('input', { sid: s.id, d: echoLine('compat71') });
      await waitFor(() => /compat71/.test(out.filter((e) => e.ev === 'data' && e.sid === s.id).map((e) => e.d).join('')), 20_000, 'echo');
      assert.match((await t.request('buffer', { sid: s.id })).buffer, /compat71/);
      t.close();
      const t2 = await connectPtyHost({ pipe: host.pipe, configDir: host.home });
      assert.deepEqual(t2.hello.sessions.map((x) => x.id), [s.id]);
      await t2.request('kill', { sid: s.id });
      t2.close();
    });
  });
}

// ------------------------------------------------------------------------------------------------
// Bytes: the same scripted exchange from both hosts, byte-identical after masking (§11.3-6)
// ------------------------------------------------------------------------------------------------

const MASKED = new Set(['pid', 'nonce', 'proof', 'secret', 'startedAt', 'createdAt']);

function mask(v, key) {
  if (MASKED.has(key) && v !== null) return `<${key}>`;
  if (key === 'buffer' || key === 'd') return '<output>';
  if (Array.isArray(v)) return v.map((x) => mask(x, null));
  if (v && typeof v === 'object') return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, mask(x, k)]));
  return v;
}

/** The scripted exchange; returns the masked JSON lines (data events carry only output and are dropped). */
async function scripted(host, cwd) {
  const { pipe, secret } = v1creds(host);
  const c = await RawClient.open(pipe);
  await c.handshake(secret, { nonce: 'A'.repeat(43) });
  const s = await c.request('spawn', { shell: TEST_SHELL, args: [], cwd, cols: 90, rows: 20, title: 'Scripted' });
  await c.request('input', { sid: s.id, d: echoLine('scripted71') });
  await c.waitOutput(s.id, /scripted71/);
  await c.request('resize', { sid: s.id, cols: 100, rows: 30 });
  await c.request('meta', { sid: s.id, title: 'Renamed', mirrorWindowId: 'w1' });
  await c.request('buffer', { sid: s.id });
  await c.request('kill', { sid: s.id });
  await c.waitEvent('exit', s.id);
  await c.request('list');
  c.close();
  for (const line of c.lines) assert.equal(line, JSON.stringify(JSON.parse(line)), `${host.kind} wrote a line JSON.stringify would not`);
  return c.lines
    .map((l) => JSON.parse(l))
    .filter((m) => !(m.t === 'evt' && m.ev === 'data'))
    .map((m) => {
      const x = mask(m, null);
      // The ready version is documented to differ (Node 1.0.0, ptyd 2.0.0, §3.1-9).
      if (x.t === 'ready') x.version = '<version>';
      return JSON.stringify(x);
    });
}

describe('pipe v1 conformance: byte-identical exchange (node vs ptyd)', { skip: SKIP_PTYD }, () => {
  test('a scripted spawn/input/resize/meta/buffer/kill exchange is identical after masking', { timeout: 90_000 }, async () => {
    const cwd = newDir('cwd');
    const node = await startNodeHost();
    const fromNode = await scripted(node, cwd);
    await node.shutdown();
    const ptyd = await startPtyd({ v1Info: true });
    const fromPtyd = await scripted(ptyd, cwd);
    await ptyd.shutdown();
    assert.deepEqual(fromPtyd, fromNode);
  });
});

describe('pipe v1 conformance: ptyd only', { skip: SKIP_PTYD }, () => {
  test('v2 status.legacy.pipe is the name ptyhost.js computes for --home', async () => {
    const host = await startPtyd({ v1Info: true });
    const c = await host.connect({ want: 2 });
    assert.equal(c.hello.protocol, 2);
    const want = defaultPipeName(host.home, os.userInfo().username);
    const st = await c.request('status');
    assert.equal(st.legacy.pipe, want);
    assert.equal(st.legacy.on, false, '--no-legacy');
    assert.equal(c.ready.host.legacy.pipe, want);
    c.close();
  });
});
