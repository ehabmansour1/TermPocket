// Pictures in the editors (web/js/images.js, imageview.js, wb/source-server.js fs.blob / git.blob): file
// names and first bytes → type, reading in parts, the state a picture goes through, zoom steps, and the
// TIFF / HEIC decoders as agent/scripts/vendor.js writes them (skipped when they are not installed).
// In Node, without a page: e2e/images.e2e.mjs shows real pictures in Chrome.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';
import { pathToFileURL } from 'node:url';
import { deflateSync, gunzipSync } from 'node:zlib';

import {
  imageTypeOf, sniffType, typeName, fromBase64, readBlob, createPicture, orient, decodeTiff, decodeHeic, isOldPc, MAX_BYTES, ASK_BYTES,
} from '../../web/js/images.js';
import { RpcError } from '../../web/js/conn.js';
import { createServerSource } from '../../web/js/wb/source-server.js';
import { resolveSource } from '../../web/js/wb/source.js';
import { vendorImages } from '../scripts/vendor.js';

// imageview.js loads ui.js, which looks at the page.
globalThis.window = { isSecureContext: true, addEventListener() {}, matchMedia: () => ({ matches: false, addEventListener() {} }) };
globalThis.document = { addEventListener() {}, documentElement: { classList: { toggle() {}, add() {} } } };
const { fitScale, zoomStep } = await import('../../web/js/imageview.js');

const b64 = (b) => Buffer.from(b).toString('base64');
const bytesOf = (...parts) => new Uint8Array(Buffer.concat(parts.map((p) => (typeof p === 'string' ? Buffer.from(p, 'latin1') : Buffer.from(p)))));
const code = (c) => (err) => { assert.equal(err.code, c); return true; };

/** A PC with files: fs.stat, fs.blob, git.blob (path@ref). onCall(method, params) runs before each answer. */
function fakePc(files, onCall = () => {}) {
  const calls = [];
  const call = async (m, p) => {
    calls.push([m, p.offset ?? null, p.length ?? null]);
    onCall(m, p, calls.length);
    const f = files[p.ref === undefined ? p.path : `${p.path}@${p.ref}`];
    if (m === 'fs.stat') return f ? { exists: true, size: f.size ?? f.bytes.length, mtime: f.mtime } : { exists: false };
    if (!f) {
      if (m === 'git.blob') return { exists: false, size: 0, offset: 0, data: '', eof: true };
      throw new RpcError('not found', m, 'E_NOTFOUND');
    }
    const size = f.size ?? f.bytes.length;
    const part = f.bytes.subarray(p.offset, p.offset + p.length);
    return { path: p.path, size, mtime: f.mtime, exists: true, offset: p.offset, data: b64(part), eof: p.offset + part.length >= size };
  };
  return { call, calls };
}

test('images: the type of a file name', () => {
  for (const [name, mime, kind] of [
    ['C:\\a\\Photo.JPG', 'image/jpeg', 'native'], ['a/b.png', 'image/png', 'native'], ['x.webp', 'image/webp', 'native'], ['x.avif', 'image/avif', 'native'],
    ['favicon.ico', 'image/x-icon', 'native'], ['x.bmp', 'image/bmp', 'native'], ['logo.SVG', 'image/svg+xml', 'svg'],
    ['scan.tif', 'image/tiff', 'tiff'], ['scan.tiff', 'image/tiff', 'tiff'], ['IMG_1.HEIC', 'image/heic', 'heic'], ['a.heif', 'image/heic', 'heic'],
  ]) assert.deepEqual({ ...imageTypeOf(name) }, { mime, kind }, name);
  for (const name of ['a.js', 'png', 'folder.png/readme', 'a.png.txt', 'a.constructor', '', null, undefined]) assert.equal(imageTypeOf(name), null, String(name));
});

