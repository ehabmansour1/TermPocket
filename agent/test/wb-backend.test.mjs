// The workbench's workspace source (web/js/wb/backend.js) and the folder helpers (folders.js), run
// in Node with a fake connection: `request` records every call, `on`/`emit` stand in for the
// agent's events. No agent, no DOM, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

import { createWorkspaceSource, terminalOfSession, callTimeout } from '../../web/js/wb/backend.js';
import { resolveSource, CAPS, gitReadOnly } from '../../web/js/wb/source.js';
import { cloneUrlProblem, parentFolder, joinFolder, pickRemoteFolder, cloneRepository, repoName } from '../../web/js/wb/folders.js';

const WS = '3f9a0c1d2e4b5a69';
const OTHER = '0123456789abcdef';
const ROOT = 'C:\\Users\\me\\proj';
const INFO = {
  ws: WS, id: WS, machineId: 'm1', name: 'proj', roots: [ROOT], folders: [{ name: 'proj', path: ROOT }],
  isGit: true, missing: false, activeFile: null, lastOpened: 1766400000000,
};

/** A fake Conn: answers from `answers[m]` (a value or a function of the params). */
function fakeConn(answers = {}) {
  const handlers = new Map();
  const calls = [];
  return {
    online: true,
    info: { hostname: 'DESKTOP-PC', clientId: 'c1', features: ['pty', 'fs', 'git', 'workspace', 'state', 'buffer'] },
    calls,
    request(m, p, opts) {
      calls.push({ m, p, opts });
      const a = answers[m];
      try {
        return Promise.resolve(typeof a === 'function' ? a(p) : a);
      } catch (err) {
        return Promise.reject(err);
      }
    },
    on(ev, fn) {
      if (!handlers.has(ev)) handlers.set(ev, new Set());
      handlers.get(ev).add(fn);
      return () => handlers.get(ev).delete(fn);
    },
    emit(ev, p) { for (const fn of [...(handlers.get(ev) || [])]) fn(p); },
    listeners: (ev) => (handlers.get(ev) ? handlers.get(ev).size : 0),
  };
}

function fakeHost(conn) {
  const host = {
    conn, vs: null, app: {}, S: () => undefined, W: () => {}, notify: () => {}, quickPick: async () => null,
    titles: 0, workspaceEvents: 0,
    renderTitle() { host.titles++; },
    emitWindow() {},
    emitWorkspace() { host.workspaceEvents++; },
  };
  return host;
}

const tick = () => new Promise((resolve) => { setImmediate(resolve); });

function folderSource(answers, extra = {}) {
  const conn = fakeConn(answers);
  const host = fakeHost(conn);
  const source = resolveSource(createWorkspaceSource({ name: 'DESKTOP-PC', info: INFO, device: 'DESKTOP-PC', ...extra }), host);
  return { conn, host, source };
}

test('wb-backend: a folder gives every capability, its ws as the window id, and all modules', () => {
  const { source } = folderSource({});
  for (const cap of [CAPS.PTY, CAPS.TERMINALS, CAPS.FS, CAPS.GIT, CAPS.DIAGNOSTICS, CAPS.STATE, CAPS.BUFFERS]) {
    assert.equal(source.can(cap), true, cap);
  }
  assert.equal(source.can(CAPS.VSCODE), false);
  assert.equal(source.windowId, WS);
  assert.equal(source.windowKey, `ws:${WS}`);
  assert.deepEqual(source.workspace.folders, [{ name: 'proj', path: ROOT }]);
  assert.equal(source.workspace.name, 'proj');
  assert.equal(source.info, INFO);
  assert.equal(source.modules, undefined, 'no module list: the shell loads all of C_MODULES');
  assert.deepEqual(source.views, []);
  assert.equal(source.device, 'DESKTOP-PC');
  assert.deepEqual(source.title(), { windows: false, center: 'proj — DESKTOP-PC' });
});

test('wb-backend: fs.* / git.* / buffer.* / workspace.info carry the ws, with per-method timeouts', async () => {
  const { conn, source } = folderSource({
    'fs.read': (p) => ({ path: p.path, content: 'x', hash: 'h' }),
    'workspace.info': INFO,
  });
  const r = await source.call('fs.read', { path: 'src/a.ts' });
  assert.equal(r.hash, 'h');
  await source.call('fs.search', { query: 'a' });
  await source.call('git.stage', { paths: ['a'] });
  await source.call('git.commit', { message: 'm' });
  await source.call('git.init');
  await source.call('buffer.put', { path: 'a', baseHash: null, content: 'c', origin: 'abcdefgh12345678' });
  await source.call('workspace.info', {});
  const got = conn.calls.filter((c) => c.m !== 'workspace.recent');
  assert.deepEqual(got.map((c) => c.m), ['fs.read', 'fs.search', 'git.stage', 'git.commit', 'git.init', 'buffer.put', 'workspace.info']);
  for (const c of got) assert.equal(c.p.ws, WS, `${c.m} carries ws`);
  assert.deepEqual(got[0].p, { path: 'src/a.ts', ws: WS });
  assert.equal(got[0].opts.timeout, 30000);
  assert.equal(got[1].opts.timeout, 25000);
  assert.equal(got[2].opts.timeout, 65000);
  assert.equal(got[3].opts.timeout, 45000);
  assert.equal(callTimeout('git.discard'), 65000);
  assert.equal(callTimeout('git.unstage'), 65000);
  for (const m of ['git.fetch', 'git.pull', 'git.push', 'git.sync']) assert.equal(callTimeout(m), 75000, m);
  assert.equal(callTimeout('git.log'), 40000);
  assert.equal(callTimeout('git.commitChanges'), 40000);
});

