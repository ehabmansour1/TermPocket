// The engine's terminals facade (ptyFacade.js, M5) against a fake services forwarder: the cache that answers
// pty.list (also while the services are down), the E_NOSVC texts, forwarding with the D22 exemption, the
// VS Code mirror plumbing through `vs:<windowId>` pseudo clients (mirror.open before mirror.data, rebind
// guard, claimSize, mirror.closed, window close), pty.resync after a reconnect and the /status shapes.
// The real stack (tp-svc + termpocket-ptyd) is covered by conformance/70-pty and 73-pty2.
//
// Run with: npm test   (node --test test/)

import { test, describe, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';
import { WebSocket } from 'ws';

import { createPtyFacade, PTY_NEEDS_APP, PTY_RECONNECTING } from '../src/ptyFacade.js';
import { createAgentServer, createPhoneRegistry, VERSION, agentProof, extensionProof } from '../src/server.js';
import { createVscodeHub } from '../src/vscodeHub.js';
import { loadConfig } from '../src/config.js';

const quietLog = { info() {}, warn() {}, error() {}, debug() {} };
const delay = (ms) => new Promise((r) => setTimeout(r, ms));
const tick = () => new Promise((r) => setImmediate(r));

async function waitFor(fn, what, timeoutMs = 5000) {
  const t0 = Date.now();
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() - t0 > timeoutMs) throw new Error(`timed out waiting for ${what}`);
    await delay(10);
  }
}

let nextPid = 4000;
function session(id, extra = {}) {
  return {
    id,
    title: `T ${id}`,
    shell: 'cmd.exe',
    cwd: 'C:\\work',
    cols: 80,
    rows: 24,
    pid: nextPid++,
    createdAt: 1_790_000_000_000 + Number(id.slice(1)),
    exited: false,
    exitCode: null,
    mirror: null,
    attention: false,
    ws: null,
    mirrorWindowId: null,
    ...extra,
  };
}

/** A fake registry: records broadcasts (the real one is used where sockets matter). */
function fakeRegistry() {
  const events = [];
  return { events, broadcast: (ev, p) => events.push({ ev, p }), clients: () => [] };
}

/**
 * A stand-in for createSvcForwarder() with tp-services-like `pty.*` behaviour. `calls` records every call
 * ({m, p, client, opts}); `sent` every notification; `emit(ev, p)` is a broadcast from the services (tap, then
 * phones, as svcClient.js does); `toPseudo(id, ev, p)` an event addressed to a pseudo client.
 */
function fakeSvc({ registry = null, features = ['fs', 'git', 'workspace', 'state', 'buffer', 'pty2'], ptyInfo = null } = {}) {
  const sessions = new Map();
  let tap = null;
  let ids = 0;
  const fake = {
    connected: false,
    calls: [],
    sent: [],
    closed: [],
    sessions,
    hold: null, // m → a promise the reply waits for
    fail: null, // m → Error
    features: () => (fake.connected ? [...features] : []),
    ptyInfo: () => (fake.connected ? ptyInfo : null),
    setPtyTap(t) {
      tap = t;
      if (fake.connected) tap.connected?.();
    },
    send(obj) {
      if (!fake.connected) return false;
      fake.sent.push(obj);
      if (obj.op === 'pty.mirror') {
        const s = sessions.get(obj.id);
        if (s) {
          sessions.set(obj.id, { ...s, mirror: obj.windowId ? { windowId: obj.windowId } : null, mirrorWindowId: obj.windowId ?? s.mirrorWindowId });
        }
      }
      return true;
    },
    onClientClose(client) {
      if (fake.connected) fake.closed.push(client.id);
    },
    emit(ev, p) {
      tap?.event?.(ev, p);
      registry?.broadcast(ev, p);
    },
    toPseudo(id, ev, p) {
      tap?.pseudo?.(id, ev, p);
    },
    changed() {
      fake.emit('pty.changed', { sessions: [...sessions.values()] });
    },
    connect() {
      fake.connected = true;
      tap?.connected?.();
    },
    disconnect() {
      fake.connected = false;
      tap?.disconnected?.();
    },
    async call(m, p, client, opts) {
      if (!fake.connected) throw Object.assign(new Error('file services are starting; try again in a moment'), { code: 'E_NOSVC' });
      fake.calls.push({ m, p, client, opts });
      if (fake.hold?.[m]) await fake.hold[m];
      if (fake.fail?.[m]) throw fake.fail[m];
      const s = typeof p?.id === 'string' ? sessions.get(p.id) : null;
      switch (m) {
        case 'pty.list':
          return [...sessions.values()];
        case 'pty.create': {
          const id = `p${++ids}`;
          const n = session(id, { title: p.title ?? 'cmd', cols: p.cols ?? 120, rows: p.rows ?? 30, ws: p.ws ?? null, mirrorWindowId: p.vscodeWindowId ?? null });
          sessions.set(id, n);
          fake.changed();
          return n;
        }
        case 'pty.attach':
        case 'pty.setVisible':
          if (!s) throw new Error(`no such session: ${p.id}`);
          return { session: s, buffer: `buffer of ${s.id}` };
        case 'pty.kill':
          if (!s) throw new Error(`no such session: ${p.id}`);
          sessions.delete(p.id);
          fake.changed();
          return true;
        case 'pty.claimSize':
        case 'pty.resize': {
          if (!s) throw new Error(`no such session: ${p.id}`);
          const n = { ...s, cols: p.cols, rows: p.rows };
          sessions.set(s.id, n);
          fake.changed();
          return m === 'pty.claimSize' ? n : true;
        }
        default:
          if (m.startsWith('pty.') && p?.id !== undefined && !s) throw new Error(`no such session: ${p.id}`);
          return true;
      }
    },
  };
  return fake;
}

