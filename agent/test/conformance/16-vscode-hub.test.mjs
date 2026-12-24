// Conformance 16 (M7, m67-spec §11.4): the /vscode hub, black-box — the mutual challenge (the front door proves the
// token first) and the old raw-token hello, legacy pairing off (/vscode for this PC only), a window replacing
// its older connection (4409), vsc.windows / vsc.event, vsc.call relayed to the window and back (errors,
// disconnect, timeout through the knob), mirror.open / mirror.rebind / mirror.closed with termpocket-ptyd, and
// clipboard.info (format names only).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';

import {
  closeAll,
  IS_WIN,
  localPeer,
  requireCap,
  SKIP,
  SKIP_PTYD,
  startStack,
  vscodeWindow,
  waitFor,
  wsPeer,
} from './lib.mjs';

const FILE = '16-vscode-hub.test.mjs';
const LEGACY_OFF = 'legacy pairing turned off';
const NONCE = 'N'.repeat(43);
const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';

/** Answers of a scripted window: echo → p, fail → an error, slow → no answer at all. */
function windowAnswers(m, p) {
  if (m === 'echo') return { echoed: p };
  if (m === 'fail') throw new Error('nope from the window');
  if (m === 'slow') return undefined;
  if (m === 'mirror.open') return { tid: `t-${p?.session?.id}` };
  return null;
}

