// Conformance 20: workspace.* (PROTOCOL.md §10.7): identity, Recent, rooms.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import { execSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, IS_WIN, rejectsWith, rpc, samePath, SKIP, startStack, wsId } from './lib.mjs';

/** The 8.3 short form of a Windows path, or null when the volume has no short names. */
function shortPathOf(p) {
  if (!IS_WIN) return null;
  try {
    const out = execSync(`for %I in ("${p}") do @echo %~sI`, { shell: 'cmd.exe', encoding: 'utf8', windowsHide: true }).trim();
    return out && !samePath(out, p) && fs.existsSync(out) ? out : null;
  } catch {
    return null;
  }
}

describe('20 workspaces', { skip: SKIP }, () => {
  let stack;
  let a;
  let b;
  let dirA;
  let dirB;
  let realA;
  before(async () => {
    stack = await startStack();
    // A name long enough to get an 8.3 short name on Windows.
    dirA = path.join(stack.work, 'Project Alpha Long Name');
    dirB = path.join(stack.work, 'beta');
    fs.mkdirSync(dirA, { recursive: true });
    fs.mkdirSync(dirB, { recursive: true });
    realA = fs.realpathSync.native(dirA);
    a = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    b = await rpc(stack.port, stack.token, { device: 'Conformance B' });
  });
  after(closeAll);

  test('open: ws id, canonical folder, not a git repository', async () => {
    const info = await a.call('workspace.open', { path: dirA });
    assert.equal(info.ws, wsId(stack.machineId, [realA]));
    assert.match(info.ws, /^[0-9a-f]{16}$/);
    assert.equal(info.id, info.ws);
    assert.equal(info.machineId, stack.machineId);
    assert.equal(info.name, path.basename(realA));
    assert.equal(info.roots.length, 1);
    assert.ok(samePath(info.roots[0], realA), `${info.roots[0]} vs ${realA}`);
    assert.equal(info.folders.length, 1);
    assert.ok(samePath(info.folders[0].path, realA), `${info.folders[0].path} vs ${realA}`);
    assert.equal(info.folders[0].name, path.basename(realA));
    assert.equal(info.isGit, false);
    assert.equal(info.missing, false);
    assert.equal(info.activeFile, null);
    assert.ok(Number.isFinite(info.lastOpened) && info.lastOpened > 0);
  });

  test('the same folder spelled differently gives the same ws', async () => {
    const ws = wsId(stack.machineId, [realA]);
    const spellings = [dirA + path.sep, `${dirA}${path.sep}.`, realA, { roots: [dirA] }];
    if (IS_WIN) {
      spellings.push(realA.toUpperCase(), realA.toLowerCase(), realA.replace(/\\/g, '/'));
      const short = shortPathOf(realA);
      if (short) spellings.push(short);
      else console.log('# 20: no 8.3 short name for the test folder; that case is skipped');
    }
    if (process.platform === 'darwin' && realA.startsWith('/private/var/')) spellings.push(realA.slice('/private'.length));
    for (const s of spellings) {
      const p = typeof s === 'string' ? { path: s } : s;
      const info = await a.call('workspace.open', p);
      assert.equal(info.ws, ws, `workspace.open ${JSON.stringify(p)}`);
    }
  });

  test('open refuses files, missing folders and bad params', async () => {
    fs.writeFileSync(path.join(stack.work, 'file.txt'), 'x');
    await rejectsWith(a.call('workspace.open', { path: path.join(stack.work, 'file.txt') }), 'E_NOTDIR');
    await rejectsWith(a.call('workspace.open', { path: path.join(stack.work, 'no-such-folder') }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(a.call('workspace.open', {}), 'E_BADPARAM');
  });

  test('recent: newest first, with the devices that have it open; other sockets hear about it', async () => {
    const before = b.eventsOf('workspace.changed', (p) => p.reason === 'recent').length;
    const infoB = await a.call('workspace.open', { path: dirB });
    await b.waitEvent('workspace.changed', () => b.eventsOf('workspace.changed', (p) => p.reason === 'recent').length > before);
    const infoA = await a.call('workspace.info', { ws: wsId(stack.machineId, [realA]) });
    const recent = await a.call('workspace.recent', {});
    assert.ok(Array.isArray(recent));
    assert.equal(recent[0].ws, infoB.ws, 'the last opened first');
    const ea = recent.find((e) => e.ws === infoA.ws);
    assert.ok(ea, 'A is still in Recent');
    assert.ok(recent.indexOf(ea) > 0);
    const eb = recent[0];
    assert.equal(eb.name, 'beta');
    assert.equal(eb.machineId, stack.machineId);
    assert.equal(eb.missing, false);
    assert.ok(Array.isArray(eb.roots) && samePath(eb.roots[0], fs.realpathSync.native(dirB)));
    assert.ok(Array.isArray(eb.openOn) && eb.openOn.some((o) => o.device === 'Conformance A'), JSON.stringify(eb.openOn));
    assert.ok(eb.openOn.every((o) => typeof o.via === 'string' && Number.isFinite(o.since)));
    assert.equal(typeof eb.terminals?.live, 'number');
    assert.ok(!eb.openOn.some((o) => o.device === 'Conformance B'), 'B never opened it');
    assert.equal((await a.call('workspace.recent', { max: 1 })).length, 1);
  });

  test('close leaves the room; resolve does not join it', async () => {
    const ws = wsId(stack.machineId, [fs.realpathSync.native(dirB)]);
    assert.equal(await a.call('workspace.close', { ws }), true);
    const r = await b.call('workspace.resolve', { ws });
    assert.equal(r.ws, ws);
    assert.ok(samePath(r.roots[0], fs.realpathSync.native(dirB)));
    const entry = (await a.call('workspace.recent', {})).find((e) => e.ws === ws);
    assert.ok(entry);
    assert.ok(!entry.openOn.some((o) => o.device === 'Conformance A' || o.device === 'Conformance B'), JSON.stringify(entry.openOn));
  });

  test('forget removes it from Recent; unknown ws → E_NOWS; a malformed ws → E_BADPARAM', async () => {
    const ws = wsId(stack.machineId, [fs.realpathSync.native(dirB)]);
    const before = b.eventsOf('workspace.changed', (p) => p.reason === 'recent').length;
    assert.equal(await a.call('workspace.forget', { ws }), true);
    await b.waitEvent('workspace.changed', () => b.eventsOf('workspace.changed', (p) => p.reason === 'recent').length > before);
    assert.ok(!(await a.call('workspace.recent', {})).some((e) => e.ws === ws));
    await rejectsWith(a.call('workspace.info', { ws: '0123456789abcdef' }), 'E_NOWS', /unknown workspace/);
    await rejectsWith(a.call('workspace.resolve', { ws: '0123456789abcdef' }), 'E_NOWS');
    await rejectsWith(a.call('workspace.info', { ws: 'ABCDEF0123456789' }), 'E_BADPARAM');
    await rejectsWith(a.call('workspace.info', { ws: '../../x' }), 'E_BADPARAM');
  });
});
