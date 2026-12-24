// Conformance 28: the machine's focus (PROTOCOL.md §10.7, feature wsFocus; the Mirror). workspace.focus {ws, origin?}
// sets "the folder everyone works in on this PC"; every client hears workspace.focus (in the folder's room or not),
// once per change; focusing the same folder again writes and sends nothing; workspace.focused reads it back, also
// after a restart (rev keeps growing); forgetting the focused folder clears it (ws null).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, delay, rejectsWith, rpc, SKIP, startStack } from './lib.mjs';

/** Long enough for an event that would have been sent to arrive (the services run inside the front door). */
const QUIET_MS = 700;

describe('28 focus', { skip: SKIP }, () => {
  let stack;
  let a;
  let b;
  let c;
  let one;
  let two;
  const origin = 'focusA_0123456789';

  /** The workspace.focus events client `x` has received so far. */
  const focusEvents = (x) => x.eventsOf('workspace.focus');

  before(async () => {
    stack = await startStack();
    for (const name of ['one', 'two']) fs.mkdirSync(path.join(stack.work, name), { recursive: true });
    a = await rpc(stack.port, stack.token, { device: 'Focus A' });
    b = await rpc(stack.port, stack.token, { device: 'Focus B' }); // opens no folder: in no room
    one = (await a.call('workspace.open', { path: path.join(stack.work, 'one') })).ws;
    two = (await a.call('workspace.open', { path: path.join(stack.work, 'two') })).ws;
  });
  after(closeAll);

  test('auth features include wsFocus; nothing is focused yet', async () => {
    assert.ok(a.info.features.includes('wsFocus'), JSON.stringify(a.info.features));
    assert.equal(await b.call('workspace.focused', {}), null);
  });

  test('workspace.focus from a reaches b (in no room) and a itself, with the Focus as payload', async () => {
    const f = await a.call('workspace.focus', { ws: one, origin });
    assert.equal(f.ws, one);
    assert.equal(f.rev, 1);
    assert.ok(Number.isFinite(f.at) && f.at > 0);
    assert.equal(typeof f.by.deviceId, 'string');
    assert.deepEqual(f.by, { client: a.clientId, device: 'Focus A', deviceId: f.by.deviceId, via: 'direct', origin });
    const ev = await b.waitEvent('workspace.focus', (p) => p.rev === f.rev);
    assert.deepEqual(ev.p, f);
    const own = await a.waitEvent('workspace.focus', (p) => p.rev === f.rev);
    assert.deepEqual(own.p, f);
    assert.deepEqual(await b.call('workspace.focused', {}), f);
  });

  test('the same folder again: the same Focus, and no event', async () => {
    const f = await b.call('workspace.focused', {});
    const seen = [focusEvents(a).length, focusEvents(b).length];
    assert.deepEqual(await a.call('workspace.focus', { ws: one, origin }), f);
    assert.deepEqual(await b.call('workspace.focus', { ws: one }), f, 'from another client too');
    await delay(QUIET_MS);
    assert.deepEqual([focusEvents(a).length, focusEvents(b).length], seen);
  });

  test('another folder: rev + 1, by its caller; an invalid origin is left out', async () => {
    const f = await b.call('workspace.focus', { ws: two, origin: 'bad origin!' });
    assert.equal(f.ws, two);
    assert.equal(f.rev, 2);
    assert.equal(f.by.client, b.clientId);
    assert.equal(f.by.device, 'Focus B');
    assert.equal('origin' in f.by, false);
    const ev = await a.waitEvent('workspace.focus', (p) => p.rev === 2);
    assert.deepEqual(ev.p, f);
  });

  test('a folder that is not a known workspace: E_BADPARAM / E_NOWS, and the focus stays', async () => {
    const f = await a.call('workspace.focused', {});
    await rejectsWith(a.call('workspace.focus', {}), 'E_BADPARAM');
    await rejectsWith(a.call('workspace.focus', { ws: '../../x' }), 'E_BADPARAM');
    await rejectsWith(a.call('workspace.focus', { ws: '0123456789abcdef' }), 'E_NOWS');
    assert.deepEqual(await a.call('workspace.focused', {}), f);
  });

  test('workspace.focused survives a restart, and rev keeps growing', { timeout: 120_000 }, async () => {
    const before = await a.call('workspace.focused', {});
    await stack.restartAll();
    c = await rpc(stack.port, stack.token, { device: 'Focus C' });
    assert.ok(c.info.features.includes('wsFocus'));
    assert.deepEqual(await c.call('workspace.focused', {}), before);
    const f = await c.call('workspace.focus', { ws: one });
    assert.equal(f.ws, one);
    assert.equal(f.rev, before.rev + 1);
  });

  test('forgetting the focused folder clears the focus for everyone (ws null)', async () => {
    const d = await rpc(stack.port, stack.token, { device: 'Focus D' }); // in no room
    const now = await d.call('workspace.focused', {});
    assert.equal(now.ws, one);
    // Another folder forgotten: the focus stays, nothing is sent.
    assert.equal(await c.call('workspace.forget', { ws: two }), true);
    await delay(QUIET_MS);
    assert.equal(focusEvents(d).length, 0);
    assert.deepEqual(await d.call('workspace.focused', {}), now);
    // The focused one.
    assert.equal(await c.call('workspace.forget', { ws: one }), true);
    const ev = await d.waitEvent('workspace.focus', (p) => p.ws === null);
    assert.equal(ev.p.rev, now.rev + 1);
    assert.equal(ev.p.by.client, c.clientId);
    assert.ok(Number.isFinite(ev.p.at));
    assert.deepEqual(await d.call('workspace.focused', {}), ev.p);
    // The folder is still known (its state stays): it can have the focus again.
    const again = await d.call('workspace.focus', { ws: one });
    assert.equal(again.rev, now.rev + 2);
    assert.equal(again.by.client, d.clientId);
  });
});
