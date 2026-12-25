// The workbench source of the server copy (web/js/wb/source-server.js), run in Node on a fake copy
// (the shape of srvcopy.js openSrvCopy): its caps and modules, the window key, the file methods
// with the file services' shapes (hash = sha256 of the bytes, baseHash rules and E_CONFLICT data,
// the BOM, windows-1252, 1 MiB), the read-only Git (status against HEAD, git.show HEAD and '~'),
// search, the browser's buffers, the copy's events and the status bar item. No DOM, no relay.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';

import { RpcError } from '../../web/js/conn.js';
import { createServerSource, decodeText } from '../../web/js/wb/source-server.js';
import { resolveSource, CAPS, gitReadOnly } from '../../web/js/wb/source.js';
import { srvFlagText, srvKeptBothText, SRV_TOOBIG_TEXT, SRV_HOST_TEXT } from '../../web/js/wb/alwayson.js';

const enc = new TextEncoder();
const dec = new TextDecoder();
const sha256 = (b) => createHash('sha256').update(b).digest('hex');
const oidOf = (b) => createHash('sha1').update(`blob ${b.length}\0`).update(b).digest('hex');
const T = 'ab'.repeat(16);
const TOP = 'C:\\src\\app';
const NOW = Date.UTC(2026, 11, 25, 10, 0, 0);
const TREE = { tag: T, top: TOP, name: 'app', branch: 'main', head: 'c'.repeat(40), changed: NOW - 5 * 60000, at: NOW - 5 * 60000, machine: { id: 'PC1', name: 'WINDOWS-PC' }, old: false };
const NO_GIT = 'Git runs on your computers. Commit and push on a computer.';

function fakeCopy() {
  const files = new Map(); // rel → {bytes, oid, mode, size, flag}
  const head = new Map();
  const edited = new Set();
  const buffers = new Map();
  const listeners = { tree: new Set(), edits: new Set(), vault: new Set() };
  const calls = [];
  const rec = (bytes, flag = 'k') => ({ bytes, oid: oidOf(bytes), mode: '100644', size: bytes.length, flag });
  const meta = (f) => ({ mode: f.mode, oid: f.oid, size: f.size, flag: f.flag });
  const copy = {
    files, head, edited, calls, race: false,
    set(rel, v, flag) { files.set(rel, rec(typeof v === 'string' ? enc.encode(v) : v, flag)); },
    setHead(rel, v, flag) { head.set(rel, rec(typeof v === 'string' ? enc.encode(v) : v, flag)); },
    async view() {
      const dirs = new Map([['', new Map()]]);
      const addDir = (d) => {
        if (dirs.has(d)) return;
        const i = d.lastIndexOf('/');
        const parent = i < 0 ? '' : d.slice(0, i);
        addDir(parent);
        dirs.get(parent).set(d.slice(i + 1), 'dir');
        dirs.set(d, new Map());
      };
      for (const p of files.keys()) {
        const i = p.lastIndexOf('/');
        const parent = i < 0 ? '' : p.slice(0, i);
        addDir(parent);
        dirs.get(parent).set(p.slice(i + 1), 'file');
      }
      return { files: new Map([...files].map(([k, f]) => [k, meta(f)])), dirs, edited, lower: new Map() };
    },
    async read(tag, rel) {
      assert.equal(tag, T);
      const f = files.get(rel);
      if (!f) throw new RpcError(`${rel} was not found`, 'srvcopy', 'E_NOTFOUND');
      if (f.flag !== 'k') throw new RpcError(srvFlagText(f.flag), 'srvcopy', 'E_NOTTEXT', { flag: f.flag });
      return { bytes: f.bytes, oid: f.oid, size: f.size, mode: f.mode, layer: 'tree' };
    },
    async readHead(tag, rel) {
      const f = head.get(rel);
      if (!f) return null;
      if (f.flag !== 'k') throw new RpcError(srvFlagText(f.flag), 'srvcopy', 'E_NOTTEXT', { flag: f.flag });
      return { bytes: f.bytes, oid: f.oid, size: f.size, mode: f.mode, layer: 'tree' };
    },
    async head() { return new Map([...head].map(([k, f]) => [k, meta(f)])); },
    async sha256(b) { return sha256(b); },
    async tree() { return { ...TREE }; },
    projects: () => [{ id: 'g:1' }, { id: 'g:2' }],
    edits: {
      async put(tag, rel, bytes, { expectOid } = {}) {
        calls.push(['put', rel, Buffer.from(bytes).toString('hex'), expectOid]);
        if (copy.race) { copy.race = false; copy.set(rel, 'someone else\n'); }
        const cur = files.get(rel);
        if (expectOid !== undefined && (cur ? cur.oid : null) !== (expectOid || null)) {
          throw new RpcError(`${rel} was changed since it was read`, 'srvcopy', 'E_CONFLICT', { oid: cur ? cur.oid : null, exists: !!cur });
        }
        files.set(rel, rec(bytes));
        edited.add(rel);
        return { oid: oidOf(bytes), size: bytes.length };
      },
      async del(tag, rel, o) { calls.push(['del', rel, o]); files.delete(rel); edited.add(rel); },
      async rename(tag, a, b) { calls.push(['rename', a, b]); files.set(b, files.get(a)); files.delete(a); },
      async mkdir(tag, rel) { calls.push(['mkdir', rel]); },
      status: () => ({ state: 'idle', local: 0, sent: 0, waiting: 0, waitFor: ['WINDOWS-PC'], needs: [] }),
      async flush(tag, o) { calls.push(['flush', o]); return {}; },
      pending: () => 0,
    },
    buffers: {
      async put(wk, b) { buffers.set(`${wk}\n${b.path}`, { ...b }); return { path: b.path, savedAt: b.savedAt }; },
      async list(wk) { return [...buffers.values()].filter((b) => `${wk}\n${b.path}` && buffers.has(`${wk}\n${b.path}`)).map((b) => ({ path: b.path, baseHash: b.baseHash, origin: b.origin })); },
      async get(wk, path) { const b = buffers.get(`${wk}\n${path}`); return b ? { path: b.path, content: b.content, baseHash: b.baseHash, origin: b.origin } : null; },
      async drop(wk, path) { buffers.delete(`${wk}\n${path}`); return true; },
    },
    on(ev, fn) { listeners[ev].add(fn); return () => listeners[ev].delete(fn); },
    emit(ev, p) { for (const fn of [...listeners[ev]]) fn(p); },
    listeners: (ev) => listeners[ev].size,
    watch(reason) { calls.push(['watch', reason]); return () => calls.push(['unwatch']); },
    async refresh() { calls.push(['refresh']); },
  };
  copy.set('a.txt', 'hello\n');
  copy.set('src/b.js', 'let b = 1;\n');
  copy.set('big.bin', 'x', 'binary');
  copy.setHead('a.txt', 'hello\n');
  copy.setHead('src/b.js', 'let b = 1;\n');
  copy.setHead('big.bin', 'x', 'binary');
  return copy;
}

