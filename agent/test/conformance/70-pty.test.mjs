// Conformance 70: terminals of a workspace (PROTOCOL.md §10.11): pty.create {ws}, pty.list {ws},
// Session.ws, pty.assign, Recent's terminals.live, and links that survive an engine restart (a real PTY host
// on a test-only pipe keeps the terminal; tp-svc keeps the link). Skips with a message when the runner
// cannot start a terminal (e.g. a macOS runner without a usable PTY).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, IS_WIN, rpc, samePath, SKIP, startStack, waitFor } from './lib.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';

describe('70 terminals of a workspace', { skip: SKIP }, () => {
  let stack;
  let a;
  let ws;
  let root;
  let noPty = null;
  let first = null;

  before(async () => {
    stack = await startStack({ ptyHost: true });
    const dir = path.join(stack.work, 'proj');
    fs.mkdirSync(path.join(dir, 'sub'), { recursive: true });
    root = fs.realpathSync.native(dir);
    a = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    ws = (await a.call('workspace.open', { path: dir })).ws;
    try {
      first = await a.call('pty.create', { ws, shell: SHELL, cols: 80, rows: 24 });
    } catch (err) {
      noPty = err.message;
      console.log(`# 70: no terminal can be started on this runner (${err.message}); skipping`);
    }
  });
  after(closeAll);

  const live = async () => (await a.call('workspace.recent', {})).find((e) => e.ws === ws)?.terminals?.live;

  test('pty.create {ws}: runs in the first root, carries ws, also in the first pty.changed', async (t) => {
    if (noPty) return t.skip(noPty);
    assert.ok(samePath(first.cwd, root), `${first.cwd} vs ${root}`);
    assert.equal(first.ws, ws);
    const ch = await a.waitEvent('pty.changed', (p) => p.sessions.some((s) => s.id === first.id));
    assert.equal(ch.p.sessions.find((s) => s.id === first.id).ws, ws, 'never listed without its folder');
    await waitFor(async () => (await live()) === 1, 10_000, 'terminals.live = 1');
  });

  test('pty.create {ws, cwd:"sub"} runs in root/sub; pty.list {ws} lists only linked terminals', async (t) => {
    if (noPty) return t.skip(noPty);
    const sub = await a.call('pty.create', { ws, cwd: 'sub', shell: SHELL });
    assert.ok(samePath(sub.cwd, path.join(root, 'sub')), sub.cwd);
    assert.equal(sub.ws, ws);
    const plain = await a.call('pty.create', { cwd: root, shell: SHELL });
    assert.equal(plain.ws, null);
    const mine = (await a.call('pty.list', { ws })).map((s) => s.id);
    assert.ok(mine.includes(first.id) && mine.includes(sub.id) && !mine.includes(plain.id), JSON.stringify(mine));
    const all = await a.call('pty.list', {});
    assert.equal(all.find((s) => s.id === plain.id).ws, null);

    // Move out of the folder.
    const moved = await a.call('pty.assign', { id: sub.id, ws: null });
    assert.equal(moved.ws, null);
    assert.ok(!(await a.call('pty.list', { ws })).some((s) => s.id === sub.id));
    await a.call('pty.kill', { id: sub.id });
    await a.call('pty.kill', { id: plain.id });
  });

  test('an exited terminal stays in its folder; Recent counts running ones only', async (t) => {
    if (noPty) return t.skip(noPty);
    const s = await a.call('pty.create', { ws, shell: SHELL });
    await waitFor(async () => (await live()) === 2, 10_000, 'terminals.live = 2');
    await a.call('pty.attach', { id: s.id });
    await a.call('pty.input', { id: s.id, d: 'exit\r' });
    await a.waitEvent('pty.exit', (p) => p.id === s.id, 15_000);
    await waitFor(async () => (await live()) === 1, 10_000, 'terminals.live back to 1');
    const listed = (await a.call('pty.list', { ws })).find((x) => x.id === s.id);
    assert.ok(listed, 'still listed under its folder');
    assert.equal(listed.exited, true);
    assert.equal(listed.ws, ws);
    await a.call('pty.kill', { id: s.id });
  });

  test('after an engine restart (same tp-svc) the link survives', { timeout: 120_000 }, async (t) => {
    if (noPty) return t.skip(noPty);
    // Without the detached PTY host the terminals live in the engine and end with it: nothing to keep.
    if (/pty host unavailable/.test(stack.engineLog)) return t.skip('the PTY host did not start on this runner; terminals ran inside the engine');
    await stack.restartEngine();
    const c = await rpc(stack.port, stack.token, { device: 'Conformance C' });
    const s = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === first.id), 15_000, 'the terminal under its folder');
    assert.equal(s.ws, ws);
    assert.equal(s.createdAt, first.createdAt);
    assert.equal(s.exited, false);
    await c.call('pty.kill', { id: first.id });
  });
});