test('wb-backend: a ws in the params never overrides the folder\'s own', async () => {
  const { conn, source } = folderSource({ 'fs.list': {} });
  await source.call('fs.list', { path: 'x', ws: OTHER });
  assert.equal(conn.calls.find((c) => c.m === 'fs.list').p.ws, WS);
});

test('wb-backend: terminals.* map onto pty.* with the ws', async () => {
  const sessions = [
    { id: 't1', title: 'one', ws: WS, createdAt: 1 },
    { id: 't2', title: 'two', ws: OTHER, createdAt: 2 },
    { id: 't3', title: 'three', ws: null, createdAt: 3 },
  ];
  const { conn, source } = folderSource({
    'pty.list': (p) => (p && p.ws ? sessions.filter((s) => s.ws === p.ws) : sessions),
    'pty.create': (p) => ({ id: 't9', ...p }),
    'pty.assign': (p) => ({ id: p.id, ws: p.ws, title: 'two' }),
    'pty.kill': true,
    'workspace.recent': [{ ws: OTHER, name: 'other', roots: ['C:\\other'] }],
  });

  const list = await source.call('terminals.list');
  assert.deepEqual(conn.calls.find((c) => c.m === 'pty.list').p, { ws: WS });
  assert.deepEqual(list.map((t) => t.tid), ['t1']);
  assert.equal(list[0].ws, WS);

  const created = await source.call('terminals.create', { cwd: 'sub', name: 'build', cols: 100, rows: 30 });
  const create = conn.calls.find((c) => c.m === 'pty.create');
  assert.deepEqual(create.p, { ws: WS, cwd: 'sub', title: 'build', cols: 100, rows: 30 });
  assert.equal(create.opts.timeout, 25000);
  assert.equal(created.tid, 't9');

  const others = await source.call('terminals.others');
  assert.deepEqual(others.map((t) => [t.tid, t.ws, t.wsName]), [['t2', OTHER, 'other'], ['t3', null, null]]);
  assert.deepEqual(conn.calls.filter((c) => c.m === 'pty.list').pop().p, {});

  const moved = await source.call('terminals.assign', { tid: 't2' });
  assert.deepEqual(conn.calls.find((c) => c.m === 'pty.assign').p, { id: 't2', ws: WS });
  assert.equal(moved.ws, WS);

  await source.call('terminals.dispose', { tid: 't1' });
  assert.deepEqual(conn.calls.find((c) => c.m === 'pty.kill').p, { id: 't1' });
});

test('wb-backend: terminalOfSession keeps the session\'s ws', () => {
  assert.equal(terminalOfSession({ id: 'a', ws: WS }).ws, WS);
  assert.equal(terminalOfSession({ id: 'a' }).ws, null);
  assert.equal(terminalOfSession({ id: 'a', title: 'T' }).name, 'T');
});

test('wb-backend: terminalOfSession names a terminal by sessionLabel (user name > program title > shell)', () => {
  const prog = terminalOfSession({ id: 'p1', title: 'PowerShell', titleSet: false, programTitle: 'Fix Arabic', shell: 'powershell.exe', cwd: ROOT });
  assert.equal(prog.name, 'Fix Arabic');
  assert.equal(prog.userTitle, '');
  assert.equal(prog.titleSet, false);
  assert.equal(prog.programTitle, 'Fix Arabic');
  assert.equal(prog.tooltip, `Fix Arabic · powershell.exe · ${ROOT}`);
  const user = terminalOfSession({ id: 'p2', title: 'build', titleSet: true, programTitle: 'vim', shell: 'bash' });
  assert.equal(user.name, 'build', 'the user\'s name wins');
  assert.equal(user.userTitle, 'build');
  assert.equal(user.titleSet, true);
  // A host without the title fields: as before.
  const old = terminalOfSession({ id: 'p3', title: 'PowerShell', shell: 'powershell.exe' });
  assert.deepEqual([old.name, old.userTitle, old.titleSet, old.programTitle], ['PowerShell', '', false, null]);
  assert.equal(terminalOfSession({ id: 'p4', shell: 'cmd.exe' }).name, 'cmd.exe');
});