function make({ onPick = null, onLeave = null } = {}) {
  const copy = fakeCopy();
  const host = { titles: 0, notes: [], renderTitle() { host.titles++; }, notify(msg, o) { host.notes.push([msg, o && o.severity]); } };
  const group = { group: { id: 'g:1', name: 'app', members: [] }, tag: T, entry: {}, tree: { ...TREE } };
  const src = resolveSource(createServerSource({ copy, group, onPick, onLeave, now: () => NOW }), host);
  const events = [];
  for (const ev of ['fs.changed', 'git.changed', 'buffer.changed', 'remote.changed']) src.onEvent(ev, (p, wid) => events.push([ev, p, wid]));
  return { copy, host, src, events, call: (m, p) => src.call(m, p) };
}
const P = (rel) => (rel ? `${TOP}\\${rel.split('/').join('\\')}` : TOP);
const code = (c, msg) => (err) => { assert.equal(err.code, c); if (msg) assert.equal(err.message, msg); return true; };

test('srv source: kind, caps, modules, window key and titles', () => {
  const { src } = make();
  assert.equal(src.kind, 'server');
  for (const c of [CAPS.FS, CAPS.GIT, CAPS.GIT_READONLY, CAPS.BUFFERS, CAPS.WINDOWS]) assert.equal(src.can(c), true, c);
  for (const c of [CAPS.VSCODE, CAPS.PTY, CAPS.TERMINALS, CAPS.STATE, CAPS.DIAGNOSTICS]) assert.equal(src.can(c), false, c);
  assert.deepEqual(src.modules, ['palette', 'statusbar', 'scm', 'search'], 'no PC terminal panel');
  assert.equal(src.windowId, 'srv:g:1');
  assert.equal(src.windowKey, 'srv:g:1', 'the workbench state and the buffers are kept per project of the copy');
  assert.equal(src.info, null);
  assert.equal(src.hostName(), SRV_HOST_TEXT);
  assert.deepEqual(src.workspace.folders, [{ name: 'app', path: TOP }]);
  assert.equal(src.title().center, 'app — Server copy');
  assert.equal(src.title().windowCount, 2);
  assert.equal(gitReadOnly({ can: src.can }), true);
  assert.equal(src.placeholderText('secret'), srvFlagText('secret'));
  assert.equal(src.server.tag, T);
});