describe('16 vscode hub', { skip: SKIP }, () => {
  let stack;
  let phone;
  let version;
  before(async () => {
    stack = await startStack();
    phone = await localPeer(stack);
    version = phone.info.version;
  });
  after(closeAll);

  test('hello.challenge: the front door proves the token first; hello with a proof; vsc.windows', async () => {
    const before = phone.events.length;
    const { peer, res } = await vscodeWindow(stack.port, stack.token, 'w-16-a', { name: 'proj-a', folders: [IS_WIN ? 'E:\\proj-a' : '/proj-a'], onRequest: windowAnswers });
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.deepEqual(res.r, { version });
    const list = await phone.ok('vsc.windows', {});
    const row = list.find((w) => w.windowId === 'w-16-a');
    assert.ok(row, JSON.stringify(list));
    assert.deepEqual(Object.keys(row).sort(), ['connectedAt', 'focused', 'folders', 'name', 'vscodeVersion', 'windowId']);
    assert.equal(row.name, 'proj-a');
    assert.deepEqual(row.folders, [IS_WIN ? 'E:\\proj-a' : '/proj-a']);
    assert.equal(row.vscodeVersion, '1.145.0');
    assert.equal(row.focused, false);
    assert.ok(Number.isInteger(row.connectedAt));
    // Phones hear about it.
    await waitFor(() => phone.events.slice(before).find((e) => e.ev === 'vsc.windows' && e.p.windows.some((w) => w.windowId === 'w-16-a')), 10_000, 'vsc.windows');
    // window.update changes the row (an internal event: no vsc.event); other events reach phones as vsc.event.
    peer.notify('window.update', { name: 'proj-a2', focused: true });
    await waitFor(async () => (await phone.ok('vsc.windows', {})).find((w) => w.windowId === 'w-16-a')?.name === 'proj-a2', 10_000, 'the renamed window');
    peer.notify('custom.thing', { x: 1 });
    const ev = await phone.waitEvent('vsc.event', (p) => p.windowId === 'w-16-a');
    assert.deepEqual(ev, { windowId: 'w-16-a', ev: 'custom.thing', p: { x: 1 } });
    assert.ok(!phone.events.some((e) => e.ev === 'vsc.event' && e.p.ev === 'window.update'));
    // The window's own requests: unknown methods are refused, the socket stays.
    const nope = await peer.req('nope.nope', {});
    assert.deepEqual({ ok: nope.ok, e: nope.e }, { ok: false, e: 'unknown method: nope.nope' });
    await peer.close();
    await waitFor(async () => !(await phone.ok('vsc.windows', {})).some((w) => w.windowId === 'w-16-a'), 10_000, 'the window gone from the list');
  });

  test('challenge errors: bad nonce, second challenge, bad proof, no windowId', async () => {
    const short = await wsPeer(stack.port, { path: '/vscode' });
    const r1 = await short.req('hello.challenge', { nonce: 'short' });
    assert.deepEqual(r1, { t: 'res', id: 1, ok: false, e: 'hello.challenge: nonce required' });
    assert.deepEqual(await short.closed, { code: 4401, reason: 'unauthorized' });

    const twice = await wsPeer(stack.port, { path: '/vscode' });
    assert.equal((await twice.req('hello.challenge', { nonce: NONCE })).ok, true);
    const again = await twice.req('hello.challenge', { nonce: NONCE });
    assert.deepEqual({ ok: again.ok, e: again.e }, { ok: false, e: 'first message must be hello' });
    assert.deepEqual(await twice.closed, { code: 4401, reason: 'unauthorized' });

    const bad = await wsPeer(stack.port, { path: '/vscode' });
    const ch = await bad.req('hello.challenge', { nonce: NONCE });
    assert.equal(ch.ok, true);
    assert.match(ch.r.nonce, /^[A-Za-z0-9_-]{43}$/);
    assert.match(ch.r.proof, /^[A-Za-z0-9_-]{43}$/);
    const r2 = await bad.req('hello', { proof: 'x'.repeat(43), windowId: 'w-bad' });
    assert.deepEqual({ ok: r2.ok, e: r2.e }, { ok: false, e: 'bad token' });
    assert.deepEqual(await bad.closed, { code: 4401, reason: 'bad token' });
    // The raw token after a challenge is not enough: the proof is required.
    const raw = await wsPeer(stack.port, { path: '/vscode' });
    await raw.req('hello.challenge', { nonce: NONCE });
    const r3 = await raw.req('hello', { token: stack.token, windowId: 'w-bad' });
    assert.equal(r3.e, 'bad token');
    assert.deepEqual(await raw.closed, { code: 4401, reason: 'bad token' });

    const { peer, res } = await vscodeWindow(stack.port, stack.token, '');
    assert.deepEqual({ ok: res.ok, e: res.e }, { ok: false, e: 'hello: windowId required' });
    assert.deepEqual(await peer.closed, { code: 4401, reason: 'bad hello' });
  });

  test('older extensions: hello with the raw token', async () => {
    const old = await wsPeer(stack.port, { path: '/vscode' });
    const r = await old.req('hello', { token: stack.token, windowId: 'w-16-old', name: 'old', folders: [], vscodeVersion: '1.90.0' });
    assert.equal(r.ok, true, JSON.stringify(r));
    assert.deepEqual(r.r, { version });
    assert.ok((await phone.ok('vsc.windows', {})).some((w) => w.windowId === 'w-16-old' && w.vscodeVersion === '1.90.0'));
    await old.close();
    const wrong = await wsPeer(stack.port, { path: '/vscode', headers: { 'X-Forwarded-For': '198.51.100.60' } });
    const r2 = await wrong.req('hello', { token: 'not-the-token', windowId: 'w-16-old' });
    assert.equal(r2.e, 'bad token');
    assert.deepEqual(await wrong.closed, { code: 4401, reason: 'bad token' });
  });

  test('the same windowId replaces the older connection (4409)', async () => {
    const first = await vscodeWindow(stack.port, stack.token, 'w-16-r', { name: 'first' });
    assert.equal(first.res.ok, true);
    const second = await vscodeWindow(stack.port, stack.token, 'w-16-r', { name: 'second' });
    assert.equal(second.res.ok, true);
    assert.deepEqual(await first.peer.closed, { code: 4409, reason: 'replaced by a new connection' });
    const rows = (await phone.ok('vsc.windows', {})).filter((w) => w.windowId === 'w-16-r');
    assert.deepEqual(rows.map((w) => w.name), ['second']);
    await second.peer.close();
  });

  test('vsc.call: relayed to the window and back; errors; the window goes away mid-call', async () => {
    const { peer } = await vscodeWindow(stack.port, stack.token, 'w-16-c', { onRequest: windowAnswers });
    const seen = [];
    peer.ws.on('message', (d) => {
      try {
        const m = JSON.parse(String(d));
        if (m.t === 'req') seen.push(m);
      } catch {
        /* not JSON */
      }
    });
    assert.deepEqual(await phone.ok('vsc.call', { windowId: 'w-16-c', m: 'echo', p: { a: [1, 'two'] } }), { echoed: { a: [1, 'two'] } });
    assert.deepEqual(await phone.ok('vsc.call', { windowId: 'w-16-c', m: 'echo' }), { echoed: {} }, 'p defaults to {}');
    assert.equal(seen.at(-1).m, 'echo');
    const fail = await phone.req('vsc.call', { windowId: 'w-16-c', m: 'fail' });
    assert.deepEqual({ ok: fail.ok, e: fail.e }, { ok: false, e: 'nope from the window' });
    const missing = await phone.req('vsc.call', { windowId: 'w-16-none', m: 'echo' });
    assert.deepEqual({ ok: missing.ok, e: missing.e }, { ok: false, e: 'vscode window not connected' });
    const noM = await phone.req('vsc.call', { windowId: 'w-16-c' });
    assert.deepEqual({ ok: noM.ok, e: noM.e }, { ok: false, e: 'm (method name) required' });
    const emptyM = await phone.req('vsc.call', { windowId: 'w-16-c', m: '' });
    assert.equal(emptyM.e, 'm (method name) required');
    // The window disconnects while a call waits for its answer.
    const pending = phone.req('vsc.call', { windowId: 'w-16-c', m: 'slow' });
    await waitFor(() => seen.some((m) => m.m === 'slow'), 10_000, 'the slow call at the window');
    await peer.close();
    const gone = await pending;
    assert.deepEqual({ ok: gone.ok, e: gone.e }, { ok: false, e: 'vscode window disconnected' });
  });

  test('clipboard.info answers format names only', { timeout: 120_000 }, async () => {
    const { peer } = await vscodeWindow(stack.port, stack.token, 'w-16-clip');
    // The first helper call may start the windows helper (seconds on a CI runner).
    const r = await peer.req('clipboard.info', {}, 90_000);
    if (r.ok) {
      assert.deepEqual(Object.keys(r.r).sort(), ['formats', 'restorable']);
      assert.ok(Array.isArray(r.r.formats) && r.r.formats.every((f) => typeof f === 'string'), JSON.stringify(r.r));
      assert.equal(typeof r.r.restorable, 'boolean');
    } else {
      assert.equal(typeof r.e, 'string');
      assert.ok(r.e.length > 0);
    }
    assert.equal(peer.ws.readyState, 1, 'the window stays connected');
    await peer.close();
  });

  test('legacy pairing off: /vscode is for this PC only; windows of other devices are closed', async () => {
    // A loopback socket with a .ts.net Host (a TCP forward): not this PC.
    const remote = await vscodeWindow(stack.port, stack.token, 'w-16-remote', { headers: { Host: 'pc.tailnet.ts.net' } });
    assert.equal(remote.res.ok, true, 'allowed while legacy pairing is on');
    const localWin = await vscodeWindow(stack.port, stack.token, 'w-16-local');
    try {
      const off = await phone.ok('devices.legacy', { enabled: false });
      assert.deepEqual(off, { enabled: false, closed: 1 });
      assert.deepEqual(await remote.peer.closed, { code: 4401, reason: LEGACY_OFF });
      const refused = await wsPeer(stack.port, { path: '/vscode', headers: { Host: 'pc.tailnet.ts.net' } });
      assert.deepEqual(await refused.closed, { code: 4401, reason: LEGACY_OFF });
      assert.deepEqual(refused.frames, []);
      assert.equal(localWin.peer.ws.readyState, 1, "this PC's window stays");
      const again = await vscodeWindow(stack.port, stack.token, 'w-16-local2');
      assert.equal(again.res.ok, true, 'this PC can still connect');
      await again.peer.close();
    } finally {
      assert.deepEqual(await phone.ok('devices.legacy', { enabled: true }), { enabled: true, closed: 0 });
    }
    const back = await vscodeWindow(stack.port, stack.token, 'w-16-remote', { headers: { Host: 'pc.tailnet.ts.net' } });
    assert.equal(back.res.ok, true);
    await back.peer.close();
    await localWin.peer.close();
  });

  test('the front door stops: windows are closed with 1001 "agent shutting down"', async () => {
    const { peer } = await vscodeWindow(stack.port, stack.token, 'w-16-stop');
    await stack.restartEngine();
    assert.deepEqual(await peer.closed, { code: 1001, reason: 'agent shutting down' });
    phone = await localPeer(stack);
  });
});