test('wb-backend: terminals.rename {reset:true} → pty.rename {id, reset:true}', async () => {
  for (const extra of [{}, { info: null }]) {
    const conn = fakeConn({ 'pty.rename': () => true });
    const source = resolveSource(createWorkspaceSource({ name: 'PC', info: INFO, device: 'PC', ...extra }), fakeHost(conn));
    await source.call('terminals.rename', { tid: 'p1', name: 'mine' });
    await source.call('terminals.rename', { tid: 'p1', reset: true });
    assert.deepEqual(conn.calls.filter((c) => c.m === 'pty.rename').map((c) => c.p),
      [{ id: 'p1', title: 'mine' }, { id: 'p1', reset: true }]);
  }
});

test('wb-backend: terminalOfSession carries the terminals v2 fields (PROTOCOL §10.17)', () => {
  const dormant = { endedAt: 1766400000000, reason: 'restart', restorable: true, lastCwd: ROOT, claude: true };
  const restored = { endedAt: 1766400000000, at: 1766400060000, reason: 'restart' };
  const size = { cols: 120, rows: 30, owner: { kind: 'client', clientId: 'c2', device: 'LAPTOP-B', deviceId: 'd2' } };
  const t = terminalOfSession({
    id: 'p3', title: 'claude', uid: 'a'.repeat(32), createdAt: 1, startedAt: 2, exited: true, exitCode: null,
    dormant, restored, size, profile: 'claude', busy: true,
  });
  assert.equal(t.uid, 'a'.repeat(32));
  assert.equal(t.startedAt, 2);
  assert.deepEqual(t.dormant, dormant);
  assert.deepEqual(t.restored, restored);
  assert.deepEqual(t.size, size);
  assert.equal(t.profile, 'claude');
  assert.equal(t.busy, true);
  assert.equal(t.exited, true, 'a dormant terminal is exited:true, exitCode:null on the wire');
  assert.equal(t.exitCode, null);
  // A pre-M5 session: the new fields are empty, never undefined.
  const old = terminalOfSession({ id: 'p1', title: 'x', createdAt: 1 });
  assert.deepEqual(
    [old.uid, old.startedAt, old.dormant, old.restored, old.size, old.profile, old.busy],
    [null, null, null, null, null, 'shell', false],
  );
});

test('wb-backend: terminals.restore / procs / policy and create {profile} map onto pty.*', async () => {
  const restoredSession = { id: 'p3', uid: 'b'.repeat(32), title: 'sh', exited: false, dormant: null, restored: { endedAt: 1, at: 2, reason: 'restart' } };
  const answers = {
    'pty.restore': () => restoredSession,
    'pty.procs': { busy: true, programs: ['ping.exe'], claude: null },
    'pty.policy': (p) => ({ restoreAfterRestart: (p && p.restoreAfterRestart) || 'all' }),
    'pty.create': (p) => ({ id: 'p9', ...p }),
  };
  for (const extra of [{}, { info: null }]) {
    const conn = fakeConn(answers);
    const source = resolveSource(createWorkspaceSource({ name: 'PC', info: INFO, device: 'PC', ...extra }), fakeHost(conn));
    const r = await source.call('terminals.restore', { tid: 'p3' });
    const restore = conn.calls.find((c) => c.m === 'pty.restore');
    assert.deepEqual(restore.p, { id: 'p3' });
    assert.ok(restore.opts.timeout >= 25000, 'restore waits as long as the engine (25 s)');
    assert.equal(r.tid, 'p3');
    assert.equal(r.dormant, null);
    assert.deepEqual(r.restored, restoredSession.restored);

    assert.deepEqual(await source.call('terminals.procs', { tid: 'p3' }), { busy: true, programs: ['ping.exe'], claude: null });
    assert.deepEqual(conn.calls.find((c) => c.m === 'pty.procs').p, { id: 'p3' });

    assert.deepEqual(await source.call('terminals.policy'), { restoreAfterRestart: 'all' });
    assert.deepEqual(await source.call('terminals.policy', { restoreAfterRestart: 'ask' }), { restoreAfterRestart: 'ask' });
    await source.call('terminals.policy', { restoreAfterRestart: 'bogus' });
    assert.deepEqual(conn.calls.filter((c) => c.m === 'pty.policy').map((c) => c.p), [{}, { restoreAfterRestart: 'ask' }, {}]);

    await source.call('terminals.create', { cwd: 'sub', cols: 132, rows: 40, profile: 'claude' });
    await source.call('terminals.create', { profile: 'other' });
    const creates = conn.calls.filter((c) => c.m === 'pty.create').map((c) => c.p);
    const ws = extra.info === null ? {} : { ws: WS };
    assert.deepEqual(creates[0], { ...ws, cwd: 'sub', cols: 132, rows: 40, profile: 'claude' });
    assert.deepEqual(creates[1], { ...ws }, 'only "claude" is passed on');

    // A shell from the "+" dropdown (pty.shells path) is passed on, trimmed; an empty one is not.
    await source.call('terminals.create', { shell: ' C:\\Program Files\\Git\\bin\\bash.exe ' });
    await source.call('terminals.create', { shell: '  ' });
    const more = conn.calls.filter((c) => c.m === 'pty.create').map((c) => c.p);
    assert.deepEqual(more[2], { ...ws, shell: 'C:\\Program Files\\Git\\bin\\bash.exe' });
    assert.deepEqual(more[3], { ...ws });
  }
});