test('images: the first bytes say the real type', () => {
  for (const [b, name] of [
    [bytesOf('\x89PNG\r\n\x1a\n'), 'PNG'], [bytesOf([0xff, 0xd8, 0xff, 0xe0]), 'JPEG'], [bytesOf('GIF89a'), 'GIF'], [bytesOf('RIFF\0\0\0\0WEBPVP8 '), 'WebP'],
    [bytesOf('BM\0\0\0\0'), 'BMP'], [bytesOf([0, 0, 1, 0, 1, 0]), 'ICO'], [bytesOf('II*\0\x08\0\0\0'), 'TIFF'], [bytesOf('MM\0*\0\0\0\x08'), 'TIFF'],
    [bytesOf('\0\0\0\x18ftypheic\0\0\0\0mif1heic'), 'HEIC'], [bytesOf('\0\0\0\x1cftypmif1\0\0\0\0mif1avifmiaf'), 'AVIF'],
    [bytesOf('\xef\xbb\xbf<?xml version="1.0"?>\n<!-- x -->\n<svg xmlns="http://www.w3.org/2000/svg"/>'), 'SVG'], [bytesOf('  <svg>'), 'SVG'],
  ]) assert.equal(typeName(sniffType(b)), name);
  for (const s of ['', 'abc', 'hello world', '<html><svg></html>', '\0\0\0\x18ftypisom\0\0\0\0isommp42']) assert.equal(sniffType(bytesOf(s)), null, s);
});

test('images: readBlob puts the parts together and reports progress', async () => {
  const bytes = Uint8Array.from({ length: 2500 }, (_, i) => (i * 7) % 256);
  const pc = fakePc({ 'a.png': { bytes, mtime: 5 }, 'a.png@HEAD': { bytes: bytes.subarray(0, 10), mtime: undefined }, 'empty.png': { bytes: new Uint8Array(0), mtime: 1 } });
  const progress = [];
  const r = await readBlob(pc.call, { path: 'a.png', chunk: 1000, onProgress: (...a) => progress.push(a) });
  assert.deepEqual([...r.bytes], [...bytes]);
  assert.deepEqual([r.size, r.mtime, r.exists], [2500, 5, true]);
  assert.deepEqual(pc.calls, [['fs.blob', 0, 1000], ['fs.blob', 1000, 1000], ['fs.blob', 2000, 1000]]);
  assert.deepEqual(progress, [[1000, 2500], [2000, 2500], [2500, 2500]]);
  assert.equal((await readBlob(pc.call, { path: 'a.png', ref: 'HEAD', chunk: 1000 })).bytes.length, 10);
  assert.equal((await readBlob(pc.call, { path: 'b.png', ref: 'HEAD', chunk: 1000 })).exists, false);
  assert.equal((await readBlob(pc.call, { path: 'empty.png', chunk: 1000 })).bytes.length, 0);
  assert.deepEqual([...fromBase64(b64([0, 255, 128]))], [0, 255, 128]);
});

test('images: a file that changes while it is read is read again, at most twice; too large; stopped', async () => {
  const f = { bytes: new Uint8Array(30).fill(1), mtime: 1 };
  let pc = fakePc({ 'a.png': f }, (m, p, n) => { if (n === 2) { f.bytes = new Uint8Array(25).fill(2); f.mtime = 2; } });
  assert.deepEqual([...(await readBlob(pc.call, { path: 'a.png', chunk: 10 })).bytes], [...new Uint8Array(25).fill(2)]);
  pc = fakePc({ 'a.png': f }, () => { f.mtime++; });
  await assert.rejects(readBlob(pc.call, { path: 'a.png', chunk: 10 }), /keeps changing/);
  assert.equal(pc.calls.length, 6, 'three times two parts');
  pc = fakePc({ 'a.png': { bytes: new Uint8Array(10), size: MAX_BYTES + 1, mtime: 1 } });
  await assert.rejects(readBlob(pc.call, { path: 'a.png', chunk: 10 }), /100 MB/);
  const ctrl = new AbortController();
  pc = fakePc({ 'a.png': { bytes: new Uint8Array(30), mtime: 1 } }, () => ctrl.abort());
  await assert.rejects(readBlob(pc.call, { path: 'a.png', chunk: 10, signal: ctrl.signal }), { name: 'AbortError' });
  assert.equal(pc.calls.length, 1);
});

/* ------------------------------------------------------------------------- the picture of an editor */

