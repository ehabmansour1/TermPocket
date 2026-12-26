// The editor window's part of "Update by itself" (apps/desktop/ui/updates.js): right before an update
// installs by itself, the host asks every editor window (tp-update-backup, a round number) to back up its
// unsaved editors; the window answers update_backed_up {id, ok}, and ok is true only when every unsaved
// editor is backed up. With ok false the host does not install (src-tauri/src/updater.rs editors_safe).
// No DOM: window and the workbench are small stand-ins.
import test from 'node:test';
import assert from 'node:assert/strict';

import { installUpdates } from '../../apps/desktop/ui/updates.js';

globalThis.window = globalThis.window || { addEventListener() {} };

/** installUpdates with stand-ins: the listeners it registered and the commands it sent. */
function page(backup) {
  const listeners = new Map();
  const calls = [];
  const wb = {
    status: { add: () => ({ set() {} }) },
    commands: { register() {} },
    notify() {},
  };
  const invoke = async (cmd, args) => {
    calls.push([cmd, args]);
    if (cmd === 'update_status') return { state: 'idle', current: '2.4.0', install: true };
    return null;
  };
  const listen = async (event, fn) => {
    listeners.set(event, fn);
    return () => {};
  };
  installUpdates({ wb, invoke, listen, ...(backup ? { backup } : {}) });
  return { listeners, calls };
}

/** Fires tp-update-backup with `id` and returns the update_backed_up answers. */
async function ask(p, id) {
  const fn = p.listeners.get('tp-update-backup');
  assert.equal(typeof fn, 'function', 'the window listens to tp-update-backup');
  await fn(id);
  return p.calls.filter(([cmd]) => cmd === 'update_backed_up').map(([, args]) => args);
}

test('every unsaved editor backed up: the window answers ok', async () => {
  let asked = 0;
  const p = page(async () => { asked += 1; return true; });
  assert.deepEqual(await ask(p, 3), [{ id: 3, ok: true }]);
  assert.equal(asked, 1, 'the window backed up once');
});

test('an editor that could not be backed up: the window answers not ok', async () => {
  assert.deepEqual(await ask(page(async () => false), 4), [{ id: 4, ok: false }]);
  assert.deepEqual(await ask(page(async () => { throw new Error('the PC cannot be reached'); }), 5), [{ id: 5, ok: false }]);
  assert.deepEqual(await ask(page(async () => 'yes'), 6), [{ id: 6, ok: false }], 'only true counts');
});

test('a window without a backup function never says ok', async () => {
  assert.deepEqual(await ask(page(null), 7), [{ id: 7, ok: false }]);
});

test('a round number that is not a whole number gets no answer', async () => {
  let asked = 0;
  const p = page(async () => { asked += 1; return true; });
  assert.deepEqual(await ask(p, '8'), []);
  assert.deepEqual(await ask(p, 1.5), []);
  assert.deepEqual(await ask(p, null), []);
  assert.equal(asked, 0, 'nothing was backed up');
});
