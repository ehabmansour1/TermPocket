// Conformance 40: git.* (PROTOCOL.md §10.9) against real repositories, through the engine.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';

import { closeAll, git, gitAvailable, makeRepo, rejectsWith, rpc, samePath, SKIP, startStack, waitFor } from './lib.mjs';

const skip = SKIP || (!gitAvailable() && 'git is not installed');

describe('40 git', { skip }, () => {
  let stack;
  let a;
  let repo;
  let ws;
  const abs = (...p) => path.join(repo, ...p);
  const write = (rel, text) => fs.writeFileSync(abs(rel), text);
  const g = (...args) => git(repo, stack.gitEnv, ...args);
  const status = async (w = ws) => (await a.call('git.status', { ws: w })).repos[0];
  const find = (r, rel, staged) => r.changes.find((c) => samePath(c.path, abs(rel)) && c.staged === staged);

  before(async () => {
    stack = await startStack();
    repo = fs.realpathSync.native(makeRepo(path.join(stack.work, 'repo'), stack.gitEnv));
    write('a.txt', 'a\n');
    write('b.txt', 'b\n');
    write('staged.js', 'v1\n');
    write('old.txt', 'old\n');
    g('add', '-A');
    g('commit', '-q', '-m', 'init');
    // staged.js: staged AND modified again; old.txt → new.txt renamed in the index; one untracked file.
    write('staged.js', 'v2\n');
    g('add', 'staged.js');
    write('staged.js', 'v3\n');
    g('mv', 'old.txt', 'new.txt');
    write('untracked.txt', 'u\n');
    a = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    const info = await a.call('workspace.open', { path: repo });
    assert.equal(info.isGit, true);
    ws = info.ws;
  });
  after(closeAll);

  test('status: branch, commit, a file staged and modified twice, a rename, untracked', async () => {
    const st = await a.call('git.status', { ws });
    assert.equal(st.available, true);
    assert.equal(st.repos.length, 1);
    const r = st.repos[0];
    assert.ok(samePath(r.root, repo), `${r.root} vs ${repo}`);
    assert.equal(r.branch, 'main');
    assert.equal(r.detached, false);
    assert.equal(r.commit, g('rev-parse', 'HEAD'));
    assert.equal(r.upstream, null);
    assert.equal(r.ahead, null);
    assert.equal(r.behind, null);
    assert.equal(r.message, '');
    assert.ok(!r.error);

    const si = find(r, 'staged.js', true);
    const sw = find(r, 'staged.js', false);
    assert.ok(si && sw, `staged.js appears twice: ${JSON.stringify(r.changes)}`);
    assert.equal(si.status, 'M');
    assert.equal(sw.status, 'M');
    const ren = find(r, 'new.txt', true);
    assert.ok(ren, JSON.stringify(r.changes));
    assert.equal(ren.status, 'R');
    assert.equal(path.basename(ren.originalPath ?? ''), 'old.txt');
    const un = find(r, 'untracked.txt', false);
    assert.equal(un?.status, 'U');
    // VS Code's grouping: index, then working tree, then untracked.
    const idx = (c) => r.changes.indexOf(c);
    assert.ok(idx(si) < idx(sw) && idx(ren) < idx(sw) && idx(sw) < idx(un), JSON.stringify(r.changes));
  });

  test('show: HEAD, the index, a new file, a bad ref', async () => {
    const head = await a.call('git.show', { ws, path: 'staged.js' });
    assert.equal(head.ref, 'HEAD');
    assert.ok(samePath(head.path, abs('staged.js')));
    assert.deepEqual({ exists: head.exists, content: head.content, binary: head.binary, truncated: head.truncated }, { exists: true, content: 'v1\n', binary: false, truncated: false });
    assert.equal((await a.call('git.show', { ws, path: 'staged.js', ref: '~' })).content, 'v2\n');
    assert.equal((await a.call('git.show', { ws, path: 'staged.js', ref: ':0' })).content, 'v2\n');
    assert.equal((await a.call('git.show', { ws, path: abs('staged.js'), ref: 'HEAD' })).content, 'v1\n');
    const fresh = await a.call('git.show', { ws, path: 'untracked.txt' });
    assert.deepEqual({ exists: fresh.exists, content: fresh.content, binary: fresh.binary, truncated: fresh.truncated }, { exists: false, content: '', binary: false, truncated: false });
    await rejectsWith(a.call('git.show', { ws, path: 'staged.js', ref: '--output=x' }), 'E_BADPARAM', /invalid ref/);
    assert.ok(!fs.existsSync(abs('x')), 'never passed to git as an option');
    await rejectsWith(a.call('git.show', { ws, path: '../outside.txt' }), 'E_OUTSIDE');
  });

  // Its own repository: the tests below count the changes of the shared one.
  test('blob: HEAD and the index in parts, a new file, a bad ref; worktrees with and without counts', async () => {
    const dir = fs.realpathSync.native(makeRepo(path.join(stack.work, 'pics'), stack.gitEnv));
    const pic = path.join(dir, 'p.png');
    const head = Buffer.alloc(2500);
    for (let i = 0; i < head.length; i++) head[i] = i % 256;
    const staged = Buffer.from('staged\0');
    fs.writeFileSync(pic, head);
    git(dir, stack.gitEnv, 'add', '-A');
    git(dir, stack.gitEnv, 'commit', '-q', '-m', 'picture');
    fs.writeFileSync(pic, staged);
    git(dir, stack.gitEnv, 'add', '-A');
    fs.writeFileSync(pic, Buffer.from('on disk\0'));
    fs.writeFileSync(path.join(dir, 'new.png'), Buffer.from('new\0'));
    const w = (await a.call('workspace.open', { path: dir })).ws;

    const parts = [];
    for (const offset of [0, 1000, 2000]) {
      const r = await a.call('git.blob', { ws: w, path: 'p.png', offset, length: 1000 });
      assert.ok(samePath(r.path, pic));
      assert.deepEqual({ ref: r.ref, exists: r.exists, size: r.size, offset: r.offset, eof: r.eof }, { ref: 'HEAD', exists: true, size: 2500, offset, eof: offset === 2000 });
      parts.push(Buffer.from(r.data, 'base64'));
    }
    assert.ok(Buffer.concat(parts).equals(head), 'the parts join to the version at HEAD');
    const past = await a.call('git.blob', { ws: w, path: 'p.png', offset: 2500 });
    assert.deepEqual({ size: past.size, data: past.data, eof: past.eof }, { size: 2500, data: '', eof: true });
    for (const ref of ['~', ':0']) {
      const r = await a.call('git.blob', { ws: w, path: 'p.png', ref });
      assert.equal(r.ref, ref);
      assert.ok(Buffer.from(r.data, 'base64').equals(staged), 'the index, not the file on disk');
    }
    const fresh = await a.call('git.blob', { ws: w, path: 'new.png' });
    assert.deepEqual({ exists: fresh.exists, size: fresh.size, data: fresh.data, eof: fresh.eof }, { exists: false, size: 0, data: '', eof: true });
    await rejectsWith(a.call('git.blob', { ws: w, path: 'p.png', ref: '--output=x' }), 'E_BADPARAM', /invalid ref/);
    await rejectsWith(a.call('git.blob', { ws: w, path: 'p.png', length: 0 }), 'E_BADPARAM', /length/);
    await rejectsWith(a.call('git.blob', { ws: w, path: '../outside.png' }), 'E_OUTSIDE');

    const linked = path.join(stack.work, 'pics-feat');
    git(dir, stack.gitEnv, 'worktree', 'add', '-q', '-b', 'feat', linked);
    const counted = (await a.call('git.worktrees', { ws: w })).list;
    assert.equal(counted.length, 2);
    for (const t of counted) assert.ok(typeof t.changes === 'number' && typeof t.ahead === 'number', JSON.stringify(t));
    const quick = (await a.call('git.worktrees', { ws: w, counts: false })).list;
    assert.deepEqual(quick.map((t) => t.path), counted.map((t) => t.path));
    assert.equal(quick[1].branch, 'feat');
    for (const t of quick) assert.ok(!('changes' in t) && !('ahead' in t), JSON.stringify(t));
  });

  test('stage / unstage', async () => {
    assert.equal(await a.call('git.stage', { ws, paths: ['untracked.txt'] }), true);
    let r = await status();
    assert.equal(find(r, 'untracked.txt', true)?.status, 'A');
    assert.equal(await a.call('git.unstage', { ws, paths: [abs('untracked.txt')] }), true);
    r = await status();
    assert.equal(find(r, 'untracked.txt', false)?.status, 'U');
    assert.equal(find(r, 'untracked.txt', true), undefined);
    await rejectsWith(a.call('git.stage', { ws, paths: [] }), 'E_BADPARAM', /paths/);
  });

  test('stage / unstage in a repository without commits', async () => {
    const dir = fs.realpathSync.native(makeRepo(path.join(stack.work, 'fresh'), stack.gitEnv));
    fs.writeFileSync(path.join(dir, 'x.txt'), 'x\n');
    const w = (await a.call('workspace.open', { path: dir })).ws;
    let r = (await a.call('git.status', { ws: w })).repos[0];
    assert.equal(r.commit, null);
    assert.ok(r.changes.some((c) => samePath(c.path, path.join(dir, 'x.txt')) && c.status === 'U'));
    await a.call('git.stage', { ws: w, paths: ['x.txt'] });
    r = (await a.call('git.status', { ws: w })).repos[0];
    assert.ok(r.changes.some((c) => samePath(c.path, path.join(dir, 'x.txt')) && c.status === 'A' && c.staged));
    await a.call('git.unstage', { ws: w, paths: ['x.txt'] });
    r = (await a.call('git.status', { ws: w })).repos[0];
    assert.ok(r.changes.some((c) => samePath(c.path, path.join(dir, 'x.txt')) && c.status === 'U' && !c.staged), JSON.stringify(r.changes));
  });

  test('discard: working-tree changes are restored, staged-only changes are skipped', async () => {
    write('a.txt', 'a changed\n');
    write('b.txt', 'b staged\n');
    g('add', 'b.txt');
    const r = await a.call('git.discard', { ws, paths: ['a.txt', 'b.txt'] });
    assert.ok(r.discarded.some((p) => samePath(p, abs('a.txt'))), JSON.stringify(r));
    assert.ok(r.skipped.some((p) => samePath(p, abs('b.txt'))), JSON.stringify(r));
    assert.equal(fs.readFileSync(abs('a.txt'), 'utf8'), 'a\n');
    assert.equal(fs.readFileSync(abs('b.txt'), 'utf8'), 'b staged\n', 'a staged-only change is left alone');
  });

  test('commit: staged only, nothing staged, all (never untracked)', async () => {
    await rejectsWith(a.call('git.commit', { ws, message: '   ' }), 'E_BADPARAM', /message/);
    const c1 = await a.call('git.commit', { ws, message: '  first from TermPocket  ' });
    assert.ok(samePath(c1.root, repo));
    assert.equal(c1.commit, g('rev-parse', 'HEAD'));
    assert.equal(g('log', '-1', '--format=%s'), 'first from TermPocket');
    assert.equal(g('show', 'HEAD:staged.js'), 'v2', 'the staged version, not the working tree');
    assert.equal(g('show', 'HEAD:b.txt'), 'b staged');

    await rejectsWith(a.call('git.commit', { ws, message: 'nothing staged' }), 'E_NOCHANGES', /no staged changes/);

    const c2 = await a.call('git.commit', { ws, message: 'all tracked', all: true });
    assert.equal(c2.commit, g('rev-parse', 'HEAD'));
    assert.notEqual(c2.commit, c1.commit);
    assert.equal(g('show', 'HEAD:staged.js'), 'v3');
    assert.equal(g('ls-files', 'untracked.txt'), '', 'untracked files are never committed');
    assert.ok(fs.existsSync(abs('untracked.txt')));
    const r = await status();
    assert.deepEqual(r.changes.map((c) => `${c.status}:${path.basename(c.path)}`), ['U:untracked.txt']);
  });

  test('git.changed after an external commit', { timeout: 30_000 }, async () => {
    // Let the events of our own mutations settle, then commit outside TermPocket.
    await new Promise((r) => setTimeout(r, 1500));
    a.events.length = 0;
    write('a.txt', 'external\n');
    g('commit', '-q', '-am', 'external commit');
    const ev = await a.waitEvent('git.changed', (p) => p.ws === ws, 10_000);
    assert.equal(ev.p.available, true);
    assert.ok(Array.isArray(ev.p.repos) && ev.p.repos.length === 1);
    assert.ok(samePath(ev.p.repos[0].root, repo));
    assert.equal(ev.p.repos[0].branch, 'main');
    assert.equal(typeof ev.p.repos[0].changes, 'number');
  });

  test('init: a plain folder becomes a repository; twice → E_EXISTS', async () => {
    const dir = path.join(stack.work, 'plain');
    fs.mkdirSync(dir, { recursive: true });
    const info = await a.call('workspace.open', { path: dir });
    assert.equal(info.isGit, false);
    assert.deepEqual((await a.call('git.status', { ws: info.ws })).repos, []);
    a.events.length = 0;
    const r = await a.call('git.init', { ws: info.ws });
    assert.ok(samePath(r.root, fs.realpathSync.native(dir)));
    assert.ok(fs.existsSync(path.join(dir, '.git')));
    const ev = await waitFor(() => a.eventsOf('workspace.changed', (p) => p.ws === info.ws && p.reason === 'info').at(-1), 10_000, 'workspace.changed info');
    assert.equal(ev.p.info.isGit, true);
    assert.equal(ev.p.info.ws, info.ws);
    assert.equal((await a.call('git.status', { ws: info.ws })).repos.length, 1);
    await rejectsWith(a.call('git.init', { ws: info.ws }), 'E_EXISTS', /already a Git repository/);
  });

  // Local only: conformance never calls git.github.* (no GitHub, no keychain in the front door).
  test('createRepo: a new folder with its first commit, opened as a workspace; E_EXISTS, E_BADPARAM', async () => {
    const parent = path.join(stack.work, 'new-repos');
    fs.mkdirSync(parent, { recursive: true });
    const target = path.join(fs.realpathSync.native(parent), 'demo');
    const r = await a.call('git.createRepo', { parent, name: 'demo', description: 'A demo', gitignore: 'node' });
    assert.ok(samePath(r.path, target), `${r.path} vs ${target}`);
    assert.equal(r.branch, 'main');
    assert.match(r.commit, /^[0-9a-f]{40}$/);
    assert.equal(typeof r.ws, 'string');
    assert.equal(r.info.ws, r.ws);
    assert.equal(r.info.isGit, true);
    assert.ok(fs.existsSync(path.join(target, '.git')));
    assert.equal(fs.readFileSync(path.join(target, 'README.md'), 'utf8'), '# demo\n\nA demo\n');
    assert.match(fs.readFileSync(path.join(target, '.gitignore'), 'utf8'), /^node_modules\/$/m);
    assert.equal(git(target, stack.gitEnv, 'rev-parse', 'HEAD'), r.commit);
    assert.equal(git(target, stack.gitEnv, 'log', '-1', '--format=%s'), 'Initial commit');
    const st = await a.call('git.status', { ws: r.ws });
    assert.equal(st.repos.length, 1);
    assert.equal(st.repos[0].branch, 'main');
    assert.equal(st.repos[0].commit, r.commit);
    assert.deepEqual(st.repos[0].changes, []);

    await rejectsWith(a.call('git.createRepo', { parent, name: 'demo' }), 'E_EXISTS', /already exists/);
    await rejectsWith(a.call('git.createRepo', { parent, name: 'a b' }), 'E_BADPARAM');
    await rejectsWith(a.call('git.createRepo', { parent, name: 'x.git' }), 'E_BADPARAM');
    await rejectsWith(a.call('git.createRepo', { parent: 'relative', name: 'demo2' }), 'E_BADPARAM');
    assert.ok(!fs.existsSync(path.join(parent, 'a b')));
    assert.ok(!fs.existsSync(path.join(parent, 'x.git')));
  });
});