/** The page's part: every Blob becomes an <img> of 4 × 3, 'bad' bytes do not. */
function fakePage() {
  const urls = new Map();
  let n = 0;
  const { createObjectURL, revokeObjectURL } = URL;
  URL.createObjectURL = (blob) => { const u = `blob:${++n}`; urls.set(u, blob); return u; };
  URL.revokeObjectURL = (u) => { urls.delete(u); };
  globalThis.Image = class {
    naturalWidth = 4;
    naturalHeight = 3;
    set src(u) { urls.get(u).text().then((t) => (t.includes('bad') ? this.onerror() : this.onload())); }
  };
  return { urls, restore() { URL.createObjectURL = createObjectURL; URL.revokeObjectURL = revokeObjectURL; delete globalThis.Image; } };
}
const png = (s) => bytesOf('\x89PNG', s);

test('images: a picture is loaded, kept while it did not change, loaded again when it did, released', async () => {
  const page = fakePage();
  try {
    const file = { bytes: png('one'), mtime: 1 };
    const files = { 'a.png': file };
    const pc = fakePc(files);
    const states = [];
    const p = createPicture({ call: pc.call, path: 'a.png', local: true, onChange: (x) => states.push(x.state) });
    await p.load();
    assert.deepEqual([p.state, p.pic.width, p.pic.height, p.pic.size, typeName(p.pic.type)], ['ready', 4, 3, 7, 'PNG']);
    assert.equal(states[0], 'loading');
    const { url } = p.pic;
    await p.changed();
    assert.equal(p.pic.url, url, 'the same size and time: not read again');
    Object.assign(file, { bytes: png('three'), mtime: 2 });
    states.length = 0;
    await p.changed();
    assert.deepEqual([p.state, p.pic.size, states], ['ready', 9, ['ready']], 'the old one stays until the new one is there');
    assert.deepEqual([...page.urls.keys()], [p.pic.url], 'the old URL was given back');
    Object.assign(file, { bytes: png('bad'), mtime: 3 });
    await p.changed();
    assert.equal(p.state, 'error');
    assert.match(p.error, /damaged/);
    assert.equal(p.lost, false);
    delete files['a.png'];
    await p.changed();
    assert.equal(p.state, 'missing');
    files['a.png'] = { bytes: png('back'), mtime: 4 };
    await p.changed();
    assert.equal(p.state, 'ready');
    p.release();
    assert.equal(page.urls.size, 0);
  } finally { page.restore(); }
});

test('images: released while it loads: nothing is left and nobody is told', async () => {
  const page = fakePage();
  try {
    let told = 0;
    let p = null;
    const pc = fakePc({ 'a.png': { bytes: png('x'.repeat(50)), mtime: 1 } }, () => { p.release(); told = 0; });
    p = createPicture({ call: pc.call, path: 'a.png', local: true, onChange: () => { told++; } });
    await p.load();
    assert.deepEqual([told, page.urls.size, pc.calls.length], [0, 0, 1]);
  } finally { page.restore(); }
});

test('images: over the network a large picture is asked about first; an older PC; the connection', async () => {
  const page = fakePage();
  try {
    const bytes = new Uint8Array(ASK_BYTES + 5);
    bytes.set(png(''));
    const pc = fakePc({ 'a.png': { bytes, mtime: 1 }, 'big.png': { bytes: new Uint8Array(1), size: MAX_BYTES + 1, mtime: 1 }, 'a.png@HEAD': { bytes } });
    const p = createPicture({ call: pc.call, path: 'a.png' });
    await p.load();
    assert.deepEqual([p.state, p.size, pc.calls], ['ask', bytes.length, [['fs.stat', null, null]]], 'nothing was downloaded');
    await p.load({ big: true });
    assert.equal(p.state, 'ready');
    const head = createPicture({ call: pc.call, path: 'a.png', ref: 'HEAD' });
    await head.load();
    assert.equal(head.state, 'ask');
    const big = createPicture({ call: pc.call, path: 'big.png' });
    await big.load();
    assert.deepEqual([big.state, /100 MB/.test(big.error)], ['error', true]);

    const old = createPicture({ call: async () => { throw new RpcError('unknown method: fs.blob', 'fs.blob', 'E_NOMETHOD'); }, path: 'a.png', local: true });
    await old.load();
    assert.equal(old.state, 'old');
    assert.equal(isOldPc(new RpcError('Git runs on your computers.', 'git.blob', 'E_NOMETHOD')), false, 'the server copy has the method');

    let down = true;
    const net = createPicture({ call: (m, q) => (down ? Promise.reject(new RpcError('Not connected', m, 'E_NET')) : pc.call(m, q)), path: 'a.png', local: true });
    await net.load();
    assert.deepEqual([net.state, net.lost, net.error], ['error', true, 'Not connected']);
    down = false;
    await net.changed();
    assert.deepEqual([net.state, net.lost], ['ready', false]);
    down = true;
    await net.changed();
    assert.equal(net.state, 'ready', 'the one on screen stays');
  } finally { page.restore(); }
});