test('wb-backend: terminals.changed carries dormant terminals', () => {
  const { conn, source } = folderSource({});
  const got = [];
  source.onEvent('terminals.changed', (p) => got.push(p));
  const dormant = { endedAt: 1, reason: 'crash', restorable: false, lastCwd: ROOT, claude: false };
  conn.emit('pty.changed', { sessions: [{ id: 'a', ws: WS, exited: true, exitCode: null, dormant }] });
  assert.deepEqual(got[0].terminals[0].dormant, dormant);
});

test('wb-backend: answered locally / unsupported', async () => {
  const { conn, source } = folderSource({});
  assert.deepEqual(await source.call('diagnostics.list'), []);
  assert.deepEqual(await source.call('commands.list'), []);
  assert.equal(await source.call('editor.active'), null);
  await assert.rejects(source.call('commands.run', { command: 'x' }), (err) => err.code === 'E_UNSUPPORTED');
  await assert.rejects(source.call('editor.open', { path: 'a' }), (err) => err.code === 'E_UNSUPPORTED');
  assert.deepEqual(conn.calls.filter((c) => c.m !== 'workspace.recent'), [], 'nothing reached the PC');
});

test('wb-backend: events are filtered by ws', async () => {
  const { conn, source } = folderSource({});
  const seen = [];
  for (const ev of ['fs.changed', 'git.changed', 'state.changed', 'buffer.changed', 'workspace.changed']) {
    source.onEvent(ev, (p, ws) => seen.push([ev, p.n, ws]));
  }
  conn.emit('fs.changed', { ws: OTHER, n: 1, changes: [] });
  conn.emit('fs.changed', { ws: WS, n: 2, changes: [] });
  conn.emit('git.changed', { ws: OTHER, n: 3 });
  conn.emit('git.changed', { ws: WS, n: 4 });
  conn.emit('state.changed', { ws: WS, n: 5, keys: [] });
  conn.emit('buffer.changed', { ws: OTHER, n: 6 });
  conn.emit('workspace.changed', { reason: 'other', n: 7 }); // no ws (and not Recent): for everybody
  assert.deepEqual(seen, [['fs.changed', 2, WS], ['git.changed', 4, WS], ['state.changed', 5, WS], ['workspace.changed', 7, WS]]);

  // diagnostics.changed / editor.changed never fire for a folder
  const off = source.onEvent('diagnostics.changed', () => assert.fail('must not fire'));
  conn.emit('diagnostics.changed', { ws: WS });
  off();
});

test('wb-backend: sync.* (Upload/Get, M4) is forwarded with the ws and its own timeouts', async () => {
  const { conn, source } = folderSource({
    'sync.status': { available: true, key: { state: 'set', kid: 'bdf301efdecf499b' }, server: { state: 'ok', push: true }, repos: [] },
    'sync.upload': { uploaded: [], skipped: [], objects: { sent: 0, reused: 0 }, bytes: 0, records: 0 },
    'sync.apply': { batch: null, group: null, applied: [], conflicts: [], skipped: [] },
    'sync.undo': { batch: 'b1', restored: [], refs: [] },
    'sync.import': { stream: 's1', files: 1, done: true },
    'sync.preview': { path: 'a', which: 'theirs', exists: true, content: 'x', binary: false, truncated: false },
    'sync.retract': { retracted: [] },
    'sync.dismiss': true,
  });
  const st = await source.call('sync.status', { refresh: true });
  assert.equal(st.key.state, 'set');
  await source.call('sync.upload', { all: true });
  await source.call('sync.apply', { stream: 's1', ws: OTHER });
  await source.call('sync.undo', {});
  await source.call('sync.import', { page: { v: 1 }, nonce: '0'.repeat(32) });
  await source.call('sync.preview', { stream: 's1', path: 'a' });
  await source.call('sync.retract', { paths: ['a'] });
  await source.call('sync.dismiss', { stream: 's1' });
  const got = conn.calls.filter((c) => c.m.startsWith('sync.'));
  assert.deepEqual(got.map((c) => c.m), ['sync.status', 'sync.upload', 'sync.apply', 'sync.undo', 'sync.import', 'sync.preview', 'sync.retract', 'sync.dismiss']);
  for (const c of got) assert.equal(c.p.ws, WS, `${c.m} carries the folder's ws`);
  assert.deepEqual(got[0].p, { refresh: true, ws: WS });
  const timeouts = Object.fromEntries(got.map((c) => [c.m, c.opts.timeout]));
  assert.deepEqual(timeouts, {
    'sync.status': 70000, 'sync.upload': 160000, 'sync.apply': 160000, 'sync.undo': 160000,
    'sync.import': 160000, 'sync.preview': 70000, 'sync.retract': 40000, 'sync.dismiss': 40000,
  });
  assert.equal(callTimeout('sync.export'), 40000);
  assert.equal(callTimeout('git.status'), 30000, 'other methods keep their timeouts');
});