test('srv source: workspace.info and fs.list/stat with the computer\'s separators', async () => {
  const { call } = make();
  const info = await call('workspace.info', {});
  assert.equal(info.ws, 'srv:g:1');
  assert.deepEqual(info.roots, [TOP]);
  const root = await call('fs.list', { path: TOP });
  assert.equal(root.path, TOP);
  assert.deepEqual(root.entries.map((e) => [e.name, e.type]), [['src', 'dir'], ['a.txt', 'file'], ['big.bin', 'file']]);
  assert.equal(root.entries[1].size, 6);
  const sub = await call('fs.list', { path: 'c:/SRC/app/src/' });
  assert.deepEqual(sub.entries.map((e) => e.name), ['b.js'], 'Windows paths: any separator, any case');
  await assert.rejects(call('fs.list', { path: P('a.txt') }), code('E_NOTDIR'));
  await assert.rejects(call('fs.list', { path: P('nope') }), code('E_NOTFOUND'));
  await assert.rejects(call('fs.list', { path: 'C:\\other' }), code('E_BADPATH'));
  await assert.rejects(call('fs.read', { path: P('.git/config') }), code('E_BADPATH'));
  assert.deepEqual(await call('fs.stat', { path: P('src') }), { exists: true, type: 'dir', mtime: TREE.changed });
  assert.equal((await call('fs.stat', { path: P('big.bin') })).placeholder, 'binary');
  assert.deepEqual(await call('fs.stat', { path: P('none.txt') }), { exists: false });
});

test('srv source: fs.read has the file services\' shape (hash, encoding, binary)', async () => {
  const { call, copy } = make();
  const r = await call('fs.read', { path: P('a.txt') });
  assert.deepEqual(r, { path: P('a.txt'), hash: sha256(enc.encode('hello\n')), mtime: TREE.changed, size: 6, isDirty: false, truncated: false, binary: false, content: 'hello\n', encoding: 'utf8' });
  copy.set('bom.txt', new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0x69]));
  const b = await call('fs.read', { path: P('bom.txt') });
  assert.equal(b.content, 'hi');
  assert.equal(b.encoding, 'utf8bom');
  copy.set('old.txt', new Uint8Array([0x63, 0x61, 0x66, 0xe9]));
  const w = await call('fs.read', { path: P('old.txt') });
  assert.equal(w.encoding, 'windows-1252');
  assert.equal(w.content, 'caf\u00e9');
  copy.set('nul.dat', new Uint8Array([1, 0, 2]));
  assert.equal((await call('fs.read', { path: P('nul.dat') })).binary, true);
  await assert.rejects(call('fs.read', { path: P('big.bin') }), code('E_NOTTEXT', srvFlagText('binary')));
  await assert.rejects(call('fs.read', { path: P('none.txt') }), code('E_NOTFOUND'));
  await assert.rejects(call('fs.read', { path: TOP }), code('E_ISDIR'));
  assert.deepEqual(decodeText(enc.encode('x')), { binary: false, content: 'x', encoding: 'utf8' });
});