describe('16 vscode hub: vsc.call timeout (knob)', { skip: SKIP }, () => {
  after(closeAll);

  test('vsc.call: "vscode timeout" after the call timeout; windowId may be omitted with one window', async (t) => {
    if (requireCap(t, 'knobs', `${FILE}::vsc.call: "vscode timeout" after the call timeout; windowId may be omitted with one window`)) return;
    const stack = await startStack({ knobs: ['--test-vsc-call-timeout-ms', '300'] });
    const phone = await localPeer(stack);
    const { peer } = await vscodeWindow(stack.port, stack.token, 'w-16-only', { onRequest: windowAnswers });
    assert.deepEqual(await phone.ok('vsc.call', { m: 'echo', p: { one: true } }), { echoed: { one: true } });
    const t0 = Date.now();
    const slow = await phone.req('vsc.call', { m: 'slow' });
    assert.deepEqual({ ok: slow.ok, e: slow.e }, { ok: false, e: 'vscode timeout' });
    assert.ok(Date.now() - t0 < 10_000, 'the knob shortened the timeout');
    const second = await vscodeWindow(stack.port, stack.token, 'w-16-two');
    const ambiguous = await phone.req('vsc.call', { m: 'echo' });
    assert.deepEqual({ ok: ambiguous.ok, e: ambiguous.e }, { ok: false, e: 'vscode window not connected' }, 'two windows: windowId is required');
    await second.peer.close();
    await peer.close();
    await stack.close();
  });
});