test('wb-backend: sync.changed reaches room listeners only for its own ws', () => {
  const { conn, source } = folderSource({});
  const seen = [];
  source.onEvent('sync.changed', (p, ws) => seen.push([p.reason, ws]));
  conn.emit('sync.changed', { ws: OTHER, reason: 'upload' });
  conn.emit('sync.changed', { ws: WS, reason: 'incoming', down: 3 });
  conn.emit('sync.changed', { ws: OTHER, reason: 'apply' });
  assert.deepEqual(seen, [['incoming', WS]]);
});

test('wb-backend: terminals.changed comes from pty.changed, split into this folder and the others', () => {
  const { conn, source } = folderSource({});
  const got = [];
  source.onEvent('terminals.changed', (p, ws) => got.push({ p, ws }));
  conn.emit('pty.changed', { sessions: [{ id: 'a', ws: WS }, { id: 'b', ws: OTHER }, { id: 'c', ws: null }] });
  assert.equal(got.length, 1);
  assert.deepEqual(got[0].p.terminals.map((t) => t.tid), ['a']);
  assert.deepEqual(got[0].p.others.map((t) => t.tid), ['b', 'c']);
  assert.equal(got[0].ws, WS);
});

test('wb-backend: terminals.changed is sent again once the other folders\' names are known', async () => {
  const { conn, source } = folderSource({ 'workspace.recent': [{ ws: OTHER, name: 'other', roots: ['C:\\other'] }] });
  const got = [];
  source.onEvent('terminals.changed', (p) => got.push(p));
  conn.emit('pty.changed', { sessions: [{ id: 'b', ws: OTHER }] });
  assert.equal(got[0].others[0].wsName, null);
  await tick(); await tick();
  assert.equal(got.length, 2);
  assert.equal(got[1].others[0].wsName, 'other');
  // A newer pty.changed is never overtaken by a late re-send.
  const { conn: c2, source: s2 } = folderSource({ 'workspace.recent': () => new Promise((r) => { setTimeout(() => r([{ ws: OTHER, name: 'other' }]), 20); }) });
  const got2 = [];
  s2.onEvent('terminals.changed', (p) => got2.push(p));
  c2.emit('pty.changed', { sessions: [{ id: 'b', ws: OTHER }] });
  c2.emit('pty.changed', { sessions: [] });
  await new Promise((r) => { setTimeout(r, 50); });
  assert.equal(got2.length, 2);
  assert.deepEqual(got2[1].others, []);
});

test('wb-backend: workspace.changed {reason:info} updates the folder', () => {
  const { conn, host, source } = folderSource({});
  const renamed = { ...INFO, name: 'renamed', roots: ['C:\\Users\\me\\renamed'], folders: [{ name: 'renamed', path: 'C:\\Users\\me\\renamed' }] };
  conn.emit('workspace.changed', { ws: OTHER, reason: 'info', info: { ...renamed, ws: OTHER } });
  assert.equal(source.workspace.name, 'proj', 'another folder\'s change is ignored');
  conn.emit('workspace.changed', { ws: WS, reason: 'info', info: renamed });
  assert.equal(source.workspace.name, 'renamed');
  assert.equal(source.info.name, 'renamed');
  assert.equal(host.workspaceEvents, 1);
});

test('wb-backend: every (re)connect rejoins the folder with workspace.info', async () => {
  const { conn, source } = folderSource({ 'workspace.info': { ...INFO, isGit: false } });
  source.start();
  conn.emit('ready', { reconnect: true });
  await tick();
  const joins = conn.calls.filter((c) => c.m === 'workspace.info');
  assert.equal(joins.length, 1);
  assert.deepEqual(joins[0].p, { ws: WS });
  assert.equal(source.info.isGit, false);
  source.dispose();
  conn.emit('ready', { reconnect: true });
  await tick();
  assert.equal(conn.calls.filter((c) => c.m === 'workspace.info').length, 1, 'no rejoin after dispose');
});

