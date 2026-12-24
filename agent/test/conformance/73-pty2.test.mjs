// Conformance 73: terminals v2 (feature `pty2`, PROTOCOL.md §10.17) through the whole M5 stack:
//   test ──/ws──► engine (ptyFacade.js) ──svc pipe──► tp-svc (pty.*) ──pipe v2──► termpocket-ptyd
// attach shapes (raw buffer, snapshot, delta), the reply/data ordering (D21), visibility, the size owner (D18),
// keystroke-like calls past the in-flight cap (D22), the engine's list cache while tp-svc is down, dormant
// terminals after a crash of ptyd (auto-restore, policy "ask", pty.restore), VS Code mirrors as pseudo clients,
// and the Node fallback host (no pty2, terminals v1).
// Needs TERMPOCKET_TEST_SVC_BIN and TERMPOCKET_TEST_PTYD_BIN; every stack runs on its own temp folders.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { WebSocket } from 'ws';

import { agentProof, extensionProof } from '../../src/server.js';
import { closeAll, delay, IS_WIN, rpc, SKIP, SKIP_PTYD, startStack, waitFor } from './lib.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
/** A command whose output differs from its echo (the echoed command line never matches the output). */
const echoCmd = (a, b) => (IS_WIN ? `echo ${a}^${b}\r` : `echo ${a}''${b}\r`);
/** A command that prints `n` numbered lines as fast as the shell can. */
const floodCmd = (n) => (IS_WIN ? `for /L %i in (1,1,${n}) do @echo flood-line %i\r` : `i=0; while [ $i -lt ${n} ]; do echo flood-line $i; i=$((i+1)); done\r`);

/** Every frame a client receives, in arrival order (responses and events interleaved). */
function recordFrames(client) {
  const frames = [];
  client.ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    try {
      frames.push(JSON.parse(String(data)));
    } catch {
      /* not JSON */
    }
  });
  return frames;
}

/** The pty.data events of one terminal that a client received, joined. */
const textOf = (client, id) =>
  client
    .eventsOf('pty.data', (p) => p.id === id)
    .map((e) => e.p.d)
    .join('');

/** The byte stream a client received for a terminal, with the offset of its first byte. */
function streamOf(client, id) {
  const evs = client.eventsOf('pty.data', (p) => p.id === id && Number.isInteger(p.seq));
  if (!evs.length) return { start: 0, end: 0, bytes: Buffer.alloc(0) };
  const parts = evs.map((e) => Buffer.from(e.p.d, 'utf8'));
  const start = evs[0].p.seq - parts[0].length;
  return { start, end: evs.at(-1).p.seq, bytes: Buffer.concat(parts) };
}

/** A /vscode window (the extension side of PROTOCOL.md §5): records requests and events in order. */
async function vscodeWindow(port, token, windowId, name = 'conformance-window') {
  const ws = new WebSocket(`ws://127.0.0.1:${port}/vscode`);
  await new Promise((resolve, reject) => {
    ws.once('open', resolve);
    ws.once('error', reject);
  });
  ws.on('error', () => {});
  let nextId = 1;
  const pending = new Map();
  const frames = [];
  ws.on('message', (data) => {
    const msg = JSON.parse(String(data));
    frames.push(msg);
    if (msg.t === 'res' && pending.has(msg.id)) {
      pending.get(msg.id)(msg);
      pending.delete(msg.id);
    } else if (msg.t === 'req') {
      // mirror.open: the VS Code terminal opens (a tid); anything else: null.
      ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: msg.m === 'mirror.open' ? { tid: `t-${msg.p?.session?.id}` } : null }));
    }
  });
  const w = {
    frames,
    request(m, p = {}) {
      return new Promise((resolve, reject) => {
        const id = nextId++;
        pending.set(id, (msg) => (msg.ok ? resolve(msg.r) : reject(Object.assign(new Error(msg.e), { code: msg.code }))));
        ws.send(JSON.stringify({ t: 'req', id, m, p }));
      });
    },
    notify(ev, p) {
      ws.send(JSON.stringify({ t: 'evt', ev, p }));
    },
    mirrorText: (id) =>
      frames
        .filter((f) => f.t === 'evt' && f.ev === 'mirror.data' && f.p.ptyId === id)
        .map((f) => f.p.d)
        .join(''),
    close() {
      ws.close();
      return new Promise((r) => ws.once('close', r));
    },
  };
  const cn = crypto.randomBytes(32).toString('base64url');
  const ch = await w.request('hello.challenge', { nonce: cn });
  assert.equal(ch.proof, agentProof(token, cn, ch.nonce), 'the engine proves the token');
  await w.request('hello', { proof: extensionProof(token, cn, ch.nonce), windowId, name, folders: [], vscodeVersion: '1.145.0', pid: 1 });
  return w;
}

