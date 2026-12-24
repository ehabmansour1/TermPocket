// Conformance 70: terminals of a workspace (PROTOCOL.md §10.11) through the whole M5 stack:
//   test ──/ws──► engine (ptyFacade.js) ──svc pipe──► tp-svc (pty.*) ──pipe v2──► termpocket-ptyd
// pty.create {ws}, pty.list {ws}, Session.ws, pty.assign, Recent's terminals.live, and terminals and links
// that survive an engine restart and a tp-svc restart (ptyd keeps the terminal, tp-svc keeps the link).
// Needs TERMPOCKET_TEST_SVC_BIN and TERMPOCKET_TEST_PTYD_BIN.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, IS_WIN, requireCap, rpc, samePath, SKIP_PTYD, startStack, waitFor } from './lib.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
/** A command whose output differs from its echo (so the echoed command line never matches). */
const echoCmd = (a, b) => (IS_WIN ? `echo ${a}^${b}\r` : `echo ${a}''${b}\r`);

describe('70 terminals of a workspace', { skip: SKIP_PTYD }, () => {
  let stack;
  let a;
  let ws;
  let root;
  let first = null;

  before(async () => {
    stack = await startStack({ ptyd: true });
    const dir = path.join(stack.work, 'proj');
    fs.mkdirSync(path.join(dir, 'sub'), { recursive: true });
    root = fs.realpathSync.native(dir);
    a = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    assert.ok(a.info.features.includes('pty2'), 'the stack runs termpocket-ptyd');
    ws = (await a.call('workspace.open', { path: dir })).ws;
    first = await a.call('pty.create', { ws, shell: SHELL, cols: 80, rows: 24 });
  });
  after(closeAll);

  const live = async (c = a) => (await c.call('workspace.recent', {})).find((e) => e.ws === ws)?.terminals?.live;
  /** The scrollback of a terminal as a fresh attach sees it (the pre-M5 reply shape, no viewer). */
  const buffer = async (c, id) => (await c.call('pty.attach', { id })).buffer;

  test('pty.create {ws}: runs in the first root, carries ws, also in the first pty.changed', async () => {
    assert.ok(samePath(first.cwd, root), `${first.cwd} vs ${root}`);
    assert.equal(first.ws, ws);
    assert.ok(Number.isInteger(first.pid) && first.pid > 0, `pid ${first.pid}`);
    assert.equal(first.exited, false);
    assert.match(first.uid ?? '', /^[0-9a-f]{32}$/, 'Session.uid (§10.17)');
    const ch = await a.waitEvent('pty.changed', (p) => p.sessions.some((s) => s.id === first.id));
    assert.equal(ch.p.sessions.find((s) => s.id === first.id).ws, ws, 'never listed without its folder');
    await waitFor(async () => (await live()) === 1, 10_000, 'terminals.live = 1');
  });

  test('pty.create {ws, cwd:"sub"} runs in root/sub; pty.list {ws} lists only linked terminals', async () => {
    const sub = await a.call('pty.create', { ws, cwd: 'sub', shell: SHELL });
    assert.ok(samePath(sub.cwd, path.join(root, 'sub')), sub.cwd);
    assert.equal(sub.ws, ws);
    const plain = await a.call('pty.create', { cwd: root, shell: SHELL });
    assert.equal(plain.ws, null);
    await waitFor(async () => (await a.call('pty.list', {})).some((s) => s.id === plain.id), 10_000, 'the engine cache lists it');
    const mine = (await a.call('pty.list', { ws })).map((s) => s.id);
    assert.ok(mine.includes(first.id) && mine.includes(sub.id) && !mine.includes(plain.id), JSON.stringify(mine));
    const all = await a.call('pty.list', {});
    assert.equal(all.find((s) => s.id === plain.id).ws, null);

    // Move out of the folder.
    const moved = await a.call('pty.assign', { id: sub.id, ws: null });
    assert.equal(moved.ws, null);
    await waitFor(async () => !(await a.call('pty.list', { ws })).some((s) => s.id === sub.id), 10_000, 'moved out');
    await a.call('pty.kill', { id: sub.id });
    await a.call('pty.kill', { id: plain.id });
  });

  test('input and output; an exited terminal stays in its folder; Recent counts running ones only', async () => {
    const s = await a.call('pty.create', { ws, shell: SHELL });
    await waitFor(async () => (await live()) === 2, 10_000, 'terminals.live = 2');
    await a.call('pty.attach', { id: s.id });
    await a.call('pty.input', { id: s.id, d: echoCmd('he', 'llo') });
    await waitFor(() => a.eventsOf('pty.data', (p) => p.id === s.id).map((e) => e.p.d).join('').includes('hello'), 15_000, 'echo output');
    await a.call('pty.input', { id: s.id, d: 'exit\r' });
    await a.waitEvent('pty.exit', (p) => p.id === s.id, 15_000);
    await waitFor(async () => (await live()) === 1, 10_000, 'terminals.live back to 1');
    const listed = await waitFor(async () => (await a.call('pty.list', { ws })).find((x) => x.id === s.id && x.exited), 10_000, 'listed as exited');
    assert.equal(listed.ws, ws);
    await assert.rejects(a.call('pty.input', { id: s.id, d: 'x' }), /session has exited/);
    await a.call('pty.kill', { id: s.id });
  });

  test('after an engine restart (same tp-svc) the terminal and its link survive', { timeout: 120_000 }, async (t) => {
    // Architecture: no separate services process on the rust target (node-only.json); the target-neutral twin
    // "front door restart → ptyd terminals and links survive" below covers it there.
    if (requireCap(t, 'separateSvcProcess', '70-pty.test.mjs::after an engine restart (same tp-svc) the terminal and its link survive')) return;
    await a.call('pty.attach', { id: first.id });
    await a.call('pty.input', { id: first.id, d: echoCmd('be', 'fore-engine') });
    await waitFor(async () => (await buffer(a, first.id)).includes('before-engine'), 15_000, 'output before the restart');
    await stack.restartEngine();
    const c = await rpc(stack.port, stack.token, { device: 'Conformance C' });
    const s = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === first.id), 15_000, 'the terminal under its folder');
    assert.equal(s.ws, ws);
    assert.equal(s.createdAt, first.createdAt);
    assert.equal(s.uid, first.uid);
    assert.equal(s.exited, false);
    assert.match(await buffer(c, first.id), /before-engine/);
    a = c;
  });

  // The target-neutral twin of the engine-restart case (m67 §11.4, WP7): the whole front door restarts (node:
  // tp-svc/tp-door and Node; rust: the one process); ptyd keeps the terminal, the link comes back from disk.
  test('front door restart → ptyd terminals and links survive', { timeout: 180_000 }, async () => {
    const pidsBefore = stack.ptydInfos().map((x) => x.info.pid);
    assert.equal(pidsBefore.length, 1, 'one ptyd for this stack');
    await a.call('pty.attach', { id: first.id });
    await a.call('pty.input', { id: first.id, d: echoCmd('be', 'fore-door') });
    await waitFor(async () => (await buffer(a, first.id)).includes('before-door'), 15_000, 'output before the restart');
    await stack.restartFrontDoor();
    const c = await rpc(stack.port, stack.token, { device: 'Conformance F' });
    assert.ok(c.info.features.includes('pty2'), 'the restarted front door reached ptyd (startStack waited for pty2)');
    assert.deepEqual(stack.ptydInfos().map((x) => x.info.pid), pidsBefore, 'the same ptyd process');
    const s = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === first.id), 30_000, 'the terminal under its folder');
    assert.equal(s.ws, ws, 'the link survived');
    assert.equal(s.createdAt, first.createdAt);
    assert.equal(s.uid, first.uid);
    assert.equal(s.exited, false);
    await c.call('pty.attach', { id: first.id });
    assert.match(await buffer(c, first.id), /before-door/);
    await c.call('pty.input', { id: first.id, d: echoCmd('af', 'ter-door') });
    await waitFor(() => c.eventsOf('pty.data', (p) => p.id === first.id).map((e) => e.p.d).join('').includes('after-door'), 15_000, 'input after the restart');
    a = c;
  });

  test('after a tp-svc restart the terminal (ptyd lives on) and its link survive', { timeout: 180_000 }, async () => {
    const pidsBefore = stack.ptydInfos().map((x) => x.info.pid);
    assert.equal(pidsBefore.length, 1, 'one ptyd for this stack');
    await a.call('pty.input', { id: first.id, d: echoCmd('be', 'fore-svc') });
    await waitFor(async () => (await buffer(a, first.id)).includes('before-svc'), 15_000, 'output before the restart');
    await stack.restartAll();
    const c = await rpc(stack.port, stack.token, { device: 'Conformance D' });
    assert.ok(c.info.features.includes('pty2'));
    assert.deepEqual(stack.ptydInfos().map((x) => x.info.pid), pidsBefore, 'the same ptyd process');
    const s = await waitFor(async () => (await c.call('pty.list', { ws })).find((x) => x.id === first.id), 30_000, 'the terminal under its folder');
    assert.equal(s.ws, ws, 'tp-svc kept the link');
    assert.equal(s.createdAt, first.createdAt);
    assert.equal(s.exited, false);
    await waitFor(async () => (await live(c)) === 1, 10_000, 'terminals.live = 1 after the restart');
    await c.call('pty.attach', { id: first.id });
    assert.match(await buffer(c, first.id), /before-svc/);
    await c.call('pty.input', { id: first.id, d: echoCmd('af', 'ter-svc') });
    await waitFor(() => c.eventsOf('pty.data', (p) => p.id === first.id).map((e) => e.p.d).join('').includes('after-svc'), 15_000, 'input after the restart');
    await c.call('pty.kill', { id: first.id });
    await waitFor(async () => !(await c.call('pty.list', {})).some((x) => x.id === first.id), 10_000, 'removed');
  });
});