test('wb-backend: features.changed with workspace rejoins the folder (the file services came back)', async () => {
  const { conn, source } = folderSource({ 'workspace.info': { ...INFO, name: 'again' } });
  source.start();
  conn.emit('features.changed', { features: ['pty', 'fs'] }); // services gone: nothing to rejoin
  await tick();
  assert.equal(conn.calls.filter((c) => c.m === 'workspace.info').length, 0);
  conn.emit('features.changed', { features: ['pty', 'fs', 'git', 'workspace', 'state', 'buffer'] });
  await tick();
  const joins = conn.calls.filter((c) => c.m === 'workspace.info');
  assert.equal(joins.length, 1);
  assert.deepEqual(joins[0].p, { ws: WS });
  assert.equal(source.workspace.name, 'again');
  source.dispose();
  conn.emit('features.changed', { features: ['workspace'] });
  await tick();
  assert.equal(conn.calls.filter((c) => c.m === 'workspace.info').length, 1, 'no rejoin after dispose');
  // A window without a folder has no room to rejoin.
  const { conn: c2 } = folderSource({}, { info: null });
  c2.emit('features.changed', { features: ['workspace'] });
  await tick();
  assert.equal(c2.calls.length, 0);
});

test('wb-backend: workspace.changed {reason:recent} without ws does not reach the folder\'s listeners', () => {
  const { conn, source } = folderSource({});
  const seen = [];
  source.onEvent('workspace.changed', (p) => seen.push(p));
  conn.emit('workspace.changed', { reason: 'recent' }); // presence / Recent of the PC: not this folder
  conn.emit('workspace.changed', { reason: 'recent', n: 2 });
  assert.equal(seen.length, 0);
  conn.emit('workspace.changed', { ws: WS, reason: 'info', info: INFO, n: 3 });
  conn.emit('workspace.changed', { ws: OTHER, reason: 'info', n: 4 });
  assert.deepEqual(seen.map((p) => p.n), [3]);
});

test('wb-backend: the state member drives state.get / state.patch / state.changed of this folder', async () => {
  const { conn, source } = folderSource({ 'state.get': { rev: 3, doc: { editors: { v: 1 } } }, 'state.patch': { rev: 4 } });
  assert.deepEqual(await source.state.load(), { rev: 3, doc: { editors: { v: 1 } } });
  assert.deepEqual(conn.calls.find((c) => c.m === 'state.get').p, { ws: WS });
  await source.state.patch({ terminals: { order: [] } }, ['viewState']);
  assert.deepEqual(conn.calls.find((c) => c.m === 'state.patch').p, { ws: WS, set: { terminals: { order: [] } }, del: ['viewState'] });
  const changes = [];
  source.state.onChanged((p) => changes.push(p.rev));
  conn.emit('state.changed', { ws: OTHER, rev: 9, keys: [] });
  conn.emit('state.changed', { ws: WS, rev: 5, keys: ['editors'], by: { client: 'c2', device: 'Phone' } });
  assert.deepEqual(changes, [5]);
});

test('wb-backend: without a folder it stays the M1 terminal source', async () => {
  const conn = fakeConn({ 'pty.list': [{ id: 'x', ws: OTHER }, { id: 'y' }] });
  const views = [{ id: 'explorer' }];
  const source = resolveSource(createWorkspaceSource({ name: () => 'PC', views }), fakeHost(conn));
  assert.equal(source.can(CAPS.PTY), true);
  assert.equal(source.can(CAPS.FS), false);
  assert.equal(source.can(CAPS.STATE), false);
  assert.equal(source.windowId, null);
  assert.equal(source.info, null);
  assert.equal(source.state, undefined);
  assert.deepEqual(source.modules, ['palette', 'statusbar', 'wbterminal']);
  assert.equal(source.views, views);
  const list = await source.call('terminals.list');
  assert.deepEqual(list.map((t) => t.tid), ['x', 'y'], 'every terminal of the machine');
  assert.deepEqual(conn.calls[0].p, {});
  await assert.rejects(source.call('fs.read', { path: 'a' }), (err) => err.code === 'E_UNSUPPORTED');
  assert.deepEqual(source.title(), { windows: false, center: 'PC' });
});

test('source.js: resolveSource defaults info to null; STATE and BUFFERS caps exist', () => {
  const src = resolveSource({ caps: [] }, fakeHost(fakeConn()));
  assert.equal(src.info, null);
  assert.equal(CAPS.STATE, 'state');
  assert.equal(CAPS.BUFFERS, 'buffers');
});

/* ---------------------------------------------------------------------- folders.js */

