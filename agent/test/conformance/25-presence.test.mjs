// Conformance 25: presence (PROTOCOL.md §10.7, M3 D15). tp-services pushes workspace.changed {reason:"recent"}
// (coalesced to one per second) when a room gains or loses a device or a terminal is linked or unlinked, and
// workspace.recent lists openOn once per device ({device, deviceId, via, since}) and terminals {live, attention}.
// The terminal part skips when the runner cannot start a terminal (as 70-pty).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, delay, IS_WIN, rpc, SKIP, startStack, waitFor } from './lib.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
/** A presence push arrives within this time (1 s coalescing plus the pipe and the socket). */
const PUSH_MS = 3000;
/** A killed terminal is unlinked when its exit is reported: by the PTY, or after the engine's 3 s fallback. */
const EXIT_MS = 10_000;

describe('25 presence', { skip: SKIP }, () => {
  let stack;
  let a;
  let b;
  let ws;

  /** Pushes without `ws` that client `c` has received so far. */
  const pushes = (c) => c.eventsOf('workspace.changed', (p) => p.reason === 'recent' && p.ws === undefined).length;
  /** Resolves when `c` received a push after `before` pushes. */
  const nextPush = (c, before, what, ms = PUSH_MS) => waitFor(() => pushes(c) > before, ms, `a presence push (${what})`);
  const entry = async () => (await a.call('workspace.recent', {})).find((e) => e.ws === ws);
  const devicesOf = (e) => (e?.openOn ?? []).map((o) => o.device);
  /** Lets pending pushes (1 s coalescing) arrive, so the next count starts clean. */
  const settle = () => delay(1500);

  before(async () => {
    stack = await startStack();
    const dir = path.join(stack.work, 'shared');
    fs.mkdirSync(dir, { recursive: true });
    a = await rpc(stack.port, stack.token, { device: 'Presence A' });
    b = await rpc(stack.port, stack.token, { device: 'Presence B' });
    ws = (await a.call('workspace.open', { path: dir })).ws;
    await settle();
  });
  after(closeAll);

  test('openOn: one entry per device with deviceId, via and since', async () => {
    const e = await entry();
    assert.ok(e, 'the folder is in Recent');
    assert.deepEqual(devicesOf(e), ['Presence A']);
    const [me] = e.openOn;
    assert.equal(typeof me.deviceId, 'string');
    assert.equal(typeof me.via, 'string');
    assert.ok(Number.isFinite(me.since) && me.since > 0);
    assert.equal(typeof e.terminals.live, 'number');
    assert.equal(e.terminals.attention, 0);
  });

  test('another client opening the folder pushes, and shows up in openOn', async () => {
    const before = pushes(a);
    await b.call('workspace.open', { path: path.join(stack.work, 'shared') });
    await nextPush(a, before, 'B opened the folder');
    const e = await entry();
    assert.deepEqual(devicesOf(e).sort(), ['Presence A', 'Presence B'], JSON.stringify(e.openOn));
    const mine = e.openOn.find((o) => o.device === 'Presence B');
    assert.equal(typeof mine.deviceId, 'string');
    assert.ok(Number.isFinite(mine.since));
    // Several calls in the folder do not add B twice.
    await b.call('workspace.info', { ws });
    await b.call('state.get', { ws });
    assert.equal((await entry()).openOn.filter((o) => o.device === 'Presence B').length, 1);
    await settle();
  });

  test('joining a room without opening the folder also pushes (presence, not Recent order)', async () => {
    await b.call('workspace.close', { ws });
    await settle();
    const before = pushes(a);
    await b.call('workspace.info', { ws });
    await nextPush(a, before, 'B joined through workspace.info');
    assert.ok(devicesOf(await entry()).includes('Presence B'));
    await settle();
  });

  test('closing the folder pushes, and openOn no longer has that device', async () => {
    const before = pushes(a);
    assert.equal(await b.call('workspace.close', { ws }), true);
    await nextPush(a, before, 'B closed the folder');
    assert.deepEqual(devicesOf(await entry()), ['Presence A']);
    await settle();
  });

  test('a client whose socket closes leaves openOn with a push', async () => {
    const c = await rpc(stack.port, stack.token, { device: 'Presence C' });
    await c.call('workspace.info', { ws });
    await waitFor(async () => devicesOf(await entry()).includes('Presence C'), PUSH_MS, 'C in openOn');
    await settle();
    const before = pushes(a);
    await c.close();
    await nextPush(a, before, 'C disconnected');
    await waitFor(async () => !devicesOf(await entry()).includes('Presence C'), PUSH_MS, 'C gone from openOn');
    await settle();
  });

  test('pty.create {ws}: terminals.live counts it, with a push', async (t) => {
    const before = pushes(a);
    let s;
    try {
      s = await a.call('pty.create', { ws, shell: SHELL, cols: 80, rows: 24 });
    } catch (err) {
      return t.skip(`no terminal can be started on this runner (${err.message})`);
    }
    try {
      await nextPush(a, before, 'a terminal was linked');
      await waitFor(async () => (await entry())?.terminals?.live === 1, PUSH_MS, 'terminals.live = 1');
      assert.equal((await entry()).terminals.attention, 0);
      await settle();
      const again = pushes(a);
      await a.call('pty.kill', { id: s.id });
      s = null;
      await nextPush(a, again, 'the terminal was unlinked', EXIT_MS);
      await waitFor(async () => (await entry())?.terminals?.live === 0, EXIT_MS, 'terminals.live = 0');
    } finally {
      if (s) await a.call('pty.kill', { id: s.id }).catch(() => {});
    }
  });
});