test('images: fit never enlarges; zoom steps', () => {
  assert.equal(fitScale(100, 50, 1000, 1000), 1);
  assert.equal(fitScale(2000, 50, 1000, 1000), 0.5);
  assert.equal(fitScale(100, 4000, 1000, 1000), 0.25);
  assert.equal(fitScale(100, 100, 0, 0), 1);
  assert.deepEqual([zoomStep(1, 1), zoomStep(1, -1), zoomStep(0.37, 1), zoomStep(0.37, -1), zoomStep(20, 1), zoomStep(0.1, -1), zoomStep(0.02, -1)], [1.5, 0.9, 0.4, 0.3, 20, 0.1, 0.02]);
});

/* ------------------------------------------------------------------------- the server copy */

test('images: the server copy answers fs.blob and git.blob from its own bytes', async () => {
  const now = bytesOf(Uint8Array.from({ length: 700 }, (_, i) => i % 256));
  const head = bytesOf([1, 2, 3]);
  const reads = [];
  const files = new Map([['img/a.png', { oid: 'new', size: 700, flag: 'k', mode: '100644' }]]);
  const copy = {
    async view() { return { files, dirs: new Map([['', new Map()], ['img', new Map()]]), edited: new Set(), lower: new Map() }; },
    async head() { return new Map([['img/a.png', { oid: 'old', size: 3, flag: 'k' }]]); },
    async read(tag, rel) {
      reads.push(rel);
      if (!files.has(rel)) throw new RpcError('was not found', 'srvcopy', 'E_NOTFOUND');
      return { bytes: now, ...files.get(rel), layer: 'tree' };
    },
    async readHead(tag, rel) { reads.push(`HEAD ${rel}`); return rel === 'img/a.png' ? { bytes: head, oid: 'old', size: 3 } : null; },
    async tree() { return {}; }, projects: () => [], on: () => () => {}, watch: () => () => {}, async refresh() {},
    edits: { status: () => ({}), pending: () => 0 }, buffers: {},
  };
  const tree = { tag: 'ab'.repeat(16), top: 'C:\\src\\app', name: 'app', changed: 1000, at: 1000, machine: { id: 'PC1', name: 'WINDOWS-PC' } };
  const src = resolveSource(createServerSource({ copy, group: { group: { id: 'g:1', name: 'app', members: [] }, tag: tree.tag, entry: {}, tree }, now: () => 2000 }), { renderTitle() {}, notify() {} });
  const P = (rel) => `C:\\src\\app\\${rel.replace(/\//g, '\\')}`;

  const r = await readBlob((m, p) => src.call(m, p), { path: P('img/a.png'), chunk: 300 });
  assert.deepEqual([...r.bytes], [...now]);
  assert.deepEqual(reads, ['img/a.png'], 'three parts, one decryption');
  const one = await src.call('fs.blob', { path: P('img/a.png'), offset: 690, length: 100 });
  assert.deepEqual([one.path, one.size, one.offset, one.eof, one.data], [P('img/a.png'), 700, 690, true, b64(now.subarray(690))]);
  await assert.rejects(src.call('fs.blob', { path: P('img/none.png') }), code('E_NOTFOUND'));
  await assert.rejects(src.call('fs.blob', { path: 'C:\\src\\app' }), code('E_ISDIR'));
  await assert.rejects(src.call('fs.blob', { path: P('img/a.png'), length: 0 }), code('E_BADPARAM'));
  await assert.rejects(src.call('fs.blob', { path: P('img/a.png'), offset: -1 }), code('E_BADPARAM'));

  const h = await src.call('git.blob', { path: P('img/a.png') });
  assert.deepEqual([h.ref, h.exists, h.size, h.data, h.eof], ['HEAD', true, 3, b64(head), true]);
  const none = await src.call('git.blob', { path: P('img/none.png'), ref: '~' });
  assert.deepEqual([none.exists, none.size, none.data, none.eof], [false, 0, '', true]);
  await assert.rejects(src.call('git.blob', { path: P('img/a.png'), ref: 'abc123' }), (e) => e.code === 'E_NOMETHOD' && !isOldPc(e));
});