test('folders: clone URLs typed into a shell are validated strictly', () => {
  for (const ok of ['https://github.com/me/repo.git', 'http://host:8080/a/b', 'ssh://git@host/me/repo', 'git://host/repo', 'git@github.com:me/repo.git']) {
    assert.equal(cloneUrlProblem(ok), null, ok);
  }
  for (const bad of [
    '', '-oProxyCommand=calc', 'https://host/$(calc)', 'https://host/`id`', 'https://host/a;b', 'https://host/a&b',
    'https://host/a|b', 'https://host/%PATH%', 'https://host/a b', 'https://host/"a"', "https://host/'a'", 'https://host/a^b',
    'https://host/a!b', 'https://host/a,b', 'https://host/a\\b', 'https://host/<a>', 'file:///etc/passwd', 'ext::sh -c calc',
    'me@host:path with space', `https://host/${'a'.repeat(2048)}`,
    // PowerShell splits a word at braces and treats Unicode quotes / dashes as ' " -
    'https://host/{calc}', 'https://host/a@{b}', 'https://host/a\u2018b', 'https://host/a\u201cb', 'https://host/\u2013x',
    // a host or user starting with '-' would reach ssh as an option
    'ssh://-oProxyCommand=calc/x', 'ssh://git@-oProxyCommand=calc/x', 'me@-oProxyCommand=calc:x',
  ]) {
    assert.notEqual(cloneUrlProblem(bad), null, bad);
  }
  assert.equal(repoName('https://github.com/me/repo.git'), 'repo');
  assert.equal(repoName('git@github.com:me/tool'), 'tool');
});

test('folders: parent and child paths (Windows and POSIX)', () => {
  assert.equal(parentFolder('C:\\Users\\me'), 'C:\\Users');
  assert.equal(parentFolder('C:\\Users'), 'C:\\');
  assert.equal(parentFolder('C:\\'), null);
  assert.equal(parentFolder('/Users/me'), '/Users');
  assert.equal(parentFolder('/Users'), '/');
  assert.equal(parentFolder('/'), null);
  assert.equal(parentFolder('\\\\server\\share'), null);
  assert.equal(joinFolder('C:\\', 'Users'), 'C:\\Users');
  assert.equal(joinFolder('C:\\Users', 'me'), 'C:\\Users\\me');
  assert.equal(joinFolder('/Users', 'me'), '/Users/me');
  assert.equal(joinFolder('/', 'Users'), '/Users');
});

test('folders: pickRemoteFolder walks fs.roots and fs.list {dirsOnly}', async () => {
  const conn = fakeConn({
    'fs.roots': [{ name: 'Home', path: 'C:\\Users\\me', kind: 'home' }, { name: 'C:', path: 'C:\\', kind: 'drive' }],
    'fs.list': (p) => ({ path: p.path, entries: [{ name: 'proj', type: 'dir' }, { name: 'notes.txt', type: 'file' }] }),
  });
  const steps = [];
  const answers = [
    (items) => items.find((i) => i.label === 'Home'),
    (items) => items.find((i) => i.label === 'proj'),
    (items) => items.find((i) => i.label.startsWith('✓')),
  ];
  const quickPick = async (items) => {
    steps.push(items.map((i) => i.label));
    return answers.shift()(items);
  };
  const picked = await pickRemoteFolder({ conn, quickPick, notify: () => {} });
  assert.equal(picked, 'C:\\Users\\me\\proj');
  assert.deepEqual(conn.calls.filter((c) => c.m === 'fs.list').map((c) => c.p), [
    { path: 'C:\\Users\\me', dirsOnly: true },
    { path: 'C:\\Users\\me\\proj', dirsOnly: true },
  ]);
  assert.deepEqual(steps[1], ['⬆ ..', '✓ Open this folder', 'proj'], 'folders only');
  assert.equal(await pickRemoteFolder({ conn, quickPick: async () => null, notify: () => {} }), null, 'cancel');
});

test('folders: cloneRepository types git clone -- <url> into a new terminal', async () => {
  const conn = fakeConn({ 'pty.create': (p) => ({ id: 'p1', ...p }), 'pty.input': true });
  const notes = [];
  const quickPick = async (items) => {
    const list = await items('https://github.com/me/repo.git');
    return list[0];
  };
  let shown = null;
  const s = await cloneRepository({
    conn, quickPick, notify: (m) => notes.push(m), pickFolder: async () => 'C:\\src', ws: WS, onTerminal: (t) => { shown = t; },
  });
  assert.equal(s.id, 'p1');
  assert.equal(shown.id, 'p1');
  assert.deepEqual(conn.calls[0].p, { cwd: 'C:\\src', title: 'git clone repo', ws: WS });
  assert.deepEqual(conn.calls[1], { m: 'pty.input', p: { id: 'p1', d: 'git clone -- https://github.com/me/repo.git\r' }, opts: undefined });
  assert.equal(notes.length, 1);

  // An unsafe URL is never typed: the picker keeps asking until cancelled.
  const conn2 = fakeConn({});
  let asked = 0;
  const r = await cloneRepository({
    conn: conn2,
    quickPick: async (items) => { asked++; if (asked > 2) return null; return (await items('https://x/$(calc)'))[0]; },
    notify: () => {}, pickFolder: async () => 'C:\\src',
  });
  assert.equal(r, null);
  assert.equal(conn2.calls.length, 0);
});