/** A fake mirror sink (what vscodeHub installs): records open/data/exit in order. */
function fakeSink(windows = ['w1']) {
  const log = [];
  return {
    log,
    hasWindow: (w) => windows.includes(w),
    open: async (w, s, buffer) => {
      log.push(['open', w, s.id, buffer]);
      return { tid: `t-${s.id}` };
    },
    data: (w, id, d) => log.push(['data', w, id, d]),
    exit: (w, id, code) => log.push(['exit', w, id, code]),
  };
}

describe('ptyFacade: list, errors and forwarding', () => {
  test('without the app: pty.list [] and E_NOSVC "terminals need the TermPocket app"', async () => {
    const pty = createPtyFacade({ svc: null, registry: fakeRegistry(), log: quietLog });
    assert.deepEqual(await pty.methods['pty.list']({}), []);
    for (const m of ['pty.create', 'pty.attach', 'pty.input', 'pty.kill', 'pty.claimSize', 'pty.restore', 'pty.policy']) {
      await assert.rejects(pty.methods[m]({ id: 'p1' }, null), (err) => err.message === PTY_NEEDS_APP && err.code === 'E_NOSVC', m);
    }
    assert.throws(() => pty.input('p1', 'x'), (err) => err.message === PTY_NEEDS_APP && err.code === 'E_NOSVC');
    const st = pty.monitorStatus();
    assert.deepEqual(st.terminals, []);
    assert.equal(st.ptyHost.mode, 'none');
    assert.equal(st.ptyHost.running, false);
    assert.equal(st.ptyHost.lastError, PTY_NEEDS_APP);
    await pty.dispose();
  });

  test('managed but disconnected: E_NOSVC "terminal host is reconnecting"; the list comes from the cache', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1', { ws: 'aaaaaaaaaaaaaaaa' }));
    svc.sessions.set('p2', session('p2'));
    const pty = createPtyFacade({ svc, registry, log: quietLog });

    // Not connected yet: nothing cached, the reconnecting text.
    assert.deepEqual(await pty.methods['pty.list']({}), []);
    await assert.rejects(pty.methods['pty.attach']({ id: 'p1' }, null), (err) => err.message === PTY_RECONNECTING && err.code === 'E_NOSVC');

    svc.connect();
    await waitFor(async () => (await pty.methods['pty.list']({})).length === 2, 'the list after connecting');
    assert.deepEqual((await pty.methods['pty.list']({ ws: 'aaaaaaaaaaaaaaaa' })).map((s) => s.id), ['p1'], 'filtered by ws locally');
    assert.ok(svc.calls.some((c) => c.m === 'pty.list'), 'seeded with pty.list');

    // A broadcast replaces the list; pty.exit marks an exited session.
    svc.sessions.set('p3', session('p3'));
    svc.changed();
    svc.emit('pty.exit', { id: 'p2', exitCode: 7 });
    const listed = await pty.methods['pty.list']({});
    assert.deepEqual(listed.map((s) => s.id), ['p1', 'p2', 'p3']);
    assert.equal(listed[1].exited, true);
    assert.equal(listed[1].exitCode, 7);

    // The services go away: pty.list still answers at once, from the cache; everything else E_NOSVC.
    svc.disconnect();
    const t0 = Date.now();
    assert.deepEqual((await pty.methods['pty.list']({})).map((s) => s.id), ['p1', 'p2', 'p3']);
    assert.ok(Date.now() - t0 < 100, 'pty.list answers from the cache');
    for (const m of ['pty.create', 'pty.input', 'pty.resize', 'pty.kill', 'pty.rename', 'pty.assign', 'pty.setVisible']) {
      await assert.rejects(pty.methods[m]({ id: 'p1', d: 'x', cols: 80, rows: 24 }, null), (err) => err.message === PTY_RECONNECTING && err.code === 'E_NOSVC', m);
    }
    // An E_NOSVC raised by the forwarder itself (the pipe closed during the call) reads the same.
    svc.connect();
    svc.fail = { 'pty.rename': Object.assign(new Error('file services are starting; try again in a moment'), { code: 'E_NOSVC' }) };
    await assert.rejects(pty.methods['pty.rename']({ id: 'p1', title: 'x' }, null), (err) => err.message === PTY_RECONNECTING);
    svc.fail = null;
    // Other errors pass through unchanged (with their code).
    svc.fail = { 'pty.restore': Object.assign(new Error('E_UNSUPPORTED: needs the new terminal host'), { code: 'E_UNSUPPORTED' }) };
    await assert.rejects(pty.methods['pty.restore']({ id: 'p1' }, null), (err) => err.code === 'E_UNSUPPORTED');
    await pty.dispose();
  });

  test('forwarded calls carry the caller; keystroke-like calls are exempt from the in-flight cap (D22)', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1'));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    svc.connect();
    const phone = { id: 'c1', via: 'relay' };
    for (const m of ['pty.attach', 'pty.rename', 'pty.procs', 'pty.input', 'pty.resize', 'pty.claimSize', 'pty.setVisible', 'pty.detach']) {
      await pty.methods[m]({ id: 'p1', d: 'x', cols: 90, rows: 30, visible: true, title: 't' }, phone);
      const c = svc.calls.at(-1);
      assert.equal(c.m, m);
      assert.equal(c.client, phone);
      assert.equal(c.opts.exempt, ['pty.input', 'pty.resize', 'pty.claimSize', 'pty.setVisible', 'pty.detach'].includes(m), m);
    }
    // Replies with a session update the cache (claimSize → Session).
    assert.equal(pty.get('p1').cols, 90);
    // Attachments are tracked for /status and describeClient; client close forgets them.
    assert.deepEqual(pty.describeClient(phone), { attached: [] }, 'detached above');
    await pty.methods['pty.attach']({ id: 'p1' }, phone);
    assert.deepEqual(pty.describeClient(phone), { attached: ['p1'] });
    assert.equal(pty.monitorStatus().terminals[0].attachedClients, 1);
    pty.onClientClose(phone);
    assert.equal(pty.monitorStatus().terminals[0].attachedClients, 0);
    await pty.dispose();
  });

  test('a pty.list answer older than a pty.changed broadcast is not applied', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1'));
    let release;
    svc.hold = { 'pty.list': new Promise((r) => (release = r)) };
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    svc.connect();
    await tick();
    // While the seed is in flight, the services announce p2 (and p1 is gone).
    svc.sessions.delete('p1');
    svc.sessions.set('p2', session('p2'));
    svc.changed();
    svc.sessions.set('p1', session('p1')); // the held answer would bring the stale p1 back
    release();
    await delay(20);
    assert.deepEqual((await pty.methods['pty.list']({})).map((s) => s.id), ['p2']);
    await pty.dispose();
  });

  test('right after connecting, pty.list waits for the services list and phones get it as pty.changed', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1'));
    let release;
    svc.hold = { 'pty.list': new Promise((r) => (release = r)) };
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    svc.connect();
    // A phone lists while the seed is still in flight: the answer waits for it (not an empty list).
    const listing = pty.methods['pty.list']({});
    await delay(30);
    release();
    assert.deepEqual((await listing).map((s) => s.id), ['p1']);
    // Phones that listed earlier (an empty cache) learn the terminals from a pty.changed.
    await waitFor(() => registry.events.some((e) => e.ev === 'pty.changed' && e.p.sessions.some((s) => s.id === 'p1')), 'pty.changed after the seed');

    // A failing seed does not make every pty.list wait.
    const svc2 = fakeSvc({ registry });
    svc2.fail = { 'pty.list': new Error('no terminal host') };
    const pty2 = createPtyFacade({ svc: svc2, registry, log: quietLog });
    svc2.connect();
    await tick();
    const t0 = Date.now();
    assert.deepEqual(await pty2.methods['pty.list']({}), []);
    assert.ok(Date.now() - t0 < 500, 'answered without waiting');
    await pty.dispose();
    await pty2.dispose();
  });

  test('mirror.rebind before the services connected waits for their list (a new engine)', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1', { mirrorWindowId: 'w1' }));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    pty.setMirrorSink(fakeSink(['w1']));
    const rebinding = pty.rebindMirror('w1', 'p1');
    await delay(50);
    svc.connect();
    const r = await rebinding;
    assert.equal(r.ok, true, JSON.stringify(r));
    assert.equal(r.buffer, 'buffer of p1');
    await pty.dispose();
  });

  test('/status: the terminal host mode, counts and the host info', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry, ptyInfo: { mode: 'ptyd', pid: 777, version: '0.5.0', startedAt: 1_790_000_000_000 } });
    svc.sessions.set('p1', session('p1'));
    svc.sessions.set('p2', session('p2', { exited: true, dormant: { endedAt: 1, reason: 'restart', restorable: true, lastCwd: 'C:\\', claude: null } }));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    assert.equal(pty.hostStatus().mode, 'none');
    svc.connect();
    await waitFor(() => pty.list().length === 2, 'the list');
    assert.deepEqual(pty.hostStatus(), { mode: 'ptyd', running: true, pid: 777, sessions: 2, live: 1, dormant: 1, startedAt: 1_790_000_000_000, version: '0.5.0', lastError: null });
    const term = pty.monitorStatus().terminals.find((t) => t.id === 'p2');
    assert.equal(term.dormant, true);

    // Without host info: pty2 in the features → ptyd; else a reachable host is the Node fallback.
    const svc2 = fakeSvc({ registry, features: ['fs'] });
    const pty2 = createPtyFacade({ svc: svc2, registry, log: quietLog });
    svc2.connect();
    await waitFor(() => pty2.hostStatus().mode === 'node', 'node mode');
    svc2.disconnect();
    assert.equal(pty2.hostStatus().mode, 'none');
    assert.equal(pty2.hostStatus().lastError, 'the app services are not connected');
    await pty.dispose();
    await pty2.dispose();
  });

  test('after a reconnect: attached phones get pty.resync, open mirrors attach again', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1'));
    svc.sessions.set('p2', session('p2', { mirrorWindowId: 'w1' }));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    const sink = fakeSink();
    pty.setMirrorSink(sink);
    svc.connect();
    await waitFor(() => pty.list().length === 2, 'the list');
    const sent = [];
    const phone = { id: 'c1', isOpen: () => true, sendText: (t) => sent.push(JSON.parse(t)) };
    await pty.methods['pty.attach']({ id: 'p1' }, phone);
    assert.equal((await pty.rebindMirror('w1', 'p2')).ok, true);

    svc.disconnect();
    svc.calls.length = 0;
    svc.sent.length = 0;
    svc.connect();
    await waitFor(() => svc.sent.some((x) => x.op === 'pty.mirror' && x.id === 'p2'), 'the mirror bound again');
    assert.ok(svc.calls.some((c) => c.m === 'pty.attach' && c.p.id === 'p2' && c.client.id === 'vs:w1'), 'mirror attached as its window');
    assert.deepEqual(sent, [{ t: 'evt', ev: 'pty.resync', p: { id: 'p1' } }]);
    await pty.dispose();
  });
});