describe('73 terminals v2 (pty2)', { skip: SKIP_PTYD }, () => {
  let stack;
  let a;
  let b;
  let term;

  before(async () => {
    stack = await startStack({ ptyd: true });
    a = await rpc(stack.port, stack.token, { device: 'Phone A' });
    b = await rpc(stack.port, stack.token, { device: 'Laptop B' });
    term = await a.call('pty.create', { shell: SHELL, cols: 80, rows: 24, title: 'v2' });
    // B watches the whole stream from here on (the reference for the byte-exact checks): every pty.data
    // after its attach reply continues the stream without a gap.
    await b.call('pty.attach', { id: term.id, viewer: { cols: 80, rows: 24, role: 'view' } });
    await a.call('pty.input', { id: term.id, d: echoCmd('rea', 'dy-73') });
    await waitFor(() => textOf(b, term.id).includes('ready-73'), 15_000, 'the first output');
  });
  after(closeAll);

  test('features contain pty2; Sessions carry the v2 keys', async () => {
    assert.ok(a.info.features.includes('pty2'));
    for (const k of ['uid', 'startedAt', 'seq', 'size', 'dormant', 'restored', 'profile', 'titleSet', 'programTitle']) assert.ok(k in term, `Session.${k}`);
    // Program titles (§10.17): termpocket-ptyd has them, so "Reset name" is offered.
    assert.ok(a.info.features.includes('ptyTitle'));
    assert.equal(term.titleSet, false);
    assert.equal(term.dormant, null);
    assert.equal(term.profile, 'shell');
  });

  test('attach: no viewer → {session, buffer}; viewer → snapshot; since → delta with the exact bytes', async () => {
    const c = await rpc(stack.port, stack.token, { device: 'C' });
    const plain = await c.call('pty.attach', { id: term.id });
    assert.equal(typeof plain.buffer, 'string');
    assert.equal(plain.snapshot, undefined);
    assert.notEqual(plain.delta, true);
    assert.equal(plain.session.id, term.id);

    const snap = await c.call('pty.attach', { id: term.id, viewer: { cols: 80, rows: 24, role: 'view', lines: 1000 } });
    assert.ok(snap.snapshot && typeof snap.snapshot.vt === 'string', JSON.stringify(Object.keys(snap)));
    assert.ok(Number.isInteger(snap.seq));
    assert.equal(snap.snapshot.cols, 80);
    assert.equal(snap.snapshot.rows, 24);

    // A quiet point of B's stream, then more output: attach with since = that point gives exactly the bytes after it.
    await delay(500);
    const since = streamOf(b, term.id).end;
    await a.call('pty.input', { id: term.id, d: echoCmd('del', 'ta-check') });
    await waitFor(() => textOf(b, term.id).includes('delta-check'), 15_000, 'the output');
    const d = await c.call('pty.attach', { id: term.id, since, viewer: { cols: 80, rows: 24, role: 'view' } });
    assert.equal(d.delta, true, JSON.stringify(Object.keys(d)));
    assert.ok(d.seq >= since);
    await waitFor(() => streamOf(b, term.id).end >= d.seq, 10_000, 'B saw everything up to the reply');
    const ref = streamOf(b, term.id);
    assert.ok(ref.start <= since);
    const expected = ref.bytes.subarray(since - ref.start, d.seq - ref.start);
    assert.equal(Buffer.from(d.buffer, 'utf8').equals(expected), true, 'delta = bytes (since, seq] exactly');
    await c.close();
  });

  test('ordering: with output flowing, 50 attaches in a row; no pty.data at or below a reply seq after it', { timeout: 120_000 }, async () => {
    const c = await rpc(stack.port, stack.token, { device: 'Order' });
    const frames = recordFrames(c);
    // Long enough to outlast the 50 attaches (cmd through ConPTY is much slower than sh); Ctrl+C ends it.
    await a.call('pty.input', { id: term.id, d: floodCmd(IS_WIN ? 20_000 : 500_000) });
    await waitFor(() => /flood-line \d/.test(textOf(b, term.id)), 15_000, 'the flood starts');
    for (let i = 0; i < 50; i++) {
      await c.call('pty.attach', { id: term.id, viewer: { cols: 80, rows: 24, role: 'view' } });
    }
    await delay(300);
    let floor = -1;
    let replies = 0;
    let data = 0;
    for (const f of frames) {
      if (f.t === 'res' && f.ok && f.r && f.r.session?.id === term.id && Number.isInteger(f.r.seq)) {
        floor = Math.max(floor, f.r.seq);
        replies += 1;
      } else if (f.t === 'evt' && f.ev === 'pty.data' && f.p.id === term.id) {
        data += 1;
        assert.ok(f.p.seq > floor, `pty.data seq ${f.p.seq} after a reply with seq ${floor}`);
      }
    }
    assert.equal(replies, 50);
    assert.ok(data > 0, 'output was flowing');
    // End the flood and wait for the prompt before the next test.
    await a.call('pty.input', { id: term.id, d: '\x03' });
    await delay(500);
    await a.call('pty.input', { id: term.id, d: echoCmd('flood', '-done') });
    await waitFor(() => textOf(b, term.id).includes('flood-done'), 90_000, 'the prompt after the flood');
    await c.close();
  });

  test('setVisible false stops pty.data while output flows; true with since gives the delta', async () => {
    const c = await rpc(stack.port, stack.token, { device: 'Hidden' });
    const first = await c.call('pty.attach', { id: term.id, viewer: { cols: 80, rows: 24, role: 'view' } });
    await delay(500);
    const since = Math.max(first.seq, streamOf(c, term.id).end);
    assert.equal(await c.call('pty.setVisible', { id: term.id, visible: false }), true);
    const count = c.eventsOf('pty.data', (p) => p.id === term.id).length;
    await a.call('pty.input', { id: term.id, d: echoCmd('hid', 'den-output') });
    await waitFor(() => textOf(b, term.id).includes('hidden-output'), 15_000, 'output flows (B sees it)');
    await delay(1000);
    assert.equal(c.eventsOf('pty.data', (p) => p.id === term.id).length, count, 'no pty.data while hidden');
    const back = await c.call('pty.setVisible', { id: term.id, visible: true, since, viewer: { cols: 80, rows: 24, role: 'view' } });
    assert.equal(back.delta, true);
    assert.match(back.buffer, /hidden-output/);
    await c.close();
  });

  test('size owner: claimSize, pty.resize claims too, the owner leaving clears it, a view never resizes', async () => {
    const owner = async (c = a) => (await c.call('pty.list', {})).find((s) => s.id === term.id)?.size;
    const s1 = await a.call('pty.claimSize', { id: term.id, cols: 100, rows: 30 });
    assert.deepEqual([s1.cols, s1.rows], [100, 30]);
    assert.equal(s1.size.owner.kind, 'client');
    assert.equal(s1.size.owner.clientId, a.clientId);
    assert.equal(s1.size.owner.device, 'Phone A');

    const c = await rpc(stack.port, stack.token, { device: 'Laptop C' });
    await c.call('pty.resize', { id: term.id, cols: 90, rows: 25 });
    await waitFor(async () => (await owner())?.owner?.clientId === c.clientId, 10_000, 'C owns the size');
    await c.close();
    await waitFor(async () => (await owner())?.owner === null, 10_000, 'the owner left: no owner');
    const size = await owner();
    assert.deepEqual([size.cols, size.rows], [90, 25], 'the size stays');

    const v = await rpc(stack.port, stack.token, { device: 'Viewer' });
    await v.call('pty.attach', { id: term.id, viewer: { cols: 40, rows: 10, role: 'view' } });
    await delay(300);
    const after = await owner();
    assert.deepEqual([after.cols, after.rows, after.owner], [90, 25, null], 'a view never resizes');
    await v.close();
  });

  test('50 parallel pty.input: no E_BUSY, the output comes in the order sent', { timeout: 60_000 }, async () => {
    const tags = Array.from({ length: 50 }, (_, i) => String(i).padStart(2, '0'));
    const frames = await Promise.all(tags.map((t) => a.frame('pty.input', { id: term.id, d: echoCmd('seq', `-${t}-end`) })));
    for (const f of frames) assert.equal(f.ok, true, `${f.e} (${f.code})`);
    await waitFor(() => textOf(b, term.id).includes('seq-49-end'), 30_000, 'the last echo');
    // The output lines only: the echoed command lines read seq^-NN-end (cmd) or seq''-NN-end (sh). A screen
    // repaint can print a line again later, so compare the order of first appearance.
    const order = [...new Set([...textOf(b, term.id).matchAll(/seq-(\d\d)-end/g)].map((m) => m[1]))];
    assert.deepEqual(order, tags);
  });

  test('pty.list answers from the engine cache (< 100 ms) while tp-svc is down', { timeout: 120_000 }, async () => {
    await stack.killSvc();
    const t0 = Date.now();
    const list = await a.call('pty.list', {});
    assert.ok(Date.now() - t0 < 100, `pty.list took ${Date.now() - t0} ms`);
    assert.ok(list.some((s) => s.id === term.id));
    // Calls fail fast with the "reconnecting" text (once the engine has seen the pipe close).
    await waitFor(
      () =>
        a.call('pty.resize', { id: term.id, cols: 90, rows: 25 }).then(
          () => false,
          (err) => err.code === 'E_NOSVC' && /terminal host is reconnecting/.test(err.message),
        ),
      10_000,
      'E_NOSVC "terminal host is reconnecting"',
    );
    await stack.restartAll();
    a = await rpc(stack.port, stack.token, { device: 'Phone A' });
    b = await rpc(stack.port, stack.token, { device: 'Laptop B' });
    await b.call('pty.attach', { id: term.id, viewer: { cols: 80, rows: 24, role: 'view' } });
  });

  test('dormant after a ptyd crash: auto-restored with its folder link; with policy "ask" it waits for pty.restore', { timeout: 240_000 }, async () => {
    const dir = path.join(stack.work, 'dormant');
    fs.mkdirSync(dir, { recursive: true });
    const ws = (await a.call('workspace.open', { path: dir })).ws;
    const recent = async (c) => (await c.call('workspace.recent', {})).find((e) => e.ws === ws)?.terminals ?? {};
    const s = await a.call('pty.create', { ws, shell: SHELL });
    await waitFor(async () => (await recent(a)).live === 1, 10_000, 'terminals.live = 1');
    await a.call('pty.attach', { id: s.id });
    await a.call('pty.input', { id: s.id, d: echoCmd('before', '-crash') });
    await waitFor(() => textOf(a, s.id).includes('before-crash'), 15_000, 'output before the crash');
    // Let ptyd persist the output: a log segment is closed by the 1 s maintenance tick once it is
    // 2 s old (§4.3), then written; a hard kill before that loses it, as a crash would.
    await delay(4500);

    // policy "all" (the default): the crashed session comes back by itself.
    assert.deepEqual(await a.call('pty.policy', {}), { restoreAfterRestart: 'all' });
    await stack.killPtyd();
    await stack.restartAll();
    let c = await rpc(stack.port, stack.token, { device: 'After crash' });
    const restored = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === s.id && !x.exited && x.restored), 60_000, 'the auto-restored terminal');
    assert.equal(restored.ws, ws, 'it keeps its folder link');
    assert.equal(restored.createdAt, s.createdAt);
    assert.equal(restored.uid, s.uid);
    assert.equal(restored.restored.reason, 'crash');
    await waitFor(async () => (await recent(c)).live === 1, 10_000, 'Recent counts it');
    const att = await c.call('pty.attach', { id: s.id });
    assert.match(att.buffer, /before-crash/, 'the old output is still there');

    // policy "ask": after the next crash it stays dormant until pty.restore.
    assert.deepEqual(await c.call('pty.policy', { restoreAfterRestart: 'ask' }), { restoreAfterRestart: 'ask' });
    await delay(1000);
    await stack.killPtyd();
    await stack.restartAll();
    c = await rpc(stack.port, stack.token, { device: 'Ask' });
    const dormant = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === s.id && x.dormant), 60_000, 'the dormant terminal');
    assert.equal(dormant.exited, true);
    assert.equal(dormant.exitCode, null);
    assert.equal(dormant.dormant.restorable, true);
    await waitFor(async () => (await recent(c)).dormant === 1, 10_000, 'terminals.dormant = 1');
    await assert.rejects(c.call('pty.input', { id: s.id, d: 'x' }), /session has exited/);
    const back = await c.call('pty.restore', { id: s.id });
    assert.equal(back.exited, false);
    assert.equal(back.dormant, null);
    assert.ok(back.restored);
    await waitFor(async () => (await recent(c)).live === 1, 10_000, 'live again');
    await c.call('pty.policy', { restoreAfterRestart: 'all' });
    await c.call('pty.kill', { id: s.id });
    a = c;
    b = await rpc(stack.port, stack.token, { device: 'Laptop B' });
  });

  test('VS Code mirror: mirror.open before any mirror.data; mirror.resize owns the size; rebind after an engine restart', { timeout: 120_000 }, async () => {
    // A real window id is a UUID (extension.js): `vs:<uuid>` is longer than a phone's client id.
    const WIN = crypto.randomUUID();
    const w = await vscodeWindow(stack.port, stack.token, WIN, 'my-project');
    const s = await w.request('pty.create', { shell: SHELL, title: 'From VS Code', cols: 100, rows: 30 });
    await waitFor(async () => (await a.call('pty.list', {})).find((x) => x.id === s.id)?.mirror?.windowId === WIN, 10_000, 'listed as mirrored into the window');
    // The shell's first prompt can come before the window is bound (then no mirror.data carries it): after 3 s
    // with nothing, a key press makes a new one, which still comes after mirror.open.
    const t0 = Date.now();
    let nudged = false;
    await waitFor(() => {
      if (w.mirrorText(s.id).length > 0) return true;
      if (!nudged && Date.now() - t0 > 3000) {
        nudged = true;
        w.notify('mirror.input', { ptyId: s.id, d: '\r' });
      }
      return false;
    }, 15_000, 'mirror.data (the prompt)');
    const openAt = w.frames.findIndex((f) => f.t === 'req' && f.m === 'mirror.open' && f.p.session.id === s.id);
    const dataAt = w.frames.findIndex((f) => f.t === 'evt' && f.ev === 'mirror.data' && f.p.ptyId === s.id);
    assert.ok(openAt >= 0 && openAt < dataAt, `mirror.open (${openAt}) before mirror.data (${dataAt})`);

    w.notify('mirror.input', { ptyId: s.id, d: echoCmd('mir', 'rored') });
    await waitFor(() => w.mirrorText(s.id).includes('mirrored'), 15_000, 'output in the window');
    w.notify('mirror.resize', { ptyId: s.id, cols: 70, rows: 20 });
    const sized = await waitFor(async () => (await a.call('pty.list', {})).find((x) => x.id === s.id && x.size?.owner?.kind === 'vscode'), 10_000, 'the window owns the size');
    assert.equal(sized.size.owner.windowId, WIN);
    assert.deepEqual([sized.cols, sized.rows], [70, 20]);

    // The engine restarts; the window reconnects to the new one and re-binds its terminal.
    await stack.restartEngine();
    a = await rpc(stack.port, stack.token, { device: 'Phone A' });
    const w2 = await vscodeWindow(stack.port, stack.token, WIN, 'my-project');
    const r = await w2.request('mirror.rebind', { ptyIds: [s.id] });
    assert.equal(r.sessions[0].ok, true, JSON.stringify(r.sessions[0]));
    assert.match(r.sessions[0].buffer, /mirrored/);
    w2.notify('mirror.input', { ptyId: s.id, d: echoCmd('re', 'bound') });
    await waitFor(() => w2.mirrorText(s.id).includes('rebound'), 15_000, 'output after the rebind');
    // Another window cannot take it over.
    const other = await vscodeWindow(stack.port, stack.token, 'win-other');
    const r2 = await other.request('mirror.rebind', { ptyIds: [s.id] });
    assert.equal(r2.sessions[0].ok, false);
    await other.close();
    // Closing the VS Code terminal ends it.
    w2.notify('mirror.closed', { ptyId: s.id });
    await waitFor(async () => !(await a.call('pty.list', {})).some((x) => x.id === s.id), 10_000, 'removed');
    await w2.close();
    b = await rpc(stack.port, stack.token, { device: 'Laptop B' });
  });
});

