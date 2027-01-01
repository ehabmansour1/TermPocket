#!/usr/bin/env node
// Pictures (web/js/images.js, imageview.js, editor.js) in headless Chrome under the desktop app's content
// security policy: PNG, an SVG whose script must not run, transparency, TIFF and HEIC through the real
// decoders, zoom with keys, clicks and the wheel, moving, a broken file, a large one, before / after, the
// phone editor, and a touch screen. Needs web/vendor (agent: npm ci) and an installed Chrome; no agent, no
// VS Code, only 127.0.0.1. All pictures are made here.
//
// Usage:  node images.e2e.mjs

import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import assert from 'node:assert/strict';
import { crc32, deflateSync, gunzipSync } from 'node:zlib';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const WEB = path.join(ROOT, 'web');
const CSP = JSON.parse(fs.readFileSync(path.join(ROOT, 'apps/desktop/src-tauri/tauri.conf.json'), 'utf8')).app.security.csp;
const TYPES = { '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' };

/* ------------------------------------------------------------------------- pictures */

/** RGBA PNG; at(x, y) → [r, g, b, a]. */
function png(width, height, at) {
  const raw = Buffer.alloc((width * 4 + 1) * height);
  for (let y = 0; y < height; y++) for (let x = 0; x < width; x++) raw.set(at(x, y), y * (width * 4 + 1) + 1 + x * 4);
  const chunk = (name, data) => {
    const body = Buffer.concat([Buffer.from(name, 'latin1'), data]);
    const len = Buffer.alloc(4);
    const crc = Buffer.alloc(4);
    len.writeUInt32BE(data.length);
    crc.writeUInt32BE(crc32(body));
    return Buffer.concat([len, body, crc]);
  };
  const head = Buffer.alloc(13);
  head.writeUInt32BE(width, 0);
  head.writeUInt32BE(height, 4);
  head.set([8, 6, 0, 0, 0], 8);
  return Buffer.concat([Buffer.from('\x89PNG\r\n\x1a\n', 'latin1'), chunk('IHDR', head), chunk('IDAT', deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}
const RED = [255, 0, 0, 255];
const GREEN = [0, 255, 0, 255];
const BLUE = [0, 0, 255, 255];
const WHITE = [255, 255, 255, 255];
const corner = (x, y, w, h) => (y < h / 2 ? (x < w / 2 ? RED : GREEN) : (x < w / 2 ? BLUE : WHITE));

/** An uncompressed 32 × 32 RGB TIFF. */
function tiff() {
  const data = Buffer.from(Array.from({ length: 1024 }, (_, i) => corner(i % 32, i >> 5, 32, 32).slice(0, 3)).flat());
  const at = 8 + data.length;
  const tags = [[256, 32], [257, 32], [258, 8], [259, 1], [262, 2], [273, 8], [277, 3], [278, 32], [279, data.length]];
  const ifd = Buffer.alloc(2 + tags.length * 12 + 4);
  ifd.writeUInt16LE(tags.length, 0);
  tags.forEach(([tag, v], i) => { ifd.writeUInt16LE(tag, 2 + i * 12); ifd.writeUInt16LE(4, 4 + i * 12); ifd.writeUInt32LE(1, 6 + i * 12); ifd.writeUInt32LE(v, 10 + i * 12); });
  const head = Buffer.from('II*\0\0\0\0\0', 'latin1');
  head.writeUInt32LE(at, 4);
  return Buffer.concat([head, data, ifd]);
}
// 32 × 32, the same four colours. Made for this test (the picture is written as uncompressed HEVC blocks by
// a small script, no camera and no encoder), gzip, base64; also in agent/test/images.test.mjs.
const HEIC = gunzipSync(Buffer.from('H4sIAAAAAAACCuWSvU7DMBSFz22qkIFCEVQFISIQDAwsfQMoHVnZkFDlJuSK/JgSlbKZpQsTS+eCECs8AguvwHOUrQMQ5CYwdM3AkE+2dO7xuVeyZQCrbnwtPYcFAATsNlJNB4ETt5Gy5XX8bqYhWcSYYUFyHEwVAbDZj6bjWrqm1KU2YC4B2GYO3b9sjUPXKWWV1xMNLd9YdiWAJ5YiAnDm9cQhGdp6mXbaY3x+TSbAojECob5P85QkOmDohKGXPd65B2G9STRzMGpap+8fVyfVBxDmWvR6oR4VgBW+lE52o81sVyX3WRuGZVkAlkXkd0Ph90GowNRtdZbB70sRqHxTMsqAuRZ02jFgVnbpeaCOCs5xTpKc3KphwdnLSS0nd2qj4OT9w+c5Gaqk4Kh/5lv9AFqFxSZyBwAA', 'base64'));
const big = png(1200, 800, (x, y) => corner(x, y, 1200, 800));
const FILES = {
  'big.png': big,
  'small.png': png(100, 100, (x, y) => [...corner(x, y, 100, 100).slice(0, 3), x < 50 ? 255 : 0]),
  'evil.svg': Buffer.from('<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="80" height="60" onload="top.hacked=1">'
    + '<script>top.hacked = 1; fetch("/hit/script")</script><image xlink:href="/hit/image" width="9" height="9"/><rect width="80" height="60" fill="#00f"/></svg>'),
  'scan.tif': tiff(),
  'photo.heic': HEIC,
  'wrong-name.jpg': HEIC,
  'broken.png': Buffer.concat([Buffer.from('\x89PNG\r\n\x1a\n', 'latin1'), Buffer.from('this is not a picture')]),
  'large.png': Buffer.concat([big, Buffer.alloc(9 * 1048576 - big.length)]),
  'small.png@HEAD': png(50, 50, () => RED),
};

/* ------------------------------------------------------------------------- page */

const PAGE = `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<link rel="stylesheet" href="/styles.css"><style>#host{position:fixed;left:0;top:0;width:600px;max-width:100%;height:400px;display:flex}</style>
<div id="host"></div><script type="module" src="/page.js"></script>`;
/** A folder of a PC (fs.stat, fs.read, fs.blob, git.blob) whose files come from this server. */
const PAGE_JS = `
import { createPicture } from '/js/images.js';
import { createImageView } from '/js/imageview.js';
import { openEditor } from '/js/editor.js';
const host = document.getElementById('host');
const cache = new Map();
async function file(key) {
  if (!cache.has(key)) {
    const r = await fetch('/file/' + encodeURIComponent(key));
    cache.set(key, r.ok ? new Uint8Array(await r.arrayBuffer()) : null);
  }
  return cache.get(key);
}
const fail = (code, message) => Object.assign(new Error(message), { code });
window.old = false;
window.calls = [];
async function call(m, p) {
  window.calls.push(m);
  if (window.old && m.endsWith('.blob')) throw fail('E_NOMETHOD', 'unknown method: ' + m);
  const bytes = await file(p.ref ? p.path + '@' + p.ref : p.path);
  if (m === 'fs.stat') return bytes ? { exists: true, size: bytes.length, mtime: 1 } : { exists: false };
  if (m === 'fs.read') {
    const text = new TextDecoder().decode(bytes);
    return text.includes('\\u0000') || !/^</.test(text) ? { path: p.path, size: bytes.length, binary: true } : { path: p.path, size: bytes.length, content: text, hash: 'h', mtime: 1 };
  }
  if (!bytes) { if (p.ref) return { exists: false, size: 0, offset: 0, data: '', eof: true }; throw fail('E_NOTFOUND', 'not found'); }
  const part = bytes.subarray(p.offset, p.offset + p.length);
  let s = '';
  for (let i = 0; i < part.length; i += 32768) s += String.fromCharCode(...part.subarray(i, i + 32768));
  return { exists: true, size: bytes.length, mtime: 1, offset: p.offset, data: btoa(s), eof: p.offset + part.length >= bytes.length };
}
let view = null;
let pics = [];
/** show([{path, ref?, label?, missing?}]): the viewer alone; resolves when nothing loads any more. */
window.show = async (list) => {
  for (const p of pics) p.release();
  if (!view) { view = createImageView(); host.append(view.el); }
  pics = list.map((x) => createPicture({ call, path: x.path, ref: x.ref || null, onChange: () => view.update() }));
  view.show(list.map((x, i) => ({ picture: pics[i], label: x.label, missing: x.missing })));
  await Promise.all(pics.map((p) => p.load()));
  return pics.map((p) => p.state);
};
window.replaceFile = async (key, from) => { cache.set(key, await file(from)); };
/** The colour of the picture at (x, y), 0 to 1. */
window.colour = (x, y) => {
  const { img, width, height } = pics[0].pic;
  const c = document.createElement('canvas');
  c.width = width; c.height = height;
  const ctx = c.getContext('2d');
  ctx.drawImage(img, 0, 0, width, height);
  return [...ctx.getImageData(Math.floor(x * width), Math.floor(y * height), 1, 1).data];
};
window.edit = (path, line) => {
  const conn = { online: true, on: () => () => {}, vsc: (w, m, p) => call(m, p) };
  window.editor = openEditor({ conn, vs: { label: () => 'PC' } }, { windowId: 'ws:1', path, line });
};
window.ready = true;
`;

const requests = [];
const server = http.createServer((req, res) => {
  const p = decodeURIComponent(new URL(req.url, 'http://x').pathname);
  requests.push(p);
  res.setHeader('content-security-policy', CSP);
  const send = (type, body) => { res.setHeader('content-type', type); res.end(body); };
  if (p === '/') { send('text/html', PAGE); return; }
  if (p === '/page.js') { send('text/javascript', PAGE_JS); return; }
  if (p.startsWith('/file/') && FILES[p.slice(6)]) { send('application/octet-stream', FILES[p.slice(6)]); return; }
  const f = path.join(WEB, p);
  if (!f.startsWith(WEB) || !fs.existsSync(f) || !fs.statSync(f).isFile()) { res.statusCode = 404; res.end(); return; }
  send(TYPES[path.extname(f)] || 'application/octet-stream', fs.readFileSync(f));
});
await new Promise((r) => { server.listen(0, '127.0.0.1', r); });
const browser = await chromium.launch({ channel: 'chrome' });

async function open(options = {}) {
  const context = await browser.newContext({ viewport: { width: 900, height: 700 }, ...options });
  const page = await context.newPage();
  page.on('pageerror', (err) => { console.error(err); process.exitCode = 1; });
  await page.goto(`http://127.0.0.1:${server.address().port}`);
  await page.waitForFunction(() => window.ready === true);
  return page;
}
let n = 0;
const ok = (name) => { n++; console.log(`ok ${n} ${name}`); };
const near = (got, want, name) => want.forEach((v, i) => assert.ok(Math.abs(got[i] - v) <= 4, `${name}: ${got} is not ${want}`));

try {
  const page = await open();
  const show = (...list) => page.evaluate((l) => window.show(l), list.map((x) => (typeof x === 'string' ? { path: x } : x)));
  const percent = async () => parseInt(await page.locator('.img-percent').textContent(), 10);
  const rect = (sel) => page.evaluate((s) => { const r = document.querySelector(s).getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height }; }, sel);
  const four = async (name) => {
    near(await page.evaluate(() => window.colour(0.2, 0.2)), RED, `${name} top left`);
    near(await page.evaluate(() => window.colour(0.8, 0.2)), GREEN, `${name} top right`);
    near(await page.evaluate(() => window.colour(0.2, 0.8)), BLUE, `${name} bottom left`);
    near(await page.evaluate(() => window.colour(0.8, 0.8)), WHITE, `${name} bottom right`);
  };

  assert.deepEqual(await show('big.png'), ['ready']);
  const stage = await rect('.img-stage');
  const fit = await rect('.img-pic');
  assert.ok(fit.x >= stage.x && fit.y >= stage.y && fit.x + fit.w <= stage.x + stage.w && fit.y + fit.h <= stage.y + stage.h, JSON.stringify({ stage, fit }));
  assert.ok(Math.abs(fit.w / fit.h - 1.5) < 0.02);
  assert.match(await page.locator('.img-info').textContent(), /^1200 × 800 · .+ · PNG$/);
  await four('png');
  ok('a large PNG fits; its size is in the bar');

  const x = stage.x + stage.w * 0.4;
  const y = stage.y + stage.h * 0.4;
  let last = await percent();
  while (last < 100) { await page.mouse.click(x, y); const now = await percent(); assert.ok(now > last, `${last} -> ${now}`); last = now; }
  const before = await rect('.img-pic');
  await page.mouse.click(x, y);
  assert.equal(await percent(), 150);
  const after = await rect('.img-pic');
  assert.ok(Math.abs((x - before.x) / before.w - (x - after.x) / after.w) < 0.005 && Math.abs((y - before.y) / before.h - (y - after.y) / after.h) < 0.005, JSON.stringify({ before, after }));
  ok('a click zooms in; the point under the pointer stays');
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x - 30, y - 20, { steps: 4 });
  await page.mouse.up();
  const moved = await rect('.img-pic');
  assert.ok(Math.abs(moved.x - (after.x - 30)) <= 2 && Math.abs(moved.y - (after.y - 20)) <= 2, JSON.stringify({ after, moved }));
  assert.equal(await percent(), 150);
  ok('a drag moves the picture and does not zoom');
  await page.locator('.img-stage').click({ modifiers: ['Alt'] });
  assert.equal(await percent(), 100);
  await page.keyboard.press('-');
  assert.equal(await percent(), 90);
  await page.keyboard.press('+');
  assert.equal(await percent(), 100);
  await page.keyboard.down('Control');
  await page.mouse.wheel(0, -240);
  await page.keyboard.up('Control');
  await page.waitForFunction(() => parseInt(document.querySelector('.img-percent').textContent, 10) > 100);
  await page.keyboard.press('0');
  assert.ok(await percent() < 100);
  ok('Alt+click, + - 0 and Ctrl+wheel');

  assert.deepEqual(await show('small.png'), ['ready']);
  assert.equal(await percent(), 100, 'never enlarged');
  assert.equal((await rect('.img-pic')).w, 100);
  assert.equal((await page.evaluate(() => window.colour(0.8, 0.2)))[3], 0);
  assert.match(await page.evaluate(() => getComputedStyle(document.querySelector('.img-pic')).backgroundImage), /conic-gradient/);
  ok('a small transparent PNG at 100%, over the checkerboard');

  assert.deepEqual(await show('evil.svg'), ['ready']);
  near(await page.evaluate(() => window.colour(0.5, 0.5)), BLUE, 'svg');
  await page.waitForTimeout(300);
  assert.equal(await page.evaluate(() => window.hacked), undefined);
  assert.deepEqual(requests.filter((p) => p.startsWith('/hit')), []);
  ok('an SVG is drawn; its script does not run and it loads nothing');

  assert.deepEqual(requests.filter((p) => p.includes('/vendor/images/')), [], 'no decoder before it is needed');
  assert.deepEqual(await show('scan.tif'), ['ready']);
  await four('tiff');
  assert.ok(requests.includes('/vendor/images/utif.js'));
  ok('TIFF');
  assert.deepEqual(await show('photo.heic'), ['ready']);
  await four('heic');
  assert.ok(requests.includes('/vendor/images/libheif.js'));
  assert.match(await page.locator('.img-info').textContent(), /^32 × 32 · .+ · HEIC$/);
  assert.deepEqual(await show('wrong-name.jpg'), ['ready']);
  await four('heic named jpg');
  ok('HEIC, also with the name of a JPEG');

  assert.deepEqual(await show('broken.png'), ['error']);
  assert.match(await page.locator('.img-msg').textContent(), /damaged/);
  await page.evaluate(() => window.replaceFile('broken.png', 'small.png'));
  await page.getByRole('button', { name: 'Try Again' }).click();
  await page.waitForSelector('.img-pic');
  ok('a broken file says so; Try Again');

  await page.evaluate(() => { window.calls.length = 0; });
  assert.deepEqual(await show('large.png'), ['ask']);
  assert.deepEqual(await page.evaluate(() => window.calls), ['fs.stat']);
  assert.match(await page.locator('.img-msg').textContent(), /This picture is 9 MB\./);
  await page.getByRole('button', { name: 'Show picture' }).click();
  await page.waitForSelector('.img-pic', { timeout: 20000 });
  ok('a large picture is downloaded only when asked for');

  assert.deepEqual(await show({ path: 'small.png', ref: 'HEAD', label: 'HEAD' }, { path: 'small.png', label: 'Working Tree' }), ['ready', 'ready']);
  const panes = await page.locator('.img-pane').evaluateAll((l) => l.map((e) => { const r = e.getBoundingClientRect(); return [r.x, r.y]; }));
  assert.ok(panes[1][0] > panes[0][0] && panes[1][1] === panes[0][1], JSON.stringify(panes));
  assert.match(await page.locator('.img-pane-head').first().textContent(), /^HEAD50 × 50/);
  assert.deepEqual(await show({ path: 'big.png', ref: 'HEAD', label: 'HEAD', missing: 'It was added.' }, { path: 'big.png', label: 'Working Tree' }), ['missing', 'ready']);
  assert.equal(await page.locator('.img-msg').textContent(), 'It was added.');
  ok('before and after, side by side');
  await page.context().close();

  // The phone editor on a touch screen.
  const phone = await open({ hasTouch: true, isMobile: true, viewport: { width: 390, height: 720 } });
  const zoomed = async () => parseInt(await phone.locator('.img-percent').textContent(), 10);
  await phone.evaluate(() => window.edit('big.png'));
  await phone.waitForSelector('.img-pic');
  await phone.waitForTimeout(400); // the view slides in
  const start = await zoomed();
  assert.ok(start < 40, String(start));
  assert.match(await phone.locator('.editor-view .statusbar').textContent(), /^1200 × 800/);
  const s = await phone.locator('.img-stage').boundingBox();
  const mid = [Math.round(s.x + s.width / 2), Math.round(s.y + s.height / 2)];
  const touch = await phone.context().newCDPSession(phone);
  const fingers = (type, d) => touch.send('Input.dispatchTouchEvent', { type, touchPoints: d ? [{ x: mid[0] - d, y: mid[1], id: 1 }, { x: mid[0] + d, y: mid[1], id: 2 }] : [] });
  await fingers('touchStart', 40);
  for (const d of [50, 60, 80, 100, 120]) await fingers('touchMove', d);
  await fingers('touchEnd', 0);
  await phone.waitForFunction((v) => parseInt(document.querySelector('.img-percent').textContent, 10) >= v * 2, start);
  assert.equal(await phone.evaluate(() => window.visualViewport.scale), 1, 'the page itself does not zoom');
  ok('two fingers zoom the picture');
  await phone.waitForTimeout(400);
  await phone.touchscreen.tap(...mid);
  await phone.touchscreen.tap(...mid);
  await phone.waitForFunction((v) => parseInt(document.querySelector('.img-percent').textContent, 10) === v, start);
  ok('a double tap goes back to fit');

  await phone.evaluate(() => { window.editor.close(); });
  await phone.waitForFunction(() => !document.querySelector('.editor-view'));
  await phone.evaluate(() => window.edit('evil.svg'));
  await phone.waitForSelector('.img-pic');
  await phone.getByRole('button', { name: 'Open as Text' }).click();
  await phone.waitForSelector('textarea.code-area');
  assert.match(await phone.locator('textarea.code-area').inputValue(), /^<svg/);
  ok('an SVG opens as text');
  await phone.evaluate(() => { window.editor.close(); });
  await phone.waitForFunction(() => !document.querySelector('.editor-view'));
  await phone.evaluate(() => { window.old = true; window.edit('small.png'); });
  await phone.getByText('Update TermPocket on the PC to see pictures here.').waitFor();
  ok('an older PC: the message of before, with a hint');
  console.log(`PASS ${n}`);
} finally {
  await browser.close();
  server.close();
}