describe('ptyFacade: VS Code mirrors (pseudo clients)', () => {
  test('openMirror: mirror.open before any mirror.data; data before the reply is in the buffer', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    const pty = createPtyFacade({ svc, registry, log: quietLog, windowName: () => 'my-project' });
    const sink = fakeSink(['w1']);
    pty.setMirrorSink(sink);
    svc.connect();

    let release;
    svc.hold = { 'pty.attach': new Promise((r) => (release = r)) };
    const s = await pty.create({ vscodeWindowId: 'w1', cols: 100, rows: 30 });
    assert.deepEqual(s.mirror, { windowId: 'w1' });
    const create = svc.calls.find((c) => c.m === 'pty.create');
    assert.equal(create.client.id, 'vs:w1');
    assert.equal(create.client.device, 'my-project');
    assert.equal(create.client.clientName, 'VS Code');
    assert.equal(create.client.local, true);

    pty.openMirror(s);
    await tick();
    // Output routed to the window before the attach reply: part of the buffer, never sent as mirror.data.
    svc.toPseudo('vs:w1', 'pty.data', { id: s.id, d: 'early', seq: 5 });
    release();
    await waitFor(() => sink.log.length, 'mirror.open');
    svc.toPseudo('vs:w1', 'pty.data', { id: s.id, d: 'late', seq: 9 });
    // Another window's events and unknown ids are ignored.
    svc.toPseudo('vs:w2', 'pty.data', { id: s.id, d: 'other' });
    svc.toPseudo('vs:w1', 'pty.data', { id: 'p999', d: 'nope' });
    assert.deepEqual(sink.log, [
      ['open', 'w1', s.id, `buffer of ${s.id}`],
      ['data', 'w1', s.id, 'late'],
    ]);
    const attach = svc.calls.find((c) => c.m === 'pty.attach');
    assert.equal(attach.client.id, 'vs:w1');
    assert.deepEqual(attach.p, { id: s.id }, 'no viewer: the raw {session, buffer} reply');
    assert.deepEqual(svc.sent.find((x) => x.op === 'pty.mirror'), { op: 'pty.mirror', id: s.id, windowId: 'w1' });
    // The pty.mirror line goes out before mirror.open is sent (same continuation).
    await waitFor(() => pty.get(s.id)?.mirror?.windowId === 'w1', 'mirror state');

    // pty.exit for a mirrored session → mirror.exit once, also when the window's copy comes too.
    svc.emit('pty.exit', { id: s.id, exitCode: 3 });
    svc.toPseudo('vs:w1', 'pty.exit', { id: s.id, exitCode: 3 });
    assert.deepEqual(sink.log.filter((e) => e[0] === 'exit'), [['exit', 'w1', s.id, 3]]);
    await pty.dispose();
  });

  test('pty.create with an unknown window: "vscode window not connected", nothing forwarded', async () => {
    const svc = fakeSvc();
    const pty = createPtyFacade({ svc, registry: fakeRegistry(), log: quietLog });
    pty.setMirrorSink(fakeSink(['w1']));
    svc.connect();
    await assert.rejects(pty.methods['pty.create']({ vscodeWindowId: 'nope' }, null), /vscode window not connected/);
    assert.ok(!svc.calls.some((c) => c.m === 'pty.create'));
    await pty.dispose();
  });

  test('rebind guard: only the window the terminal was mirrored into', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1', { mirrorWindowId: 'w1' }));
    svc.sessions.set('p2', session('p2', { mirror: { windowId: 'w2' }, mirrorWindowId: 'w2' }));
    svc.sessions.set('p3', session('p3'));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    pty.setMirrorSink(fakeSink(['w1', 'w2']));
    svc.connect();
    await waitFor(() => pty.list().length === 3, 'the list');

    assert.deepEqual(await pty.rebindMirror('w1', 'p9'), { ptyId: 'p9', ok: false, gone: true, e: 'no such session' });
    assert.deepEqual(await pty.rebindMirror('w1', 'p2'), { ptyId: 'p2', ok: false, gone: false, e: 'shown in another VS Code window' });
    assert.deepEqual(await pty.rebindMirror('w1', 'p3'), { ptyId: 'p3', ok: false, gone: false, e: 'not a mirrored terminal of this window' });
    const ok = await pty.rebindMirror('w1', 'p1');
    assert.equal(ok.ok, true);
    assert.equal(ok.ptyId, 'p1');
    assert.equal(ok.buffer, 'buffer of p1');
    assert.deepEqual(ok.session.mirror, { windowId: 'w1' });
    assert.deepEqual(svc.sent.at(-1), { op: 'pty.mirror', id: 'p1', windowId: 'w1' });
    // A session that left the host between the list and the attach is "gone".
    svc.sessions.set('p4', session('p4', { mirrorWindowId: 'w1' }));
    svc.changed();
    svc.sessions.delete('p4');
    assert.deepEqual(await pty.rebindMirror('w1', 'p4'), { ptyId: 'p4', ok: false, gone: true, e: 'no such session' });
    await pty.dispose();
  });

  test('mirror input/resize/closed and window close go out as the window', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1', { mirrorWindowId: 'w1' }));
    svc.sessions.set('p2', session('p2', { mirrorWindowId: 'w1' }));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    pty.setMirrorSink(fakeSink(['w1']));
    svc.connect();
    await waitFor(() => pty.list().length === 2, 'the list');
    await pty.rebindMirror('w1', 'p1');
    await pty.rebindMirror('w1', 'p2');

    assert.equal(pty.input('p1', 'dir\r'), true);
    assert.throws(() => pty.input('p1', 5), /d must be a string/);
    pty.resize('p1', 70, 20);
    await waitFor(() => svc.calls.some((c) => c.m === 'pty.claimSize'), 'claimSize');
    const input = svc.calls.find((c) => c.m === 'pty.input');
    assert.deepEqual([input.p, input.client.id, input.opts.exempt], [{ id: 'p1', d: 'dir\r' }, 'vs:w1', true]);
    const claim = svc.calls.find((c) => c.m === 'pty.claimSize');
    assert.deepEqual([claim.p, claim.client.id], [{ id: 'p1', cols: 70, rows: 20 }, 'vs:w1']);

    // mirror.closed: the hub calls clearMirror, then kill.
    pty.clearMirror('p1');
    pty.kill('p1');
    await waitFor(() => svc.calls.some((c) => c.m === 'pty.kill'), 'kill');
    assert.deepEqual(svc.sent.filter((x) => x.op === 'pty.mirror' && x.id === 'p1').at(-1), { op: 'pty.mirror', id: 'p1', windowId: null });
    assert.equal(svc.calls.find((c) => c.m === 'pty.kill').client, null, 'no longer mirrored: the engine kills it');
    await waitFor(() => !pty.get('p1'), 'p1 removed');

    // The window goes away: client.closed for its pseudo client, its mirrors unbound, the terminals kept.
    pty.clearMirrorsForWindow('w1');
    assert.deepEqual(svc.closed, ['vs:w1']);
    assert.deepEqual(svc.sent.at(-1), { op: 'pty.mirror', id: 'p2', windowId: null });
    assert.equal(pty.get('p2').mirror, null);
    // The same window may bind it again (the hint stays).
    assert.equal((await pty.rebindMirror('w1', 'p2')).ok, true);

    // Without pty2 (the Node fallback host) a window's resize is a plain pty.resize.
    const svc1 = fakeSvc({ registry, features: ['fs'] });
    svc1.sessions.set('p1', session('p1', { mirrorWindowId: 'w1' }));
    const ptyV1 = createPtyFacade({ svc: svc1, registry, log: quietLog });
    ptyV1.setMirrorSink(fakeSink(['w1']));
    svc1.connect();
    await waitFor(() => ptyV1.list().length === 1, 'the list');
    await ptyV1.rebindMirror('w1', 'p1');
    ptyV1.resize('p1', 60, 20);
    await waitFor(() => svc1.calls.some((c) => c.m === 'pty.resize'), 'resize');
    await pty.dispose();
    await ptyV1.dispose();
  });

  test('a mirrored terminal that leaves the list without pty.exit still ends in the window', async () => {
    const registry = fakeRegistry();
    const svc = fakeSvc({ registry });
    svc.sessions.set('p1', session('p1', { mirrorWindowId: 'w1' }));
    const pty = createPtyFacade({ svc, registry, log: quietLog });
    const sink = fakeSink(['w1']);
    pty.setMirrorSink(sink);
    svc.connect();
    await waitFor(() => pty.list().length === 1, 'the list');
    await pty.rebindMirror('w1', 'p1');
    svc.sessions.delete('p1');
    svc.changed();
    await waitFor(() => sink.log.some((e) => e[0] === 'exit'), 'mirror.exit', 6000);
    assert.deepEqual(sink.log.filter((e) => e[0] === 'exit'), [['exit', 'w1', 'p1', null]]);
    await pty.dispose();
  });
});

