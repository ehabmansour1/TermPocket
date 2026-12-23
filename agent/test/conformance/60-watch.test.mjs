// Conformance 60: fs.changed from the native watcher (PROTOCOL.md §10.8), routed only to the sockets that
// have the workspace open. Timeouts are generous (FSEvents on macOS coalesces for seconds); a coalesced
// `overflow` event counts as seeing the change.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, delay, rpc, samePath, SKIP, startStack } from './lib.mjs';

describe('60 watching', { skip: SKIP }, () => {
  let stack;
  let a;
  let b;
  let ws;
  let root;

  before(async () => {
    stack = await startStack();
    const dir = path.join(stack.work, 'watched');
    fs.mkdirSync(dir, { recursive: true });
    root = fs.realpathSync.native(dir);
    a = await rpc(stack.port, stack.token, { device: 'Watcher' });
    b = await rpc(stack.port, stack.token, { device: 'Bystander' });
    ws = (await a.call('workspace.open', { path: dir })).ws;
    const w = await a.call('fs.watch', { ws });
    assert.deepEqual(w, { watching: true, mode: 'native' });
    await delay(500); // let the watcher settle (FSEvents starts asynchronously)
  });
  after(closeAll);

  /**
   * Wait for an fs.changed on `a` that mentions `file`, or an overflow. Only the path is asserted: FSEvents
   * reports cumulative flags (a removal can still carry "created"), so the kind is not reliable there.
   */
  const seen = (file) =>
    a.waitEvent('fs.changed', (p) => p.ws === ws && (p.overflow === true || (p.changes || []).some((c) => samePath(c.path, file))), 10_000);

  test('create, modify and delete a file → fs.changed with that path', { timeout: 60_000 }, async () => {
    const file = path.join(root, 'w.txt');
    fs.writeFileSync(file, 'one');
    const created = await seen(file);
    assert.equal(created.p.ws, ws);
    if (!created.p.overflow) assert.ok(created.p.changes.length <= 200);

    // Let the (coalesced, up to 1 s) events of the previous step arrive before forgetting them, so the
    // next wait is answered by the next change, not by a late event of this one.
    const settle = async () => {
      await delay(1500);
      checked.push(...a.eventsOf('fs.changed'));
      a.events.length = 0;
    };
    const checked = [];
    await settle();
    fs.appendFileSync(file, ' two');
    await seen(file);

    await settle();
    fs.rmSync(file);
    await seen(file);

    for (const e of [...checked, ...a.eventsOf('fs.changed')]) {
      assert.ok(Array.isArray(e.p.changes));
      for (const c of e.p.changes) assert.ok(['created', 'changed', 'deleted', 'any'].includes(c.kind), c.kind);
    }
  });

  test('a socket that never opened the workspace gets no fs.changed', async () => {
    fs.writeFileSync(path.join(root, 'second.txt'), 'x');
    await seen(path.join(root, 'second.txt'));
    await delay(500);
    assert.deepEqual(b.eventsOf('fs.changed'), []);
  });

  test('after workspace.close the socket gets nothing more', async () => {
    await delay(1500); // events of the previous test that were still coalescing
    await a.call('workspace.close', { ws });
    a.events.length = 0;
    fs.writeFileSync(path.join(root, 'third.txt'), 'x');
    await delay(2500);
    assert.deepEqual(a.eventsOf('fs.changed', (p) => p.ws === ws), []);
  });
});