/* ------------------------------------------------------------------------- the decoders */

/** A little-endian TIFF with one strip. tags: [[number, type 3 or 4, ...values]] added to the usual ones. */
function tiff({ width, height, data, samples = 3, packed = 1, photometric = 2, tags = [] }) {
  const all = [[256, 4, width], [257, 4, height], [258, 3, ...Array(samples).fill(8)], [259, 3, packed], [262, 3, photometric], [273, 4, 8], [277, 3, samples],
    [278, 4, height], [279, 4, data.length], ...tags].sort((a, b) => a[0] - b[0]);
  const ifdAt = 8 + data.length + (data.length % 2);
  const ifd = Buffer.alloc(2 + all.length * 12 + 4);
  const extra = [];
  let at = ifdAt + ifd.length;
  ifd.writeUInt16LE(all.length, 0);
  all.forEach(([tag, type, ...v], i) => {
    const o = 2 + i * 12;
    const size = type === 3 ? 2 : 4;
    const val = Buffer.alloc(Math.max(4, size * v.length));
    v.forEach((x, k) => (type === 3 ? val.writeUInt16LE(x, k * 2) : val.writeUInt32LE(x, k * 4)));
    ifd.writeUInt16LE(tag, o); ifd.writeUInt16LE(type, o + 2); ifd.writeUInt32LE(v.length, o + 4);
    if (val.length === 4) val.copy(ifd, o + 8);
    else { ifd.writeUInt32LE(at, o + 8); extra.push(val); at += val.length; }
  });
  const head = Buffer.from('II*\0\0\0\0\0', 'latin1');
  head.writeUInt32LE(ifdAt, 4);
  return bytesOf(head, data, Buffer.alloc(data.length % 2), ifd, ...extra);
}
const RED = [255, 0, 0, 255];
const GREEN = [0, 255, 0, 255];
const BLUE = [0, 0, 255, 255];
const WHITE = [255, 255, 255, 255];
const pixels = (p) => Array.from({ length: p.width * p.height }, (_, i) => [...p.data.slice(i * 4, i * 4 + 4)]);

test('images: the eight orientations', () => {
  // 1 2 3
  // 4 5 6
  const src = { width: 3, height: 2, data: new Uint8ClampedArray([1, 2, 3, 4, 5, 6].flatMap((v) => [v, v, v, 255])) };
  const show = (o) => { const r = orient(src, o); return [r.width, pixels(r).map((p) => p[0]).join('')]; };
  assert.deepEqual([1, 2, 3, 4, 5, 6, 7, 8].map(show), [
    [3, '123456'], [3, '321654'], [3, '654321'], [3, '456123'], [2, '142536'], [2, '415263'], [2, '635241'], [2, '362514'],
  ]);
});

/** web/vendor/images as vendor.js writes it, from agent/node_modules; null when the packages are not there. */
let dir = null;
async function decoder(name) {
  if (!dir) {
    dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tp-images-'));
    const require = createRequire(import.meta.url);
    const root = process.env.TP_IMAGE_PACKAGES; // a folder with the packages, for a check without npm ci
    const find = root ? (spec) => path.join(root, spec) : (spec) => {
      const [pkg, ...rest] = spec.split('/');
      const at = require.resolve.paths(pkg).map((d) => path.join(d, pkg, ...rest)).find((f) => fs.existsSync(f));
      if (!at) throw new Error(`no ${spec}`);
      return at;
    };
    assert.equal(vendorImages(dir, find), true);
  }
  const f = path.join(dir, name);
  return fs.existsSync(f) ? (await import(pathToFileURL(f).href)).default : null;
}
test.after(() => { if (dir) fs.rmSync(dir, { recursive: true, force: true }); });