// ------------------------------------------------------------------------------------------------
// The real hub and server with the facade: a fake extension window over /vscode
// ------------------------------------------------------------------------------------------------

describe('ptyFacade with the VS Code hub', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-facade-'));
  after(() => fs.rmSync(tmp, { recursive: true, force: true }));

  async function stack() {
    const config = loadConfig({ env: { ...process.env, TERMPOCKET_HOME: path.join(tmp, `home-${crypto.randomBytes(4).toString('hex')}`), TERMPOCKET_PORT: '0', TERMPOCKET_HOST: '127.0.0.1' } });
    const registry = createPhoneRegistry();
    const svc = fakeSvc({ registry });
    const pty = createPtyFacade({ svc, registry, log: quietLog, windowName: (w) => (w === 'w-ext' ? 'my-project' : '') });
    const hub = createVscodeHub({ log: quietLog, registry, pty, version: VERSION, callTimeoutMs: 2000 });
    const server = createAgentServer({ config, log: quietLog, registry, handlerSets: [pty, hub], authTimeoutMs: 2000 });
    const { port } = await server.listen(0, '127.0.0.1');
    svc.connect();
    return {
      config,
      svc,
      pty,
      port,
      async close() {
        await server.close();
        await hub.dispose();
        await pty.dispose();
      },
    };
  }

  /** A JSON-RPC peer over a WebSocket that records events and requests (as the fake extension does). */
  function peer(url) {
    return new Promise((resolve, reject) => {
      const ws = new WebSocket(url);
      let id = 0;
      const waiting = new Map();
      const events = [];
      const p = {
        ws,
        events,
        handler: null,
        request(m, params = {}) {
          return new Promise((res, rej) => {
            const n = ++id;
            waiting.set(n, (msg) => (msg.ok ? res(msg.r) : rej(Object.assign(new Error(msg.e), { code: msg.code }))));
            ws.send(JSON.stringify({ t: 'req', id: n, m, p: params }));
          });
        },
        notify(ev, params) {
          ws.send(JSON.stringify({ t: 'evt', ev, p: params }));
        },
        close() {
          ws.close();
          return new Promise((r) => ws.once('close', r));
        },
      };
      ws.on('message', (d) => {
        const msg = JSON.parse(String(d));
        if (msg.t === 'res' && waiting.has(msg.id)) {
          waiting.get(msg.id)(msg);
          waiting.delete(msg.id);
        } else if (msg.t === 'evt' || msg.t === 'req') {
          events.push(msg);
          if (msg.t === 'req') {
            Promise.resolve()
              .then(() => p.handler?.(msg.m, msg.p))
              .then(
                (r) => ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: r ?? null })),
                (err) => ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: err.message })),
              );
          }
        }
      });
      ws.once('open', () => resolve(p));
      ws.once('error', reject);
    });
  }

  async function extension(port, token, windowId) {
    const ext = await peer(`ws://127.0.0.1:${port}/vscode`);
    const cn = crypto.randomBytes(32).toString('base64url');
    const ch = await ext.request('hello.challenge', { nonce: cn });
    assert.equal(ch.proof, agentProof(token, cn, ch.nonce));
    await ext.request('hello', { proof: extensionProof(token, cn, ch.nonce), windowId, name: 'my-project', folders: ['C:\\p'], vscodeVersion: '1.145.0', pid: 1 });
    ext.handler = async (m) => (m === 'mirror.open' ? { tid: 'vt1' } : null);
    return ext;
  }

  test('extension pty.create: the reply, then mirror.open, then mirror.data; input, resize, closed', async () => {
    const st = await stack();
    try {
      const ext = await extension(st.port, st.config.token, 'w-ext');
      const s = await ext.request('pty.create', { title: 'From VS Code', cols: 100, rows: 30 });
      assert.deepEqual(s.mirror, { windowId: 'w-ext' });
      const create = st.svc.calls.find((c) => c.m === 'pty.create');
      assert.equal(create.p.vscodeWindowId, 'w-ext');
      assert.equal(create.client.id, 'vs:w-ext');
      const open = await waitFor(() => ext.events.find((e) => e.t === 'req' && e.m === 'mirror.open'), 'mirror.open');
      assert.equal(open.p.session.id, s.id);
      assert.deepEqual(open.p.session.mirror, { windowId: 'w-ext' });
      assert.equal(open.p.buffer, `buffer of ${s.id}`);

      st.svc.toPseudo('vs:w-ext', 'pty.data', { id: s.id, d: 'hello', seq: 5 });
      const data = await waitFor(() => ext.events.find((e) => e.ev === 'mirror.data'), 'mirror.data');
      assert.deepEqual(data.p, { ptyId: s.id, d: 'hello' });
      assert.ok(ext.events.indexOf(open) < ext.events.indexOf(data));

      ext.notify('mirror.input', { ptyId: s.id, d: 'dir\r' });
      ext.notify('mirror.resize', { ptyId: s.id, cols: 70, rows: 20 });
      await waitFor(() => st.svc.calls.some((c) => c.m === 'pty.claimSize'), 'claimSize');
      assert.ok(st.svc.calls.some((c) => c.m === 'pty.input' && c.p.d === 'dir\r' && c.client.id === 'vs:w-ext'));

      // Events for a terminal this window does not show are ignored.
      ext.notify('mirror.closed', { ptyId: 'p99999' });
      ext.notify('mirror.closed', { ptyId: s.id });
      await waitFor(() => st.svc.calls.some((c) => c.m === 'pty.kill' && c.p.id === s.id), 'kill');
      assert.ok(st.svc.sent.some((x) => x.op === 'pty.mirror' && x.id === s.id && x.windowId === null));
      assert.ok(!st.svc.calls.some((c) => c.m === 'pty.kill' && c.p.id === 'p99999'));
      await delay(30);
      assert.ok(!ext.events.some((e) => e.ev === 'mirror.exit'), 'no mirror.exit after mirror.closed');

      // The window goes away: its pseudo client is closed at the services.
      await ext.close();
      await waitFor(() => st.svc.closed.includes('vs:w-ext'), 'client.closed for the window');
    } finally {
      await st.close();
    }
  });

  test('mirror.rebind from a reconnecting window', async () => {
    const st = await stack();
    try {
      st.svc.sessions.set('p7', session('p7', { mirrorWindowId: 'w-ext' }));
      st.svc.sessions.set('p8', session('p8'));
      st.svc.changed();
      const ext = await extension(st.port, st.config.token, 'w-ext');
      const r = await ext.request('mirror.rebind', { ptyIds: ['p7', 'p8', 'p9'] });
      assert.deepEqual(
        r.sessions.map((x) => [x.ptyId, x.ok, x.gone]),
        [
          ['p7', true, undefined],
          ['p8', false, false],
          ['p9', false, true],
        ],
      );
      assert.equal(r.sessions[0].buffer, 'buffer of p7');
      st.svc.toPseudo('vs:w-ext', 'pty.data', { id: 'p7', d: 'after rebind' });
      await waitFor(() => ext.events.find((e) => e.ev === 'mirror.data' && e.p.d === 'after rebind'), 'mirror.data');
      await ext.close();
    } finally {
      await st.close();
    }
  });
});
