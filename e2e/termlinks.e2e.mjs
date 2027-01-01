#!/usr/bin/env node
// Links in a terminal (web/js/termlinks.js) with the real xterm.js in headless Chrome: hover underlines,
// Ctrl+click opens a new tab and the running program does not get the click, a broken link is one link,
// OSC 8, an Arabic row (rtlview.js), and a tap on a touch screen. Needs web/vendor (agent: npm ci) and an
// installed Chrome; no agent, no VS Code, only 127.0.0.1.
//
// Usage:  node termlinks.e2e.mjs

import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const WEB = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'web');
const TYPES = { '.js': 'text/javascript', '.css': 'text/css', '.html': 'text/html' };
const COLS = 60;
const PAGE = `<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<link rel="stylesheet" href="/vendor/xterm.css"><style>body{margin:20px}</style><div id="host"></div>
<script src="/vendor/xterm.js"></script>
<script type="module">
import { installLinks } from '/js/termlinks.js';
import { attachRtl } from '/js/rtlview.js';
const host = document.getElementById('host');
const term = new window.Terminal({ cols: ${COLS}, rows: 12, fontSize: 12, allowProposedApi: false });
term.open(host);
const rtl = attachRtl(term, { getMode: () => 'implicit', windowsHost: false });
installLinks(host, { term, getRtl: () => rtl, mac: false });
window.sent = [];
term.onData((d) => window.sent.push(d));
term.onBinary((d) => window.sent.push(d));
window.term = term;
window.show = (s) => new Promise((r) => { term.reset(); window.sent.length = 0; term.write(s, () => setTimeout(r, 150)); });
window.ready = true;
</script>`;

const server = http.createServer((req, res) => {
  const p = new URL(req.url, 'http://x').pathname;
  if (p === '/') { res.setHeader('content-type', 'text/html'); res.end(PAGE); return; }
  if (p.startsWith('/t/')) { res.setHeader('content-type', 'text/html'); res.end(`<title>ref=${req.headers.referer || 'none'}</title>`); return; }
  const f = path.join(WEB, p);
  if (!f.startsWith(WEB) || !fs.existsSync(f)) { res.statusCode = 404; res.end(); return; }
  res.setHeader('content-type', TYPES[path.extname(f)] || 'application/octet-stream');
  res.end(fs.readFileSync(f));
});
await new Promise((r) => { server.listen(0, '127.0.0.1', r); });
const base = `http://127.0.0.1:${server.address().port}`;
const browser = await chromium.launch({ channel: 'chrome' });

async function open(options = {}) {
  const context = await browser.newContext(options);
  const page = await context.newPage();
  page.on('pageerror', (err) => { console.error(err); process.exitCode = 1; });
  await page.goto(base);
  await page.waitForFunction(() => window.ready === true);
  const at = async (col, row) => {
    const b = await page.locator('.xterm-screen').boundingBox();
    return [b.x + (col + 0.5) * (b.width / COLS), b.y + (row + 0.5) * (b.height / 12)];
  };
  return { context, page, at };
}
/** Ctrl+click (or a plain click) at a cell → the address of the tab it opened, or null. */
async function click({ context, page, at }, col, row, { ctrl = true } = {}) {
  await page.mouse.move(...await at(col, row));
  const tab = context.waitForEvent('page', { timeout: ctrl ? 5000 : 700 }).catch(() => null);
  if (ctrl) await page.keyboard.down('Control');
  await page.mouse.down();
  await page.mouse.up();
  if (ctrl) await page.keyboard.up('Control');
  const p = await tab;
  if (!p) return null;
  await p.waitForLoadState();
  const out = { url: p.url(), title: await p.title() };
  await p.close();
  return out;
}

