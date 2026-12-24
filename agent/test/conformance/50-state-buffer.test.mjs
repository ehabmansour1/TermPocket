// Conformance 50: state.* and buffer.* (PROTOCOL.md §10.10): two sockets on one workspace, events with
// `by`, limits, and persistence across a restart of both processes.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, rejectsWith, rpc, samePath, SKIP, startStack } from './lib.mjs';

describe('50 state and unsaved buffers', { skip: SKIP }, () => {
  let stack;
  let a;
  let b;
  let ws;
  let root;
  const editorsA = { v: 1, tabs: [{ path: 'C:/x/a.ts' }], active: null };
  const editorsB = { v: 1, tabs: [{ path: 'C:/x/b.ts', preview: true }], active: 'b' };

  before(async () => {
    stack = await startStack();
    const dir = path.join(stack.work, 'proj');
    fs.mkdirSync(dir, { recursive: true });
    fs.writeFileSync(path.join(dir, 'a.txt'), 'on disk\n');
    root = fs.realpathSync.native(dir);
    a = await rpc(stack.port, stack.token, { device: 'Device A' });
    b = await rpc(stack.port, stack.token, { device: 'Device B' });
    ws = (await a.call('workspace.open', { path: dir })).ws;
    await b.call('workspace.info', { ws }); // b joins the room too
  });
  after(closeAll);

  test('a new workspace has rev 0 and an empty document', async () => {
    assert.deepEqual(await a.call('state.get', { ws }), { rev: 0, doc: {} });
  });

  test('state.patch: rev, state.changed with by.client / by.device and the values to every member', async () => {
    const r = await a.call('state.patch', { ws, set: { editors: editorsA } });
    assert.deepEqual(r, { rev: 1 });
    const ev = await b.waitEvent('state.changed', (p) => p.rev === 1);
    const by = { client: a.clientId, device: 'Device A' };
    assert.deepEqual(ev.p, { ws, rev: 1, keys: ['editors'], by, values: { editors: editorsA }, deleted: [] });
    // The sender gets it too (it recognises itself by by.client).
    const own = await a.waitEvent('state.changed', (p) => p.rev === 1);
    assert.equal(own.p.by.client, a.clientId);
    assert.deepEqual(await b.call('state.get', { ws }), { rev: 1, doc: { editors: editorsA } });
  });

  test('the last writer wins per key; del; key rules; 1 MiB', async () => {
    await a.call('state.patch', { ws, set: { viewState: { k: { line: 1, column: 1, scrollTop: 0, at: 1 } } } });
    const r = await b.call('state.patch', { ws, set: { editors: editorsB } });
    assert.equal(r.rev, 3);
    const got = await a.call('state.get', { ws });
    assert.equal(got.rev, 3);
    assert.deepEqual(got.doc.editors, editorsB);
    assert.ok(got.doc.viewState, 'other keys are kept');
    const ev = await a.waitEvent('state.changed', (p) => p.rev === 3);
    assert.deepEqual(ev.p.by, { client: b.clientId, device: 'Device B' });

    assert.deepEqual(await a.call('state.patch', { ws, del: ['viewState'] }), { rev: 4 });
    assert.equal((await a.call('state.get', { ws })).doc.viewState, undefined);
    const del = await b.waitEvent('state.changed', (p) => p.rev === 4);
    assert.deepEqual([del.p.keys, del.p.values, del.p.deleted], [['viewState'], {}, ['viewState']]);

    await rejectsWith(a.call('state.patch', { ws, set: { '1bad': 1 } }), 'E_BADPARAM');
    await rejectsWith(a.call('state.patch', { ws }), 'E_BADPARAM');
    await rejectsWith(a.call('state.patch', { ws, set: { big: 'x'.repeat(1.1 * 1024 * 1024) } }), 'E_TOOBIG', /too large/);
    assert.equal((await a.call('state.get', { ws })).rev, 4, 'a refused patch changes nothing');

    // Values over 32 KiB: state.changed carries neither values nor deleted (the clients read the document).
    assert.deepEqual(await a.call('state.patch', { ws, set: { notes: 'n'.repeat(40 * 1024) } }), { rev: 5 });
    const big = await b.waitEvent('state.changed', (p) => p.rev === 5);
    assert.deepEqual(big.p.keys, ['notes']);
    assert.equal('values' in big.p, false);
    assert.equal('deleted' in big.p, false);
  });

  test('buffer.put / list / get / drop, with device and origin, and buffer.changed', async () => {
    const origin = 'originA_0123456789';
    const disk = await a.call('fs.read', { ws, path: 'a.txt' });
    const put = await a.call('buffer.put', { ws, path: 'a.txt', baseHash: disk.hash, content: 'unsaved edit\n', origin });
    assert.ok(samePath(put.path, path.join(root, 'a.txt')));
    assert.ok(Number.isFinite(put.savedAt) && put.savedAt > 0);
    const ev = await b.waitEvent('buffer.changed', (p) => p.op === 'put');
    assert.equal(ev.p.ws, ws);
    assert.ok(samePath(ev.p.path, path.join(root, 'a.txt')));
    assert.equal(ev.p.device, 'Device A');
    assert.deepEqual(ev.p.by, { client: a.clientId, device: 'Device A' });
    assert.equal(ev.p.savedAt, put.savedAt);

    const list = await b.call('buffer.list', { ws });
    assert.equal(list.length, 1);
    assert.ok(samePath(list[0].path, path.join(root, 'a.txt')));
    assert.equal(list[0].baseHash, disk.hash);
    assert.equal(list[0].device, 'Device A');
    assert.equal(list[0].origin, origin);
    assert.equal(list[0].savedAt, put.savedAt);
    assert.equal(typeof list[0].size, 'number');
    assert.equal(list[0].content, undefined, 'list carries no content');

    const got = await b.call('buffer.get', { ws, path: 'a.txt' });
    assert.equal(got.content, 'unsaved edit\n');
    assert.equal(got.baseHash, disk.hash);
    assert.equal(got.origin, origin);
    assert.equal(got.device, 'Device A');

    // A new file (baseHash null), and an invalid origin stored as "".
    await b.call('buffer.put', { ws, path: 'new.txt', baseHash: null, content: 'draft', origin: 'bad origin!' });
    const nb = await a.call('buffer.get', { ws, path: 'new.txt' });
    assert.equal(nb.baseHash, null);
    assert.equal(nb.origin, '');
    assert.equal(nb.device, 'Device B');
    assert.equal((await a.call('buffer.list', { ws })).length, 2);

    assert.equal(await a.call('buffer.drop', { ws, path: 'a.txt' }), true);
    await b.waitEvent('buffer.changed', (p) => p.op === 'drop');
    await rejectsWith(a.call('buffer.get', { ws, path: 'a.txt' }), 'E_NOTFOUND');
    assert.equal(await a.call('buffer.drop', { ws, path: 'a.txt' }), true, 'dropping nothing is fine');
    await rejectsWith(a.call('buffer.put', { ws, path: 'big.txt', baseHash: null, content: 'x'.repeat(4 * 1024 * 1024 + 10) }), 'E_TOOBIG');
  });

  // restartAll restarts the front door (one process since m67 WP7 Phase C); the name is the test's id.
  test('state and buffers survive a restart of tp-svc and the engine', { timeout: 120_000 }, async () => {
    const before = await a.call('state.get', { ws });
    await stack.restartAll();
    const c = await rpc(stack.port, stack.token, { device: 'Device C' });
    const after = await c.call('state.get', { ws });
    assert.deepEqual(after, before);
    const list = await c.call('buffer.list', { ws });
    assert.deepEqual(list.map((x) => path.basename(x.path)), ['new.txt']);
    assert.equal((await c.call('buffer.get', { ws, path: 'new.txt' })).content, 'draft');
    assert.ok((await c.call('workspace.recent', {})).some((e) => e.ws === ws), 'Recent survives too');
  });
});