test('srv source: fs.write keeps the safe-save rules: baseHash, E_CONFLICT data, BOM, windows-1252, 1 MiB', async () => {
  const { call, copy, events } = make();
  const h0 = sha256(enc.encode('hello\n'));
  const w = await call('fs.write', { path: P('a.txt'), content: 'hello world\n', baseHash: h0 });
  assert.deepEqual(w, { path: P('a.txt'), hash: sha256(enc.encode('hello world\n')), mtime: NOW, size: 12 });
  assert.deepEqual(copy.calls.at(-1), ['put', 'a.txt', Buffer.from('hello world\n').toString('hex'), oidOf(enc.encode('hello\n'))]);
  assert.deepEqual(events.filter((e) => e[0] === 'fs.changed').at(-1)[1], { ws: 'srv:g:1', changes: [{ path: P('a.txt'), type: 'changed' }] });
  assert.ok(events.some((e) => e[0] === 'git.changed'));
  // A stale base: the current hash comes back.
  await assert.rejects(call('fs.write', { path: P('a.txt'), content: 'x', baseHash: h0 }), (err) => {
    assert.equal(err.code, 'E_CONFLICT');
    assert.deepEqual(err.data, { hash: sha256(enc.encode('hello world\n')), mtime: TREE.changed, exists: true });
    return true;
  });
  // null = create only.
  await assert.rejects(call('fs.write', { path: P('a.txt'), content: 'x', baseHash: null }), (err) => err.code === 'E_CONFLICT' && err.data.exists === true && /already exists/.test(err.message));
  const n = await call('fs.write', { path: P('new/n.txt'), content: 'n', baseHash: null });
  assert.equal(n.path, P('new/n.txt'));
  assert.deepEqual(copy.calls.at(-1).slice(0, 2), ['put', 'new/n.txt']);
  assert.equal(copy.calls.at(-1)[3], null, 'must not exist');
  assert.equal(events.filter((e) => e[0] === 'fs.changed').at(-1)[1].changes[0].type, 'created');
  // A hash for a file that is gone.
  await assert.rejects(call('fs.write', { path: P('gone.txt'), content: 'x', baseHash: h0 }), (err) => err.code === 'E_CONFLICT' && err.data.exists === false && err.data.hash === null);
  // Blind write: the current oid is expected.
  await call('fs.write', { path: P('src/b.js'), content: 'let b = 2;\n' });
  assert.equal(copy.calls.at(-1)[3], oidOf(enc.encode('let b = 1;\n')));
  // The BOM of the file stays.
  copy.set('bom.txt', new Uint8Array([0xef, 0xbb, 0xbf, 0x68, 0x69]));
  await call('fs.write', { path: P('bom.txt'), content: 'yo' });
  assert.equal(copy.calls.at(-1)[2], 'efbbbf796f');
  copy.set('old.txt', new Uint8Array([0x63, 0x61, 0x66, 0xe9]));
  await assert.rejects(call('fs.write', { path: P('old.txt'), content: 'x' }), code('E_NOTTEXT'));
  await assert.rejects(call('fs.write', { path: P('big.bin'), content: 'x' }), code('E_NOTTEXT', srvFlagText('binary')));
  await assert.rejects(call('fs.write', { path: P('huge.txt'), content: 'x'.repeat(1048577) }), code('E_TOOBIG', SRV_TOOBIG_TEXT));
  // Changed between the read and the save (another tab): E_CONFLICT with the new hash.
  copy.race = true;
  await assert.rejects(call('fs.write', { path: P('a.txt'), content: 'mine', baseHash: sha256(enc.encode('hello world\n')) }), (err) => {
    assert.equal(err.code, 'E_CONFLICT');
    assert.deepEqual(err.data, { hash: sha256(enc.encode('someone else\n')), mtime: TREE.changed, exists: true });
    return true;
  });
});

test('srv source: mkdir, rename, delete and search go to the copy with tree paths', async () => {
  const { call, copy, events } = make();
  assert.deepEqual(await call('fs.mkdir', { path: P('docs') }), { path: P('docs') });
  assert.deepEqual(await call('fs.rename', { from: P('src/b.js'), to: P('src/c.js') }), { from: P('src/b.js'), to: P('src/c.js') });
  assert.deepEqual(await call('fs.delete', { path: P('src'), recursive: true }), { path: P('src') });
  assert.deepEqual(copy.calls.slice(-3), [['mkdir', 'docs'], ['rename', 'src/b.js', 'src/c.js'], ['del', 'src', { recursive: true }]]);
  assert.deepEqual(events.filter((e) => e[0] === 'fs.changed')[1][1].changes, [{ path: P('src/b.js'), type: 'deleted' }, { path: P('src/c.js'), type: 'created' }]);
  await assert.rejects(call('fs.delete', { path: TOP }), code('E_BADPATH'));
  copy.set('lib/util.js', 'u');
  assert.deepEqual(await call('fs.search', { query: 'util' }), [P('lib/util.js')]);
  assert.deepEqual(await call('fs.search', { query: '*.txt', max: 10 }), [P('a.txt')]);
});