let n = 0;
const ok = (name) => { n++; console.log(`ok ${n} ${name}`); };
try {
  const d = await open();
  const { page } = d;
  const show = (s) => page.evaluate((x) => window.show(x), s);

  // The program uses the mouse (as vim or Claude Code's full-screen view).
  await show(`\x1b[?1000h\x1b[?1006hsee ${base}/t/plain now`);
  await page.mouse.move(...await d.at(8, 0));
  await page.waitForSelector('.xterm-cursor-pointer');
  assert.match(await page.locator('.xterm').getAttribute('title'), /\/t\/plain\nCtrl\+click to open$/);
  ok('hover: pointer and tooltip');
  assert.deepEqual(await click(d, 8, 0), { url: `${base}/t/plain`, title: 'ref=none' });
  assert.deepEqual(await page.evaluate(() => window.sent), []);
  ok('Ctrl+click opens a tab (no referrer); the program does not get the click');
  assert.equal(await click(d, 8, 0, { ctrl: false }), null);
  assert.equal((await page.evaluate(() => window.sent)).length, 2);
  ok('a plain click is the program\'s');

  const long = `${base}/t/${'abcdefghij'.repeat(7)}`;
  await show(`\x1b[?1000l  ${long.slice(0, 56)}\r\n  ${long.slice(56)}`);
  assert.equal((await click(d, 5, 0))?.url, long);
  assert.equal((await click(d, 5, 1))?.url, long);
  ok('a link broken over two rows opens whole from both');

  // xterm remembers the links of the row under a resting pointer: a redraw must not open the old one.
  await show(`\x1b]8;;${base}/t/old\x1b\\docs\x1b]8;;\x1b\\`);
  await page.mouse.move(...await d.at(1, 0));
  await page.mouse.move(...await d.at(20, 0));
  await page.evaluate((x) => new Promise((r) => window.term.write(x, r)), `\r\x1b]8;;${base}/t/new\x1b\\docs\x1b]8;;\x1b\\`);
  assert.equal((await click(d, 2, 0))?.url, `${base}/t/new`);
  await show(`\x1b]8;;${base}/t/osc\x1b\\docs\x1b]8;;\x1b\\`);
  assert.equal((await click(d, 1, 0))?.url, `${base}/t/osc`);
  assert.equal(await click(d, 2, 0, { ctrl: false }), null);
  ok('OSC 8');

  await show(`\u0627\u0641\u062a\u062d \u0627\u0644\u0631\u0627\u0628\u0637 ${base}/t/ar \u0627\u0644\u0622\u0646`);
  const box = await page.evaluate(() => { // where "/t/ar" is drawn
    const spans = [...document.querySelectorAll('.tp-rtl-row > span')].sort((a, b) => a.getBoundingClientRect().left - b.getBoundingClientRect().left);
    const i = spans.map((s) => s.textContent[0]).join('').indexOf('/t/ar');
    const r = i < 0 ? null : spans[i + 4].getBoundingClientRect();
    return r && [r.left + r.width / 2, r.top + r.height / 2];
  });
  assert.ok(box, 'the Arabic row is drawn by the overlay');
  const s = await page.locator('.xterm-screen').boundingBox();
  assert.equal((await click(d, (box[0] - s.x) / (s.width / COLS) - 0.5, 0))?.url, `${base}/t/ar`);
  ok('a link in an Arabic row opens where it is drawn');
  await d.context.close();

  const m = await open({ hasTouch: true, isMobile: true, viewport: { width: 600, height: 800 } });
  await m.page.evaluate((x) => window.show(x), `see ${base}/t/tap`);
  await m.page.touchscreen.tap(...await m.at(8, 0));
  const button = m.page.locator('.toast-action');
  await button.waitFor({ timeout: 5000 });
  await m.page.touchscreen.tap(...await m.at(8, 0)); // the same cell again
  await m.page.waitForFunction(() => document.querySelectorAll('.toast-action').length === 2);
  const tab = m.context.waitForEvent('page', { timeout: 5000 });
  await button.first().evaluate((b) => b.click());
  assert.match((await tab).url(), /\/t\/tap$|about:blank/);
  ok('a tap offers Open');
  console.log(`PASS ${n}`);
} finally {
  await browser.close();
  server.close();
}