test('images: TIFF, packed or not, turned, with and without transparency', async (t) => {
  const UTIF = await decoder('utif.js');
  if (!UTIF) { t.skip('utif2 is not installed'); return; }
  const rgb = Buffer.from([RED, GREEN, BLUE, WHITE].flatMap((c) => c.slice(0, 3)));
  const two = { width: 2, height: 2 };
  assert.deepEqual(pixels(decodeTiff(UTIF, tiff({ ...two, data: rgb }))), [RED, GREEN, BLUE, WHITE]);
  for (const packed of [8, 32946]) assert.deepEqual(pixels(decodeTiff(UTIF, tiff({ ...two, data: deflateSync(rgb), packed }))), [RED, GREEN, BLUE, WHITE], `deflate ${packed}`);
  assert.deepEqual(pixels(decodeTiff(UTIF, tiff({ ...two, data: rgb, tags: [[274, 3, 6]] }))), [BLUE, RED, WHITE, GREEN]);
  const rgba = Buffer.from([...RED.slice(0, 3), 0, ...GREEN.slice(0, 3), 0, ...BLUE.slice(0, 3), 0, ...WHITE.slice(0, 3), 0]);
  assert.deepEqual(pixels(decodeTiff(UTIF, tiff({ ...two, data: rgba, samples: 4 }))), [RED, GREEN, BLUE, WHITE], 'a fourth sample of no known meaning');
  assert.equal(pixels(decodeTiff(UTIF, tiff({ ...two, data: rgba, samples: 4, tags: [[338, 3, 2]] })))[0][3], 0, 'transparency');
  assert.throws(() => decodeTiff(UTIF, tiff({ ...two, data: rgb, packed: 50000 })), /compression/);
  assert.throws(() => decodeTiff(UTIF, tiff({ ...two, data: rgb, tags: [[284, 3, 2]] })), /planar/);
  assert.throws(() => decodeTiff(UTIF, tiff({ width: 20000, height: 20000, data: rgb })), /400 megapixels/);
  assert.throws(() => decodeTiff(UTIF, bytesOf('II*\0\x08\0\0\0\0\0\0\0\0\0')));
});

// 32 × 32: red, green / blue, white. Made for this test (the picture is written as uncompressed HEVC blocks
// by a small script, no camera and no encoder), gzip, base64.
const HEIC = 'H4sIAAAAAAACCuWSvU7DMBSFz22qkIFCEVQFISIQDAwsfQMoHVnZkFDlJuSK/JgSlbKZpQsTS+eCECs8AguvwHOUrQMQ5CYwdM3AkE+2dO7xuVeyZQCrbnwtPYcFAATsNlJNB4ETt5Gy5XX8bqYhWcSYYUFyHEwVAbDZj6bjWrqm1KU2YC4B2GYO3b9sjUPXKWWV1xMNLd9YdiWAJ5YiAnDm9cQhGdp6mXbaY3x+TSbAojECob5P85QkOmDohKGXPd65B2G9STRzMGpap+8fVyfVBxDmWvR6oR4VgBW+lE52o81sVyX3WRuGZVkAlkXkd0Ph90GowNRtdZbB70sRqHxTMsqAuRZ02jFgVnbpeaCOCs5xTpKc3KphwdnLSS0nd2qj4OT9w+c5Gaqk4Kh/5lv9AFqFxSZyBwAA';

test('images: HEIC', async (t) => {
  const make = await decoder('libheif.js');
  if (!make) { t.skip('libheif-js is not installed'); return; }
  const bytes = new Uint8Array(gunzipSync(Buffer.from(HEIC, 'base64')));
  assert.equal(typeName(sniffType(bytes)), 'HEIC');
  const p = await decodeHeic(await make(), bytes);
  assert.deepEqual([p.width, p.height], [32, 32]);
  const near = (x, y, want) => { const i = (y * 32 + x) * 4; want.forEach((v, k) => assert.ok(Math.abs(p.data[i + k] - v) <= 3, `${x},${y}: ${p.data.slice(i, i + 4)}`)); };
  near(4, 4, RED); near(28, 4, GREEN); near(4, 28, BLUE); near(28, 28, WHITE);
  await assert.rejects(async () => decodeHeic(await make(), bytes.slice(0, 300)), /damaged|decoded/);
});
