// Conformance 30: fs.* (PROTOCOL.md §10.8) with the VS Code extension's assertions
// (vscode-extension/test/workbench.test.js, rpc.test.js), plus hashes, safe save and confinement.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { closeAll, delay, listTree, rejectsWith, rpc, samePath, sha256hex, SKIP, startStack } from './lib.mjs';

const MiB = 1024 * 1024;
const TMP_RE = /\.tp-[0-9a-f]{8}\.tmp$/;

describe('30 files', { skip: SKIP }, () => {
  let stack;
  let a;
  let ws;
  let root;
  const abs = (...p) => path.join(root, ...p);
  const bytesOf = (...p) => fs.readFileSync(abs(...p));

  before(async () => {
    stack = await startStack();
    const dir = path.join(stack.work, 'proj');
    fs.mkdirSync(dir, { recursive: true });
    root = fs.realpathSync.native(dir);
    // The extension's listing fixture.
    fs.mkdirSync(abs('lst', 'sub'), { recursive: true });
    fs.mkdirSync(abs('lst', 'Zdir'), { recursive: true });
    fs.writeFileSync(abs('lst', 'a.txt'), 'alpha\nline 2\n');
    fs.writeFileSync(abs('lst', 'b.txt'), 'b');
    fs.writeFileSync(abs('lst', 'blob.dat'), Buffer.from([0x50, 0x4b, 0x00, 0x01, 0x02]));
    fs.writeFileSync(abs('a.txt'), 'alpha\n');
    fs.mkdirSync(abs('src'));
    fs.writeFileSync(abs('src', 'App.tsx'), 'export {}\n');
    for (let i = 1; i <= 5; i++) fs.writeFileSync(abs('src', `zq${i}.txt`), String(i));
    fs.mkdirSync(abs('node_modules', 'pkg'), { recursive: true });
    fs.writeFileSync(abs('node_modules', 'app.js'), '');
    fs.writeFileSync(abs('node_modules', 'pkg', 'App.tsx'), '');
    fs.writeFileSync(abs('bom.ps1'), Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from('Write-Host "é"\r\n', 'utf8')]));
    fs.writeFileSync(abs('legacy.bat'), Buffer.from([0x61, 0xe9, 0x62, 0x0d, 0x0a])); // "aéb\r\n" in Windows-1252
    fs.writeFileSync(abs('big.txt'), Buffer.alloc(2 * MiB + 100, 0x61));
    // Outside the workspace: a sibling sharing the name prefix, and a target for a symlink.
    fs.mkdirSync(path.join(stack.work, 'proj2'), { recursive: true });
    fs.writeFileSync(path.join(stack.work, 'proj2', 'f.txt'), 'sibling');
    fs.writeFileSync(path.join(stack.work, 'outside.txt'), 'outside');

    a = await rpc(stack.port, stack.token, { device: 'Conformance A' });
    ws = (await a.call('workspace.open', { path: dir })).ws;
  });
  after(closeAll);

  test('fs.list: folders first, natural order, nothing hidden; errors', async () => {
    const r = await a.call('fs.list', { ws, path: 'lst' });
    assert.ok(samePath(r.path, abs('lst')), r.path);
    assert.deepEqual(
      r.entries.map((e) => `${e.type}:${e.name}`),
      ['dir:sub', 'dir:Zdir', 'file:a.txt', 'file:b.txt', 'file:blob.dat'],
    );
    const ea = r.entries.find((e) => e.name === 'a.txt');
    assert.equal(ea.size, 13);
    assert.ok(ea.mtime > 0);
    assert.ok(!r.truncated);

    const top = await a.call('fs.list', { ws });
    assert.ok(samePath(top.path, root), 'the default is the first root');
    assert.ok(top.entries.some((e) => e.name === 'node_modules' && e.type === 'dir'), 'node_modules is listed');
    const abso = await a.call('fs.list', { ws, path: abs('lst') });
    assert.equal(abso.entries.length, 5);

    await rejectsWith(a.call('fs.list', { ws, path: 'no/such/dir' }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(a.call('fs.list', { ws, path: 'a.txt' }), 'E_NOTDIR');
  });

  test('fs.stat / fs.mkdir', async () => {
    const st = await a.call('fs.stat', { ws, path: 'a.txt' });
    assert.ok(samePath(st.path, abs('a.txt')));
    assert.equal(st.exists, true);
    assert.equal(st.type, 'file');
    assert.equal(st.size, 6);
    assert.ok(st.mtime > 0);
    assert.equal(typeof st.ctime, 'number');
    assert.equal(st.readonly, false);
    assert.equal((await a.call('fs.stat', { ws, path: 'src' })).type, 'dir');
    const none = await a.call('fs.stat', { ws, path: 'nope.txt' });
    assert.deepEqual(Object.keys(none).sort(), ['exists', 'path']);
    assert.equal(none.exists, false);
    assert.ok(samePath(none.path, abs('nope.txt')));
    await rejectsWith(a.call('fs.stat', { ws }), 'E_BADPARAM', /path/);

    const made = await a.call('fs.mkdir', { ws, path: 'made/inner' });
    assert.ok(samePath(made.path, abs('made', 'inner')));
    assert.ok(fs.statSync(abs('made', 'inner')).isDirectory());
    await rejectsWith(a.call('fs.mkdir', { ws, path: 'made/inner' }), 'E_EXISTS', /already exists/);
    await rejectsWith(a.call('fs.mkdir', { ws, path: 'a.txt' }), 'E_EXISTS', /already exists/);
  });

  test('fs.rename: plain, case-only, refusals, overwrite', async () => {
    fs.writeFileSync(abs('r1.txt'), 'one');
    const r = await a.call('fs.rename', { ws, from: 'r1.txt', to: 'r2.txt' });
    assert.ok(samePath(r.from, abs('r1.txt')) && samePath(r.to, abs('r2.txt')), JSON.stringify(r));
    assert.equal(fs.readFileSync(abs('r2.txt'), 'utf8'), 'one');
    assert.ok(!fs.existsSync(abs('r1.txt')));
    await a.call('fs.rename', { ws, from: abs('r2.txt'), to: abs('src', 'r3.txt') });
    assert.equal(fs.readFileSync(abs('src', 'r3.txt'), 'utf8'), 'one');

    // Case-only rename (case-insensitive file systems included).
    fs.writeFileSync(abs('Case.txt'), 'c');
    await a.call('fs.rename', { ws, from: 'Case.txt', to: 'case.txt' });
    const names = fs.readdirSync(root);
    assert.ok(names.includes('case.txt') && !names.includes('Case.txt'), names.join(','));
    // Identical names: a no-op that still answers.
    const same = await a.call('fs.rename', { ws, from: 'case.txt', to: 'case.txt' });
    assert.ok(samePath(same.from, abs('case.txt')));

    await rejectsWith(a.call('fs.rename', { ws, from: 'src/r3.txt', to: 'a.txt' }), 'E_EXISTS', /already exists/);
    await rejectsWith(a.call('fs.rename', { ws, from: 'ghost.txt', to: 'g2.txt' }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(a.call('fs.rename', { ws, from: 'src/r3.txt', to: 'nodir/r3.txt' }), 'E_NOTFOUND');
    await rejectsWith(a.call('fs.rename', { ws, from: root, to: 'moved' }), 'E_REFUSED', /is a workspace folder/);
    assert.ok(fs.existsSync(root));
    await rejectsWith(a.call('fs.rename', { ws, from: 'src/r3.txt' }), 'E_BADPARAM', /to/);

    fs.writeFileSync(abs('o1.txt'), 'new');
    fs.writeFileSync(abs('o2.txt'), 'old');
    await a.call('fs.rename', { ws, from: 'o1.txt', to: 'o2.txt', overwrite: true });
    assert.equal(fs.readFileSync(abs('o2.txt'), 'utf8'), 'new');
    assert.ok(!fs.existsSync(abs('o1.txt')));
    await rejectsWith(a.call('fs.rename', { ws, from: 'o2.txt', to: 'made', overwrite: true }), 'E_EXISTS');
  });

  test('fs.delete: trash, refusals, recursive, permanent', async () => {
    fs.writeFileSync(abs('del.txt'), 'x');
    const r = await a.call('fs.delete', { ws, path: 'del.txt' });
    assert.ok(samePath(r.path, abs('del.txt')));
    assert.equal(r.trash, true, 'moved to the trash / Recycle Bin');
    assert.ok(!fs.existsSync(abs('del.txt')), 'gone from the folder');

    fs.mkdirSync(abs('full', 'deep'), { recursive: true });
    fs.writeFileSync(abs('full', 'deep', 'f.txt'), 'x');
    await rejectsWith(a.call('fs.delete', { ws, path: 'full' }), 'E_NOTEMPTY', /not empty: pass recursive:true/);
    assert.ok(fs.existsSync(abs('full', 'deep', 'f.txt')));
    const perm = await a.call('fs.delete', { ws, path: 'full', recursive: true, useTrash: false });
    assert.equal(perm.trash, false);
    assert.ok(!fs.existsSync(abs('full')));

    fs.mkdirSync(abs('empty'));
    await a.call('fs.delete', { ws, path: 'empty', useTrash: false });
    assert.ok(!fs.existsSync(abs('empty')));

    await rejectsWith(a.call('fs.delete', { ws, path: root, recursive: true }), 'E_REFUSED', /is a workspace folder/);
    assert.ok(fs.existsSync(abs('a.txt')));
    await rejectsWith(a.call('fs.delete', { ws, path: 'gone.txt' }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(a.call('fs.delete', { ws }), 'E_BADPARAM', /path/);
  });

  test('fs.read: hash, encodings, binary, the 2 MiB cap', async () => {
    const plain = await a.call('fs.read', { ws, path: 'a.txt' });
    assert.equal(plain.content, 'alpha\n');
    assert.equal(plain.encoding, 'utf8');
    assert.equal(plain.binary, false);
    assert.equal(plain.truncated, false);
    assert.equal(plain.isDirty, false);
    assert.equal(plain.languageId, 'plaintext');
    assert.equal(plain.size, 6);
    assert.ok(plain.mtime > 0);
    assert.ok(samePath(plain.path, abs('a.txt')));
    assert.equal(plain.hash, sha256hex(bytesOf('a.txt')), 'sha256 of the bytes on disk');

    const bom = await a.call('fs.read', { ws, path: 'bom.ps1' });
    assert.equal(bom.content, 'Write-Host "é"\r\n', 'BOM stripped, line endings verbatim');
    assert.equal(bom.encoding, 'utf8bom');
    assert.equal(bom.hash, sha256hex(bytesOf('bom.ps1')), 'the hash includes the BOM');
    assert.equal(bom.languageId, 'powershell');

    const legacy = await a.call('fs.read', { ws, path: 'legacy.bat' });
    assert.equal(legacy.encoding, 'windows-1252');
    assert.equal(legacy.content, 'aéb\r\n', 'shown correctly, not as U+FFFD');

    const bin = await a.call('fs.read', { ws, path: abs('lst', 'blob.dat') });
    assert.equal(bin.binary, true);
    assert.equal(bin.content, '');
    assert.equal(bin.truncated, false);
    assert.ok(bin.encoding === undefined || bin.encoding === null);
    assert.equal(bin.hash, sha256hex(bytesOf('lst', 'blob.dat')));

    const big = await a.call('fs.read', { ws, path: 'big.txt' });
    assert.equal(big.truncated, true);
    assert.equal(big.content.length, 2 * MiB);
    assert.equal(big.size, 2 * MiB + 100);
    assert.equal(big.hash, sha256hex(bytesOf('big.txt')), 'the hash of the whole file');

    await rejectsWith(a.call('fs.read', { ws, path: 'src' }), 'E_ISDIR', /is a directory/);
    await rejectsWith(a.call('fs.read', { ws, path: 'nope.txt' }), 'E_NOTFOUND', /does not exist/);
  });

  test('fs.blob: parts as base64, past the end, limits, the errors of fs.read', async () => {
    const pic = Buffer.alloc(300 * 1024 + 7);
    for (let i = 0; i < pic.length; i++) pic[i] = (i * 31) % 256;
    fs.writeFileSync(abs('pic.png'), pic);
    const st = await a.call('fs.stat', { ws, path: 'pic.png' });
    const parts = [];
    let offset = 0;
    for (;;) {
      const r = await a.call('fs.blob', { ws, path: 'pic.png', offset, length: 100_000 });
      assert.ok(samePath(r.path, abs('pic.png')));
      assert.equal(r.size, pic.length);
      assert.equal(r.mtime, st.mtime);
      assert.equal(r.offset, offset);
      const part = Buffer.from(r.data, 'base64');
      assert.equal(part.toString('base64'), r.data, 'standard base64, padded');
      parts.push(part);
      offset += part.length;
      if (r.eof) break;
      assert.equal(part.length, 100_000);
    }
    assert.equal(parts.length, 4);
    assert.ok(Buffer.concat(parts).equals(pic), 'the parts join to the file');

    const first = await a.call('fs.blob', { ws, path: 'pic.png' });
    assert.equal(first.offset, 0);
    assert.equal(first.eof, false);
    assert.ok(Buffer.from(first.data, 'base64').equals(pic.subarray(0, 256 * 1024)), '256 KiB by default');
    const whole = await a.call('fs.blob', { ws, path: abs('pic.png'), length: MiB });
    assert.equal(whole.eof, true);
    assert.ok(Buffer.from(whole.data, 'base64').equals(pic));
    const past = await a.call('fs.blob', { ws, path: 'pic.png', offset: pic.length + 5 });
    assert.deepEqual({ size: past.size, data: past.data, eof: past.eof }, { size: pic.length, data: '', eof: true });

    for (const length of [0, -1, MiB + 1, 1.5, '10']) {
      await rejectsWith(a.call('fs.blob', { ws, path: 'pic.png', length }), 'E_BADPARAM', /length/);
    }
    await rejectsWith(a.call('fs.blob', { ws, path: 'pic.png', offset: -1 }), 'E_BADPARAM', /offset/);
    await rejectsWith(a.call('fs.blob', { ws }), 'E_BADPARAM', /path/);
    await rejectsWith(a.call('fs.blob', { ws, path: 'src' }), 'E_ISDIR', /is a directory/);
    await rejectsWith(a.call('fs.blob', { ws, path: 'nope.png' }), 'E_NOTFOUND', /does not exist/);
    await rejectsWith(a.call('fs.blob', { ws, path: '../outside.txt' }), 'E_OUTSIDE');
    await rejectsWith(a.call('fs.blob', { ws, path: path.join(stack.work, 'outside.txt') }), 'E_OUTSIDE');
  });

  test('fs.write: create with parents, BOM kept, legacy and binary refused', async () => {
    const w = await a.call('fs.write', { ws, path: 'new/deep/file.js', content: 'x = 1\n' });
    assert.ok(samePath(w.path, abs('new', 'deep', 'file.js')));
    assert.equal(fs.readFileSync(abs('new', 'deep', 'file.js'), 'utf8'), 'x = 1\n');
    assert.equal(w.hash, sha256hex(Buffer.from('x = 1\n')));
    assert.equal(w.size, 6);
    assert.ok(w.mtime > 0);
    assert.equal((await a.call('fs.read', { ws, path: 'new/deep/file.js' })).languageId, 'javascript');

    const wb = await a.call('fs.write', { ws, path: 'bom.ps1', content: 'Write-Host "è"\r\n' });
    assert.deepEqual([...bytesOf('bom.ps1').subarray(0, 3)], [0xef, 0xbb, 0xbf], 'BOM kept');
    assert.equal(fs.readFileSync(abs('bom.ps1'), 'utf8'), '\uFEFFWrite-Host "è"\r\n');
    assert.equal(wb.hash, sha256hex(bytesOf('bom.ps1')), 'the hash of the bytes written');

    const before = bytesOf('legacy.bat');
    await rejectsWith(a.call('fs.write', { ws, path: 'legacy.bat', content: 'aéb changed\r\n' }), 'E_NOTTEXT', /not UTF-8/);
    assert.deepEqual(bytesOf('legacy.bat'), before, 'file untouched');
    const blob = bytesOf('lst', 'blob.dat');
    await rejectsWith(a.call('fs.write', { ws, path: 'lst/blob.dat', content: 'text' }), 'E_NOTTEXT');
    assert.deepEqual(bytesOf('lst', 'blob.dat'), blob);
    await rejectsWith(a.call('fs.write', { ws, path: 'src', content: 'x' }), 'E_ISDIR');
    await rejectsWith(a.call('fs.write', { ws, path: 'x.txt' }), 'E_BADPARAM', /content/);
  });

  test('fs.write: safe save with baseHash', async () => {
    fs.writeFileSync(abs('safe.txt'), 'v1\n');
    const r1 = await a.call('fs.read', { ws, path: 'safe.txt' });
    const w = await a.call('fs.write', { ws, path: 'safe.txt', content: 'v2\n', baseHash: r1.hash });
    assert.equal(w.hash, sha256hex(Buffer.from('v2\n')));
    assert.equal(fs.readFileSync(abs('safe.txt'), 'utf8'), 'v2\n');

    // Stale: the file changed since r1 was read.
    const stale = await rejectsWith(a.call('fs.write', { ws, path: 'safe.txt', content: 'v3\n', baseHash: r1.hash }), 'E_CONFLICT', /changed on disk/);
    assert.equal(stale.data.hash, w.hash, 'data.hash is the current hash');
    assert.equal(stale.data.exists, true);
    assert.ok(stale.data.mtime > 0);
    assert.equal(fs.readFileSync(abs('safe.txt'), 'utf8'), 'v2\n', 'unchanged');

    // null: create only.
    const exists = await rejectsWith(a.call('fs.write', { ws, path: 'safe.txt', content: 'v4\n', baseHash: null }), 'E_CONFLICT', /already exists/);
    assert.equal(exists.data.exists, true);
    assert.equal(exists.data.hash, w.hash);
    const created = await a.call('fs.write', { ws, path: 'created.txt', content: 'c\n', baseHash: null });
    assert.equal(created.hash, sha256hex(Buffer.from('c\n')));

    // A hash for a file that does not exist (deleted on the PC meanwhile).
    const gone = await rejectsWith(a.call('fs.write', { ws, path: 'never.txt', content: 'x', baseHash: 'a'.repeat(64) }), 'E_CONFLICT');
    assert.deepEqual(gone.data, { hash: null, mtime: 0, exists: false });
    assert.ok(!fs.existsSync(abs('never.txt')));
    await rejectsWith(a.call('fs.write', { ws, path: 'safe.txt', content: 'x', baseHash: 'A'.repeat(64) }), 'E_BADPARAM', /baseHash/);
  });

  test('confinement: .., outside paths, a sibling with the same prefix, a malformed ws', async () => {
    await rejectsWith(a.call('fs.read', { ws, path: '../outside.txt' }), 'E_OUTSIDE', /'\.\.' is not allowed/);
    await rejectsWith(a.call('fs.write', { ws, path: 'src/../../x.txt', content: 'x' }), 'E_OUTSIDE');
    await rejectsWith(a.call('fs.read', { ws, path: path.join(stack.work, 'outside.txt') }), 'E_OUTSIDE', /is outside the workspace folder/);
    await rejectsWith(a.call('fs.read', { ws, path: path.join(stack.work, 'proj2', 'f.txt') }), 'E_OUTSIDE');
    await rejectsWith(a.call('fs.delete', { ws, path: path.join(stack.work, 'outside.txt'), useTrash: false }), 'E_OUTSIDE');
    assert.ok(fs.existsSync(path.join(stack.work, 'outside.txt')));

    const before = listTree(stack.data);
    await rejectsWith(a.call('fs.list', { ws: '../../x' }), 'E_BADPARAM', /ws/);
    await rejectsWith(a.call('fs.read', { ws: '..\\..\\x', path: 'a.txt' }), 'E_BADPARAM', /ws/);
    assert.deepEqual(listTree(stack.data), before, 'nothing created under the data folder');
    assert.ok(!fs.existsSync(path.join(stack.base, 'x')) && !fs.existsSync(path.join(stack.data, 'x')));
  });

  test('a symlink to outside: reads work, writes are refused', async (t) => {
    const link = abs('link.txt');
    try {
      fs.symlinkSync(path.join(stack.work, 'outside.txt'), link, 'file');
    } catch (err) {
      t.skip(`cannot create a symlink here (${err.code})`);
      return;
    }
    const r = await a.call('fs.read', { ws, path: 'link.txt' });
    assert.equal(r.content, 'outside');
    await rejectsWith(a.call('fs.write', { ws, path: 'link.txt', content: 'changed' }), 'E_OUTSIDE', /symbolic link/);
    assert.equal(fs.readFileSync(path.join(stack.work, 'outside.txt'), 'utf8'), 'outside');
  });

  test('safe-save temp files never show up in fs.changed', async () => {
    await a.call('fs.watch', { ws });
    a.events.length = 0;
    await a.call('fs.write', { ws, path: 'watched.txt', content: 'w1\n' });
    await a.call('fs.write', { ws, path: 'watched.txt', content: 'w2\n' });
    await a
      .waitEvent('fs.changed', (p) => p.overflow || (p.changes || []).some((c) => /watched\.txt$/.test(c.path)), 10_000)
      .catch(() => null);
    await delay(1500);
    const tmpNames = a.eventsOf('fs.changed').flatMap((e) => (e.p.changes || []).map((c) => c.path)).filter((p) => TMP_RE.test(p));
    assert.deepEqual(tmpNames, []);
    assert.deepEqual(fs.readdirSync(root).filter((n) => TMP_RE.test(n)), [], 'no temp file left behind');
  });

  test('fs.search: file-name glob, node_modules skipped, max, a query with /', async () => {
    const r = await a.call('fs.search', { ws, query: '[aA]pp' });
    assert.ok(r.some((p) => samePath(p, abs('src', 'App.tsx'))), JSON.stringify(r));
    assert.ok(!r.some((p) => /node_modules/.test(p)), 'node_modules skipped');
    assert.equal((await a.call('fs.search', { ws, query: 'zq', max: 3 })).length, 3);
    assert.equal((await a.call('fs.search', { ws, query: 'zq' })).length, 5);
    const slash = await a.call('fs.search', { ws, query: 'src/App' });
    assert.ok(slash.some((p) => samePath(p, abs('src', 'App.tsx'))), JSON.stringify(slash));
    assert.deepEqual(await a.call('fs.search', { ws, query: 'no-such-file-anywhere' }), []);
    await rejectsWith(a.call('fs.search', { ws }), 'E_BADPARAM', /query/);
  });

  test('fs.roots and browsing folders without a workspace', async () => {
    const roots = await a.call('fs.roots', {});
    assert.ok(roots.some((x) => x.kind === 'home' && samePath(x.path, os.homedir())), JSON.stringify(roots));
    for (const x of roots) assert.ok(['home', 'drive', 'volume'].includes(x.kind) && typeof x.name === 'string');

    const home = await a.call('fs.list', { path: os.homedir(), dirsOnly: true });
    assert.ok(home.entries.every((e) => e.type === 'dir'), 'folders only');
    const work = await a.call('fs.list', { path: stack.work, dirsOnly: true });
    const names = work.entries.map((e) => e.name);
    assert.ok(names.includes('proj') && names.includes('proj2'), names.join(','));
    assert.ok(!names.includes('outside.txt'));
    await rejectsWith(a.call('fs.list', { path: 'relative/dir', dirsOnly: true }), 'E_BADPARAM');
  });
});