test('srv source: git.status against HEAD, read only; git.show HEAD and the index', async () => {
  const { call, copy } = make();
  copy.set('a.txt', 'changed\n');
  copy.edited.add('a.txt');
  copy.files.delete('src/b.js');
  copy.set('new.txt', 'n');
  const st = await call('git.status', {});
  assert.equal(st.available, true);
  assert.equal(st.repos.length, 1);
  const repo = st.repos[0];
  assert.equal(repo.root, TOP);
  assert.equal(repo.branch, 'main');
  assert.equal(repo.readOnly, true);
  assert.deepEqual(repo.changes.map((c) => [c.path, c.status, c.staged, c.edited]), [
    [P('a.txt'), 'M', false, true], [P('new.txt'), 'U', false, false], [P('src/b.js'), 'D', false, false],
  ]);
  assert.deepEqual(await call('git.show', { path: P('a.txt'), ref: 'HEAD' }), { path: P('a.txt'), ref: 'HEAD', exists: true, binary: false, content: 'hello\n' });
  assert.equal((await call('git.show', { path: P('a.txt'), ref: '~' })).content, 'hello\n', 'no index here: the index is HEAD');
  assert.equal((await call('git.show', { path: P('new.txt') })).exists, false);
  assert.equal((await call('git.show', { path: P('big.bin') })).binary, true);
  await assert.rejects(call('git.show', { path: P('a.txt'), ref: 'HEAD~1' }), code('E_NOMETHOD', NO_GIT));
  for (const m of ['git.commit', 'git.stage', 'git.discard', 'git.push', 'git.log', 'git.init']) await assert.rejects(call(m, {}), code('E_NOMETHOD', NO_GIT));
  await assert.rejects(call('pty.list', {}), code('E_UNSUPPORTED'));
  await assert.rejects(call('terminals.create', {}), code('E_UNSUPPORTED'));
  assert.deepEqual(await call('diagnostics.list', {}), []);
});

test('srv source: unsaved editors are kept in this browser, per project', async () => {
  const { call, events } = make();
  await call('buffer.put', { path: P('a.txt'), baseHash: 'h1', content: 'draft', origin: 'o1' });
  assert.deepEqual(events.filter((e) => e[0] === 'buffer.changed')[0][1], { ws: 'srv:g:1', path: P('a.txt'), op: 'put', by: { client: 'server-copy' } });
  assert.deepEqual(await call('buffer.list', {}), [{ path: P('a.txt'), baseHash: 'h1', origin: 'o1' }]);
  assert.equal((await call('buffer.get', { path: P('a.txt') })).content, 'draft');
  await call('buffer.drop', { path: P('a.txt') });
  await assert.rejects(call('buffer.get', { path: P('a.txt') }), code('E_NOTFOUND'));
});

test('srv source: the copy\'s events, the status bar item and its menu', async () => {
  const picked = [];
  const left = [];
  const { src, copy, host, events } = make({ onPick: () => picked.push(1), onLeave: () => left.push(1) });
  src.start();
  assert.deepEqual(copy.calls.at(-1), ['watch', 'open']);
  copy.emit('tree', { tag: T, moved: true });
  await new Promise((resolve) => { setImmediate(resolve); });
  await new Promise((resolve) => { setImmediate(resolve); });
  assert.ok(events.some((e) => e[0] === 'fs.changed' && e[1].overflow === true), 'a new tree: reload the files');
  assert.ok(host.titles > 0);
  const n = events.length;
  copy.emit('tree', { tag: 'cd'.repeat(16), moved: true });
  copy.emit('edits', { tag: 'cd'.repeat(16) });
  assert.equal(events.length, n, 'another tree: nothing');
  copy.emit('edits', { tag: T, done: [{ path: 'a.txt', how: 'copy', by: 'WINDOWS-PC', copy: 'a (website 2026-12-25 1000).txt' }] });
  assert.deepEqual(host.notes.at(-1), [srvKeptBothText('a.txt', 'WINDOWS-PC', 'a (website 2026-12-25 1000).txt'), 'info']);
  assert.ok(events.slice(n).some((e) => e[0] === 'git.changed') && events.slice(n).some((e) => e[0] === 'remote.changed'));
  copy.emit('edits', { tag: T, from: 'tab' });
  assert.ok(events.at(-1)[0] === 'fs.changed' && events.at(-1)[1].overflow, 'another tab saved: reload the files');
  assert.equal(src.remote.text, '$(cloud) Server copy');
  assert.match(src.remote.tooltip, /^The server copy of app, updated 5 min ago on WINDOWS-PC\./);
  const menu = src.remote.menu();
  assert.deepEqual(menu.map((i) => i.label), ['Open Another Project from the Server Copy…', 'Send Changes Now', 'Leave the Server Copy']);
  menu[0].run();
  menu[1].run();
  menu[2].run();
  assert.deepEqual([picked.length, left.length], [1, 1]);
  assert.deepEqual(copy.calls.find((c) => c[0] === 'flush'), ['flush', { timeoutMs: 5000 }]);
  await src.switchWindow();
  assert.equal(picked.length, 2, 'the title bar switcher picks another project');
  src.onShow();
  assert.ok(copy.calls.some((c) => c[0] === 'refresh'));
  src.dispose();
  assert.deepEqual(copy.calls.at(-1), ['unwatch']);
  assert.equal(copy.listeners('tree') + copy.listeners('edits') + copy.listeners('vault'), 0);
});