/* ---------------------------------------------------------------------- the switcher (Mirror, spec C) */

test('wb-backend: with a switcher the title bar shows it (CAPS.WINDOWS), labelled with the folder', async () => {
  let picks = 0;
  const { source } = folderSource({}, { switcher: { pick: async () => { picks++; } } });
  assert.equal(source.can(CAPS.WINDOWS), true);
  assert.equal(source.can(CAPS.VSCODE), false, 'still the workspace source');
  assert.deepEqual(source.title(), {
    windows: true, hasWindow: true, windowLabel: 'proj', windowCount: 0, center: 'proj — DESKTOP-PC',
  });
  assert.equal(typeof source.switchWindow, 'function');
  await source.switchWindow();
  assert.equal(picks, 1, 'switchWindow opens the pick');
});

test('wb-backend: a switcher without a folder says No Folder; its own label and count win', () => {
  const conn = fakeConn({});
  const plain = resolveSource(createWorkspaceSource({ name: 'PC', switcher: { pick: () => null } }), fakeHost(conn));
  assert.equal(plain.can(CAPS.WINDOWS), true);
  assert.deepEqual(plain.title(), { windows: true, hasWindow: false, windowLabel: 'No Folder', windowCount: 0, center: 'PC' });
  const custom = resolveSource(createWorkspaceSource({
    name: 'PC', info: INFO, switcher: { pick: () => null, label: () => 'proj (2 PCs)', count: () => 3 },
  }), fakeHost(conn));
  const t = custom.title();
  assert.equal(t.windowLabel, 'proj (2 PCs)');
  assert.equal(t.windowCount, 3);
  // A label or count that throws or is not usable falls back.
  const broken = resolveSource(createWorkspaceSource({
    name: 'PC', info: INFO, switcher: { pick: () => null, label: () => { throw new Error('x'); }, count: () => -2 },
  }), fakeHost(conn));
  assert.equal(broken.title().windowLabel, 'proj');
  assert.equal(broken.title().windowCount, 0);
  conn.online = false;
  assert.equal(plain.title().center, 'PC (offline)');
});

test('wb-backend: a failing switcher pick is shown as an error, never thrown', async () => {
  const conn = fakeConn({});
  const host = fakeHost(conn);
  const notes = [];
  host.notify = (msg, o) => { notes.push({ msg, severity: o && o.severity }); };
  const source = resolveSource(createWorkspaceSource({
    name: 'PC', info: INFO, switcher: { pick: async () => { throw new Error('the PC is gone'); } },
  }), host);
  await source.switchWindow();
  assert.equal(notes.length, 1);
  assert.equal(notes[0].severity, 'error');
  assert.match(notes[0].msg, /the PC is gone/);
  // A pick that throws synchronously too.
  const sync = resolveSource(createWorkspaceSource({ name: 'PC', switcher: { pick: () => { throw new Error('boom'); } } }), host);
  await sync.switchWindow();
  assert.equal(notes.length, 2);
  assert.match(notes[1].msg, /boom/);
});

test('wb-backend: without a usable switcher nothing changes (no CAPS.WINDOWS, no switchWindow)', () => {
  for (const switcher of [undefined, null, {}, { pick: 'no' }]) {
    const { source } = folderSource({}, { switcher });
    assert.equal(source.can(CAPS.WINDOWS), false);
    assert.equal(source.switchWindow, undefined);
    assert.deepEqual(source.title(), { windows: false, center: 'proj — DESKTOP-PC' });
  }
});

test('wb-backend: Git is read only only on a source that says so (the server copy, step 3)', () => {
  assert.equal(CAPS.GIT_READONLY, 'gitReadOnly');
  const { source } = folderSource({});
  assert.equal(source.can(CAPS.GIT_READONLY), false, 'a folder of the PC: Git acts');
  assert.equal(gitReadOnly({ can: source.can }), false);
  assert.equal(gitReadOnly(null), false);
  assert.equal(gitReadOnly({ can: () => { throw new Error('no'); } }), false);
  const ro = resolveSource({ kind: 'server', caps: [CAPS.FS, CAPS.GIT, CAPS.GIT_READONLY] }, fakeHost(fakeConn()));
  assert.equal(gitReadOnly({ can: ro.can }), true);
});