describe('16 vscode hub: mirrors (termpocket-ptyd)', { skip: SKIP_PTYD }, () => {
  after(closeAll);

  test('mirror.open before use; mirror.rebind (own, another window, unknown); mirror.closed ends the terminal', { timeout: 120_000 }, async () => {
    const stack = await startStack({ ptyd: true });
    const phone = await localPeer(stack);
    const win = await vscodeWindow(stack.port, stack.token, 'w-16-m', { onRequest: windowAnswers });
    const s = await phone.ok('pty.create', { shell: SHELL, cols: 80, rows: 24, title: 'mirrored', vscodeWindowId: 'w-16-m' });
    const open = await win.peer.waitFrame((f) => f.t === 'req' && f.m === 'mirror.open' && f.p?.session?.id === s.id, 15_000, 'mirror.open');
    assert.equal(typeof open.p.buffer, 'string');
    await waitFor(async () => (await phone.ok('pty.list', {})).find((x) => x.id === s.id)?.mirror?.windowId === 'w-16-m', 15_000, 'listed as mirrored');
    // A terminal of a window that is not connected: refused.
    const noWin = await phone.req('pty.create', { shell: SHELL, vscodeWindowId: 'w-16-absent' });
    assert.deepEqual({ ok: noWin.ok, e: noWin.e }, { ok: false, e: 'vscode window not connected' });

    // The window reconnects (4409 for the old socket) and re-binds its terminal.
    const again = await vscodeWindow(stack.port, stack.token, 'w-16-m', { onRequest: windowAnswers });
    assert.deepEqual(await win.peer.closed, { code: 4409, reason: 'replaced by a new connection' });
    const rb = await again.peer.ok('mirror.rebind', { ptyIds: [s.id, 'no-such-terminal', s.id] });
    assert.equal(rb.sessions.length, 2, 'duplicates are dropped');
    assert.equal(rb.sessions[0].ptyId, s.id);
    assert.equal(rb.sessions[0].ok, true, JSON.stringify(rb.sessions[0]));
    assert.equal(rb.sessions[0].session.id, s.id);
    assert.equal(typeof rb.sessions[0].buffer, 'string');
    assert.deepEqual(rb.sessions[1], { ptyId: 'no-such-terminal', ok: false, gone: true, e: 'no such session' });
    assert.deepEqual(await again.peer.ok('mirror.rebind', {}), { sessions: [] });
    // Another window may not take it over.
    const other = await vscodeWindow(stack.port, stack.token, 'w-16-other', { onRequest: windowAnswers });
    const taken = await other.peer.ok('mirror.rebind', { ptyIds: [s.id] });
    assert.deepEqual(taken.sessions, [{ ptyId: s.id, ok: false, gone: false, e: 'shown in another VS Code window' }]);
    // The user closes the VS Code terminal: the terminal ends.
    again.peer.notify('mirror.closed', { ptyId: s.id });
    await waitFor(async () => {
      const x = (await phone.ok('pty.list', {})).find((y) => y.id === s.id);
      return !x || x.exited === true;
    }, 20_000, 'the terminal ended');
    await stack.close();
  });
});
