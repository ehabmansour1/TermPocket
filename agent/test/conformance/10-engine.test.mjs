// Conformance 10: the engine in front of tp-svc: dynamic features, clientId, error codes through /ws,
// and what happens when the services go away.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, rejectsWith, requireCap, rpc, SKIP, startStack, SVC_FEATURES } from './lib.mjs';

describe('10 engine forwarding', { skip: SKIP }, () => {
  let stack;
  let c;
  let ws;
  before(async () => {
    stack = await startStack();
    c = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    const dir = path.join(stack.work, 'proj');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'a.txt'), 'alpha\n');
    ws = (await c.call('workspace.open', { path: dir })).ws;
  });
  after(closeAll);

  test('auth lists the services features and a clientId', () => {
    for (const f of SVC_FEATURES) assert.ok(c.info.features.includes(f), `feature ${f}`);
    for (const f of ['pty', 'vscode']) assert.ok(c.info.features.includes(f), `feature ${f}`);
    assert.match(c.info.clientId, /^c\d+$/);
    assert.equal(c.info.machineId, stack.machineId);
  });

  test('errors carry their code through the engine', async () => {
    const bad = await rejectsWith(c.call('fs.read', { path: 'a.txt' }), 'E_BADPARAM', /missing or invalid parameter: ws/);
    assert.equal(bad.frame.data, undefined, 'data only when the code has some');
    await rejectsWith(c.call('fs.read', { ws: 'not-a-ws-id', path: 'a.txt' }), 'E_BADPARAM', /parameter: ws/);
    await rejectsWith(c.call('fs.read', { ws, path: 'missing.txt' }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(c.call('fs.nope', { ws }), 'E_NOMETHOD', /unknown method/);
    // A namespace the engine does not forward: the engine's own message, no code.
    const other = await c.frame('nope.nope', {});
    assert.equal(other.ok, false);
    assert.equal(other.e, 'unknown method: nope.nope');
    assert.equal(other.code, undefined);
    // A successful forwarded call.
    const r = await c.call('fs.read', { ws, path: 'a.txt' });
    assert.equal(r.content, 'alpha\n');
  });

  test('tp-svc goes away: features.changed without fs, then E_NOSVC', async (t) => {
    // Architecture: no separate services process on the rust target (node-only.json).
    if (requireCap(t, 'separateSvcProcess', '10-engine.test.mjs::tp-svc goes away: features.changed without fs, then E_NOSVC')) return;
    const watcher = await rpc(stack.port, stack.token, { device: 'Conformance B' });
    await stack.killSvc();
    const ev = await watcher.waitEvent('features.changed', (p) => Array.isArray(p.features) && !p.features.includes('fs'), 15_000);
    for (const f of SVC_FEATURES) assert.ok(!ev.p.features.includes(f), `no ${f}`);
    assert.ok(ev.p.features.includes('pty'));
    await rejectsWith(c.call('fs.roots', {}), 'E_NOSVC', /file services are starting/);
    const fresh = await rpc(stack.port, stack.token);
    assert.ok(!fresh.info.features.includes('fs'));
  });
});