describe('73 the Node fallback terminal host (terminals v1)', { skip: SKIP }, () => {
  let stack;
  before(async () => {
    stack = await startStack({ ptyHost: 'node' });
  });
  after(closeAll);

  test('no pty2; create, attach, input and kill work; v2-only calls are E_UNSUPPORTED', { timeout: 120_000 }, async () => {
    const c = await rpc(stack.port, stack.token, { device: 'Fallback' });
    assert.ok(!c.info.features.includes('pty2'));
    const s = await c.call('pty.create', { shell: SHELL, cols: 80, rows: 24 });
    assert.ok(Number.isInteger(s.pid) && s.pid > 0);
    const att = await c.call('pty.attach', { id: s.id });
    assert.equal(typeof att.buffer, 'string');
    await c.call('pty.input', { id: s.id, d: echoCmd('fall', 'back-ok') });
    await waitFor(() => textOf(c, s.id).includes('fallback-ok'), 15_000, 'output through the Node host');
    for (const m of ['pty.restore', 'pty.policy']) {
      await assert.rejects(c.call(m, { id: s.id }), (err) => err.code === 'E_UNSUPPORTED', m);
    }
    await c.call('pty.kill', { id: s.id });
    await waitFor(async () => !(await c.call('pty.list', {})).some((x) => x.id === s.id), 10_000, 'removed');
  });
});
