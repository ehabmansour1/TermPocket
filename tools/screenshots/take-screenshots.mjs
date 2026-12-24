#!/usr/bin/env node
// TermPocket README screenshots: the desktop workbench (apps/desktop/ui/workbench.html) and the phone
// app (web/), taken with headless Chrome from the real web UI served by the real engine.
//
//   node tools/screenshots/take-screenshots.mjs --svc target/debug/tp-svc --ptyd target/debug/termpocket-ptyd
//
// Meant for CI (.github/workflows/screenshots.yml, "Run workflow"): it needs the debug builds of tp-svc
// and termpocket-ptyd (cargo build -p tp-services --bin tp-svc; cargo build -p termpocket-ptyd), npm ci in
// agent/ (vendors xterm.js and Monaco into web/vendor) and in e2e/ (playwright-core, no browser download),
// and an installed Google Chrome (or --chrome <path>).
//
// What runs, all on 127.0.0.1 and in temp folders of its own (the user's install, port 8765, %APPDATA%\TermPocket
// and its terminal host are never touched):
//   * tp-svc (the file services) with termpocket-ptyd (the terminal host) as a plain child, and the engine
//     (node agent/src/index.js --managed) in demo mode (TERMPOCKET_DEMO=1: host "DEV-PC", sample IPs and
//     machine, input dry-run) on a random port (TERMPOCKET_PORT=0) with a known token, wired as the app
//     wires them (the services handoff line on the engine's stdin);
//   * sample repositories (tools/screenshots/demo-repo.mjs) under a neutral folder (--workspace, default
//     C:\dev\my-app on Windows, /opt/dev/my-app elsewhere): my-app with two branches, an upstream bare
//     repository (Incoming / Outgoing in the Graph), uncommitted work and docs/README.ar.md (Arabic); docs-site;
//   * terminals in Git Bash / bash (no profile, a fixed prompt "you@DEV-PC") that run the canned sessions of
//     e2e/screenshots/demo-session.mjs through stand-ins for `npm test`, `npm run dev` and `claude`;
//   * the workbench page from apps/desktop/dist (staged by apps/desktop/scripts/stage-web.mjs; staged here
//     when missing) at http://tauri.localhost/ (Playwright routes; no server), with a stand-in for the Tauri
//     host (tools/screenshots/tauri-shim.mjs); the phone app straight from the engine.
// Other hosts are blocked in the browser. Before every capture the page text is checked for this machine's
// name, user name, home / temp / checkout paths and IP addresses; a hit fails the run instead of writing the image.
//
// Images (each at most --max-kb, default 250 KB: an optimized PNG when it fits, else a JPEG):
//   <out>/desktop/welcome          the Welcome page (no folder open), 1440×900
//   <out>/desktop/editor           Explorer + Monaco editor + terminal panel running `npm test`
//   <out>/desktop/source-control   Source Control: Changes (staged / modified / untracked) and the Graph
//                                  with both branches, Incoming and Outgoing Changes, a diff editor
//   <out>/desktop/terminal-arabic  docs/README.ar.md in the editor and `cat` of it in bash (Arabic, RTL)
//   <out>/desktop/switcher         the folder / PC switcher (Ctrl+R): recent places, This PC's folders, a saved PC
//   <out>/phone/terminals          the phone's Terminals list, 390×844 @2x
//   <out>/phone/terminal           a live terminal (the scripted coding-agent session)
//   <out>/phone/pairing            the pairing screen of an unpaired phone
// The list of files goes to <logs>/screenshots-results.json, with the engine / tp-svc logs.
//
// Options: --svc <tp-svc> --ptyd <termpocket-ptyd> (default target/debug/…, or env TERMPOCKET_SVC_BIN /
// TERMPOCKET_PTYD_BIN), --out <dir> (default docs/images), --logs <dir> (default e2e/artifacts/screenshots),
// --workspace <dir>/my-app, --only welcome,editor,… (names as above; phone ones as phone-terminals …),
// --max-kb <n>, --chrome <path to chrome>, --headed, --keep-temp.

import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn, execFileSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

import { rpc, waitFor, ptydInfos, hostRequest, makeGitEnv, freePort } from '../../agent/test/conformance/lib.mjs';
import { generateMachineId } from '../../agent/src/config.js';
import { optimizePng } from '../../e2e/screenshots/png.mjs';
import { buildDemoRepos, removeDemoRepos, shPath } from './demo-repo.mjs';
import { tauriShim } from './tauri-shim.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const ROOT = path.resolve(HERE, '..', '..');
const IS_WIN = process.platform === 'win32';
const EXE = IS_WIN ? '.exe' : '';
const requireE2e = createRequire(path.join(ROOT, 'e2e', 'package.json'));
const { chromium, devices } = requireE2e('playwright-core');

/* ------------------------------------------------------------------------------------ options */

const argv = process.argv.slice(2);
const flag = (n) => argv.includes(n);
const option = (n, d) => {
  const i = argv.indexOf(n);
  return i >= 0 && argv[i + 1] && !argv[i + 1].startsWith('--') ? argv[i + 1] : d;
};
const SVC_BIN = path.resolve(option('--svc', process.env.TERMPOCKET_SVC_BIN || path.join(ROOT, 'target', 'debug', `tp-svc${EXE}`)));
const PTYD_BIN = path.resolve(option('--ptyd', process.env.TERMPOCKET_PTYD_BIN || path.join(ROOT, 'target', 'debug', `termpocket-ptyd${EXE}`)));
const OUT = path.resolve(option('--out', path.join(ROOT, 'docs', 'images')));
let lastPage = null; // the page of the step running now (failed.jpg)
const LOGS = path.resolve(option('--logs', path.join(ROOT, 'e2e', 'artifacts', 'screenshots')));
const WORKSPACE = path.resolve(option('--workspace', IS_WIN ? 'C:\\dev\\my-app' : '/opt/dev/my-app'));
const ONLY = option('--only', '') ? new Set(option('--only', '').split(',').map((s) => s.trim()).filter(Boolean)) : null;
const MAX_BYTES = Math.round(Number(option('--max-kb', '250')) * 1024);
const CHROME = option('--chrome', process.env.CHROME_PATH || '');
const HEADED = flag('--headed');
const KEEP_TEMP = flag('--keep-temp');
const DIST = path.join(ROOT, 'apps', 'desktop', 'dist');
const AGENT = path.join(ROOT, 'agent', 'src', 'index.js');
const SESSION_SOURCE = path.join(ROOT, 'e2e', 'screenshots', 'demo-session.mjs');
const APP_VERSION = JSON.parse(fs.readFileSync(path.join(ROOT, 'apps', 'desktop', 'package.json'), 'utf8')).version;
const want = (name) => !ONLY || ONLY.has(name);

const PC_NAME = 'DEV-PC';     // demo mode's host name (agent/src/demo.js DEMO_IDENTITY)
const PHONE_NAME = 'Pixel 8'; // the device name of this script's own connection ("open on Pixel 8")
const ORIGIN = 'http://tauri.localhost';
const OS_NAME = IS_WIN ? 'windows' : process.platform === 'darwin' ? 'mac' : 'linux';
const TITLE_BAR = IS_WIN ? 'custom' : process.platform === 'darwin' ? 'overlay' : 'native';

const LAPTOP = { viewport: { width: 1440, height: 900 }, deviceScaleFactor: 1, hasTouch: false, isMobile: false, colorScheme: 'dark', locale: 'en-US', timezoneId: 'UTC' };
const PHONE = {
  ...devices['Pixel 7'], viewport: { width: 390, height: 844 }, screen: { width: 390, height: 844 }, deviceScaleFactor: 2,
  colorScheme: 'dark', locale: 'en-US', timezoneId: 'UTC',
};

fs.mkdirSync(LOGS, { recursive: true });
const sleep = (ms) => new Promise((r) => { setTimeout(r, ms); });
const log = (...a) => console.log(...a);

/* ------------------------------------------------------------------------------------ privacy */

/** Strings that must never appear in an image: this machine's identity, paths and addresses. */
function forbiddenStrings(extra) {
  const out = new Set();
  const add = (s) => { if (s && String(s).trim().length >= 3) out.add(String(s).trim().toLowerCase()); };
  add(os.hostname());
  const user = os.userInfo().username;
  add(user);
  for (const part of user.split(/\s+/)) if (part.length >= 4) add(part);
  for (const p of [os.homedir(), os.tmpdir(), ROOT, ...extra]) {
    add(p);
    add(p.replace(/\\/g, '/'));
    try { add(fs.realpathSync.native(p)); } catch { /* gone */ }
  }
  for (const list of Object.values(os.networkInterfaces())) {
    for (const a of list || []) if (!a.internal && a.family === 'IPv4') add(a.address);
  }
  for (const k of ['COMPUTERNAME', 'USERDOMAIN', 'USERNAME', 'RUNNER_NAME']) add(process.env[k]);
  add((os.cpus()[0]?.model || '').trim());
  return [...out].filter((s) => s !== 'you' && s !== PC_NAME.toLowerCase());
}
let FORBIDDEN = [];

async function privacyCheck(page, label) {
  const text = await page.evaluate(() => {
    const parts = [document.body ? document.body.innerText : '', document.title];
    for (const el of document.querySelectorAll('input, textarea')) parts.push(el.value || '');
    for (const el of document.querySelectorAll('[title]')) parts.push(el.getAttribute('title'));
    for (const el of document.querySelectorAll('.xterm-rows, .tp-rtl-layer')) parts.push(el.textContent);
    return parts.join('\n').toLowerCase();
  });
  const hits = FORBIDDEN.filter((s) => text.includes(s));
  if (hits.length) throw new Error(`privacy check failed for ${label}: the page shows ${hits.map((h) => JSON.stringify(h)).join(', ')}`);
}

/* -------------------------------------------------------------------------------------- shots */

const written = [];  // {name, file, bytes, what}
const problems = []; // console errors, page errors, warnings

// Blinking cursors and the toasts (e.g. "Pixel 8 connected") are frozen / hidden, so every run shows the same.
const FREEZE_CSS = `
  .brand-mark i, .pair-cursor, .tpd-boot-mark i { animation: none !important; opacity: 1 !important; }
  .xterm .xterm-cursor-blink, .xterm-cursor-blink { animation: none !important; }
  .monaco-editor .cursors-layer .cursor { visibility: hidden !important; }
  .wb-toasts, #toasts { display: none !important; }
  * { caret-color: transparent !important; }
`;

async function settle(page) {
  await page.addStyleTag({ content: FREEZE_CSS }).catch(() => {});
  await page.evaluate(() => document.fonts && document.fonts.ready).catch(() => {});
  await page.waitForFunction(() => document.getAnimations().every((a) => a.playState !== 'running'
    || (a.effect && a.effect.getComputedTiming().iterations === Infinity)), null, { timeout: 4000 }).catch(() => {});
  // Two frames, so the last DOM change is painted.
  await page.evaluate(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
}

/**
 * Capture to OUT/<dir>/<name>.png (palette-optimized) or, when that is over MAX_BYTES, a JPEG of the
 * highest quality that fits. The other extension of the same name is removed.
 */
async function capture(page, rel, what) {
  await settle(page);
  const toasts = await page.$$eval('.wb-toast .wb-toast-msg', (els) => els.map((e) => e.textContent.trim())).catch(() => []);
  for (const t of toasts) problems.push(`[${rel}] toast hidden from the shot: ${t}`);
  await privacyCheck(page, rel);
  const base = path.join(OUT, ...rel.split('/'));
  fs.mkdirSync(path.dirname(base), { recursive: true });
  const png = await optimizePng(await page.screenshot({ type: 'png' }), { budget: Math.round(MAX_BYTES * 0.9) });
  let file;
  let buf;
  if (png.length <= MAX_BYTES) {
    file = `${base}.png`;
    buf = png;
  } else {
    for (const quality of [88, 82, 76, 70, 64, 58, 50]) {
      buf = await page.screenshot({ type: 'jpeg', quality });
      if (buf.length <= MAX_BYTES) break;
    }
    if (buf.length > MAX_BYTES) throw new Error(`${rel}: even the JPEG is ${(buf.length / 1024).toFixed(0)} KB (> ${MAX_BYTES / 1024} KB)`);
    file = `${base}.jpg`;
  }
  fs.writeFileSync(file, buf);
  for (const ext of ['.png', '.jpg']) if (`${base}${ext}` !== file && fs.existsSync(`${base}${ext}`)) fs.rmSync(`${base}${ext}`);
  written.push({ name: rel, file: path.relative(ROOT, file).split(path.sep).join('/'), bytes: buf.length, what });
  log(`  shot ${rel}${path.extname(file)} - ${(buf.length / 1024).toFixed(0)} KB`);
}

/* ------------------------------------------------------------------------------ the engine stack */

const REAL_TMP = fs.realpathSync.native(os.tmpdir());

function cleanEnv() {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) if (!/^(TERMPOCKET|VSCONTROL)_/i.test(k)) env[k] = v;
  return env;
}

/** A child with its stdout as JSON lines (`next(pred)`), stderr + stdout teed into a log file. */
function startChild(file, args, env, label, logFile) {
  const child = spawn(file, args, { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  const out = fs.createWriteStream(logFile, { flags: 'w' });
  const lines = [];
  let buf = '';
  let tail = '';
  child.stdout.setEncoding('utf8');
  child.stderr.setEncoding('utf8');
  child.stdout.on('data', (d) => {
    out.write(d);
    buf += d;
    let i;
    while ((i = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, i).replace(/\r$/, '');
      buf = buf.slice(i + 1);
      try { lines.push(JSON.parse(line)); } catch { /* not JSON */ }
    }
  });
  child.stderr.on('data', (d) => {
    out.write(d);
    tail = (tail + d).slice(-6000);
  });
  child.stdin.on('error', () => {});
  const exited = new Promise((resolve) => {
    child.once('exit', (code, signal) => resolve({ code, signal }));
    child.once('error', (error) => resolve({ code: null, signal: null, error }));
  });
  const next = (pred, what, ms = 60000) => waitFor(() => {
    const hit = lines.find(pred);
    if (hit) return hit;
    if (child.exitCode !== null || child.signalCode !== null) throw new Error(`${label} exited (${child.exitCode ?? child.signalCode}) before ${what}:\n${tail}`);
    return null;
  }, ms, `${label}: ${what}\n${tail}`);
  return { child, next, exited, out, tail: () => tail };
}

async function stopChild(c, ms = 8000) {
  if (!c || c.child.exitCode !== null || c.child.signalCode !== null) return;
  try { c.child.stdin.end(); } catch { /* closed */ }
  const t = setTimeout(() => { try { c.child.kill(); } catch { /* gone */ } }, ms);
  await c.exited;
  clearTimeout(t);
  c.out.end();
}

/**
 * tp-svc (with termpocket-ptyd as a plain child) and the engine in demo mode on fresh temp folders:
 * {base, home, data, token, machineId, port, gitEnv, stop()}.
 */
async function startStack() {
  for (const [what, file] of [['tp-svc (--svc)', SVC_BIN], ['termpocket-ptyd (--ptyd)', PTYD_BIN]]) {
    if (!fs.existsSync(file)) throw new Error(`${what} not found at ${file}: cargo build -p ${what.startsWith('tp-svc') ? 'tp-services --bin tp-svc' : 'termpocket-ptyd'}`);
  }
  const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-shots-'));
  const home = path.join(base, 'home');
  const data = path.join(base, 'data');
  for (const d of [home, data]) fs.mkdirSync(d, { recursive: true });
  const token = crypto.randomBytes(32).toString('base64url');
  const machineId = generateMachineId();
  fs.writeFileSync(path.join(home, 'config.json'), `${JSON.stringify({ port: 0, host: '127.0.0.1', token, machineId }, null, 2)}\n`);
  const gitEnv = makeGitEnv(base);
  const pipe = IS_WIN
    ? `\\\\.\\pipe\\termpocket-svc-shots-${process.pid}-${crypto.randomBytes(3).toString('hex')}`
    : path.join(os.tmpdir(), `tp-svc-shots-${process.pid}-${crypto.randomBytes(3).toString('hex')}.sock`);

  const svc = startChild(SVC_BIN, ['--config', home, '--data', data, '--pipe', pipe, '--ptyd', PTYD_BIN],
    { ...cleanEnv(), ...gitEnv, TERMPOCKET_PTYD_SPAWN: 'child' }, 'tp-svc', path.join(LOGS, 'tp-svc.log'));
  const stack = { base, home, data, token, machineId, gitEnv, port: 0, svc, engine: null };
  stack.stop = async () => {
    await stopChild(stack.engine);
    await stopChild(stack.svc);
    // tp-svc leaves its terminal host running on exit (as the app does): end it, it is ours.
    for (const { info } of ptydInfos(data)) {
      try { await hostRequest(info, 'shutdown', {}, { timeoutMs: 5000 }); } catch { /* not ours or gone */ }
    }
  };
  try {
    const hand = await svc.next((l) => l.t === 'svc' || l.t === 'fatal', 'the services handoff line');
    if (hand.t === 'fatal') throw new Error(`tp-svc failed to start: ${hand.message}`);
    const engine = startChild(process.execPath, [AGENT, '--managed'], {
      ...cleanEnv(),
      ...gitEnv,
      TERMPOCKET_HOME: home,
      TERMPOCKET_PORT: '0',
      TERMPOCKET_HOST: '127.0.0.1',
      TERMPOCKET_DRYRUN_INPUT: '1',
      TERMPOCKET_DEMO: '1',
    }, 'engine', path.join(LOGS, 'engine.log'));
    stack.engine = engine;
    engine.child.stdin.write(`${JSON.stringify({ t: 'svc', pipe: hand.pipe, secret: hand.secret })}\n`);
    const ready = await engine.next((l) => l.t === 'ready', 'the ready line');
    stack.port = ready.port;
    const need = ['fs', 'git', 'workspace', 'state', 'pty2'];
    await waitFor(async () => {
      let c = null;
      try {
        c = await rpc(stack.port, token, { track: false });
        return need.every((f) => c.info.features.includes(f));
      } catch {
        return false;
      } finally {
        c?.close();
      }
    }, 90000, `the engine features ${need.join(', ')}\n--- engine ---\n${engine.tail()}\n--- tp-svc ---\n${svc.tail()}`);
    return stack;
  } catch (err) {
    await stack.stop().catch(() => {});
    throw err;
  }
}

/* --------------------------------------------------------------------------------- terminals */

const ANSI = /\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[[0-?]*[ -/]*[@-~]|\x1b[@-Z\\-_]/g;
const PS1 = '\\[\\e[1;32m\\]you@DEV-PC\\[\\e[0m\\]:\\[\\e[1;34m\\]\\w\\[\\e[0m\\]\\$ ';

/** The bash of this machine: Git Bash on Windows (pty.shells "gitbash"), else bash. */
async function findBash(client) {
  const r = await client.call('pty.shells', {}).catch(() => null);
  const list = r && Array.isArray(r.shells) ? r.shells : [];
  const hit = list.find((s) => s.id === (IS_WIN ? 'gitbash' : 'bash'));
  if (hit && hit.path) return hit.path;
  const fallback = IS_WIN ? 'C:\\Program Files\\Git\\bin\\bash.exe' : '/bin/bash';
  if (fs.existsSync(fallback)) return fallback;
  throw new Error(`no bash found (pty.shells: ${list.map((s) => s.id).join(', ') || 'none'})`);
}

/**
 * A terminal of the folder `ws` in bash without a profile: the fixed prompt, the demo helpers first on
 * PATH, a cleared screen, then `command` typed at the prompt. Resolves the session id.
 */
async function demoTerminal(client, { ws, bash, bin, title, command, cols = 120, rows = 30 }) {
  // userTitle: the title is a name (titleSet), so a program's OSC title never replaces it in the
  // terminal tabs and the phone's list, where the shots find the terminals by these names.
  const s = await client.call('pty.create', { ws, shell: bash, args: ['--noprofile', '--norc', '-i'], title, userTitle: true, cols, rows }, 30000);
  const id = s.id;
  await client.call('pty.attach', { id });
  const output = () => client.events.filter((e) => e.ev === 'pty.data' && e.p && e.p.id === id).map((e) => e.p.d).join('').replace(ANSI, '');
  const setup = [
    `export PS1='${PS1}'`,
    `export PATH="${shPath(bin)}:$PATH"`,
    'export LANG=C.UTF-8 LC_ALL=C.UTF-8 HISTFILE=/dev/null',
    'hash -r',
    'echo __TP_""READY__',
    'clear',
  ].join('; ');
  await client.call('pty.input', { id, d: `${setup}\r` });
  try {
    await waitFor(() => {
      const out = output();
      const i = out.indexOf('__TP_READY__');
      return i >= 0 && out.indexOf('you@DEV-PC:', i) >= 0;
    }, 30000, `the prompt of terminal "${title}"`);
  } catch (err) {
    problems.push(`terminal "${title}": ${err.message.split('\n')[0]} (typing the command anyway)`);
  }
  if (command) await client.call('pty.input', { id, d: `${command}\r` });
  await client.call('pty.detach', { id }).catch(() => {});
  return id;
}

/* ------------------------------------------------------------------------------- the browser */

async function newContext(browser, opts, label) {
  const context = await browser.newContext(opts);
  context.setDefaultTimeout(20000);
  // Nothing leaves this machine: only the engine (127.0.0.1) and the routed tauri.localhost.
  await context.route((url) => /^https?:$/.test(url.protocol) && !['127.0.0.1', 'localhost', 'tauri.localhost'].includes(url.hostname), (r) => r.abort());
  // The page never touches the real clipboard.
  await context.addInitScript(() => {
    try {
      Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { readText: async () => '', writeText: async () => {} } });
    } catch { /* ignore */ }
  });
  context.on('page', (page) => watch(page, label));
  return context;
}

function watch(page, label) {
  page.on('console', (m) => { if (m.type() === 'error') problems.push(`[${label}] console: ${m.text().slice(0, 300)}`); });
  page.on('pageerror', (err) => problems.push(`[${label}] page error: ${err.message.slice(0, 300)}`));
}

const MIME = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8', '.json': 'application/json', '.svg': 'image/svg+xml', '.png': 'image/png',
  '.ico': 'image/x-icon', '.woff': 'font/woff', '.woff2': 'font/woff2', '.ttf': 'font/ttf', '.map': 'application/json',
  '.webmanifest': 'application/manifest+json', '.txt': 'text/plain; charset=utf-8',
};

/** apps/desktop/dist at http://tauri.localhost/ (the Windows app's origin). */
async function serveDist(context) {
  const root = fs.realpathSync.native(DIST);
  await context.route((url) => url.hostname === 'tauri.localhost', async (route) => {
    const u = new URL(route.request().url());
    let rel = decodeURIComponent(u.pathname).replace(/^\/+/, '');
    if (!rel) rel = 'workbench.html';
    const file = path.resolve(root, ...rel.split('/'));
    if (!file.startsWith(root + path.sep) || !fs.existsSync(file) || !fs.statSync(file).isFile()) {
      await route.fulfill({ status: 404, contentType: 'text/plain', body: 'Not Found' });
      return;
    }
    await route.fulfill({
      status: 200,
      contentType: MIME[path.extname(file).toLowerCase()] || 'application/octet-stream',
      headers: { 'Cache-Control': 'no-store' },
      body: fs.readFileSync(file),
    });
  });
}

/* ---------------------------------------------------------------------------- desktop shots */

const treeRow = (page, name) => page.locator('.wb-tree-row').filter({
  has: page.locator('.wb-tree-name', { hasText: new RegExp(`^${name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$`) }),
}).filter({ visible: true }).first();
const ACTIVE_PANE = '.wbc-term-main .wbc-term-pane:not([hidden])';

/** Boot (or switch) the window to `ws` (null: This PC's Welcome) and wait until the workbench is built. */
async function openPlace(page, ws, folderName) {
  await page.evaluate((target) => window.__TAURI__.core.invoke('window_switch', { machineId: 'local', ws: target }), ws);
  await page.reload();
  await page.waitForSelector('.wb-statusbar', { timeout: 60000 });
  if (folderName) {
    await page.waitForFunction((n) => document.title.includes(n), folderName, { timeout: 60000 });
  }
}

async function showTerminalPanel(page) {
  const tab = page.locator('.wb-panel-tab[data-view="terminal"]');
  if (!(await tab.isVisible().catch(() => false))) {
    await page.keyboard.press('Control+Backquote'); // View: Toggle Terminal (shell.js)
    await tab.waitFor({ state: 'visible', timeout: 10000 });
  }
  await tab.click();
}

/** Show the panel terminal `title`, focus it (a desktop view claims the size) and wait for `text`. */
async function showTerminal(page, title, text) {
  await showTerminalPanel(page);
  const tab = page.locator('.wbc-term-tab', { hasText: title }).first();
  await tab.waitFor({ timeout: 20000 });
  await tab.click();
  await page.waitForSelector(`${ACTIVE_PANE} .xterm-screen`, { timeout: 20000 });
  await page.locator(`${ACTIVE_PANE} .xterm-screen`).click({ position: { x: 40, y: 10 } });
  await page.waitForFunction(({ sel, t }) => {
    const p = document.querySelector(sel);
    return !!p && (p.textContent || '').replace(/\u00a0/g, ' ').includes(t);
  }, { sel: ACTIVE_PANE, t: text }, { timeout: 30000 });
}

/** Shows side bar view `id`. Clicking the item of the view already shown hides the side bar (as in VS Code), so it is
 *  clicked only when the view is not the one shown. */
async function showView(page, id) {
  const item = page.locator(`.wb-act-item[data-view="${id}"]`);
  await item.waitFor({ timeout: 20000 });
  if ((await item.getAttribute('aria-selected')) !== 'true') await item.click();
}

async function openFile(page, dirs, file) {
  await showView(page, 'explorer');
  for (const d of dirs) {
    const row = treeRow(page, d);
    await row.waitFor({ timeout: 30000 });
    if ((await row.getAttribute('aria-expanded')) !== 'true') await row.click();
  }
  const row = treeRow(page, file);
  await row.waitFor({ timeout: 20000 });
  await row.dblclick();
  await page.waitForSelector('.wb-editor-part .monaco-editor .view-lines', { timeout: 30000 });
}

async function desktopShots(browser, env) {
  const context = await newContext(browser, LAPTOP, 'desktop');
  await serveDist(context);
  const now = Date.now();
  const studio = {
    id: 'studio-mac', name: 'STUDIO-MAC', machineId: '01JDEMOSTUDIOMAC000000000Z', url: 'https://studio-mac.tail1234.ts.net',
    routes: { tailscale: 'https://studio-mac.tail1234.ts.net' }, deviceId: 'd_demo0000000000', lastUsed: now - 26 * 3600e3,
    wsUrl: `ws://127.0.0.1:${env.deadPort}/ws`, routeKind: 'tailscale',
  };
  await context.addInitScript(tauriShim, {
    port: env.stack.port, token: env.stack.token, machineId: env.stack.machineId, name: PC_NAME, os: OS_NAME, titleBar: TITLE_BAR,
    version: APP_VERSION, initialWs: null, savedPcs: [studio],
    seed: {
      [`termpocket.pcs.${studio.id}`]: {
        at: now - 3 * 3600e3, lastSeen: now - 3 * 3600e3, route: 'tailscale',
        recent: [
          { ws: 'a1b2c3d4e5f60718', name: 'ios-client', roots: ['/Users/you/code/ios-client'], lastOpened: now - 27 * 3600e3, openOn: [], terminals: { live: 2, attention: 0 } },
          { ws: 'b2c3d4e5f6071829', name: 'design-system', roots: ['/Users/you/code/design-system'], lastOpened: now - 4 * 86400e3, openOn: [], terminals: { live: 0, attention: 0 } },
        ],
      },
    },
  });
  const page = await context.newPage();
  lastPage = page;

  // 5. Welcome (no folder): Start, Continue / Recent (both folders), This PC with phone access.
  await page.goto(`${ORIGIN}/workbench.html`);
  await page.waitForSelector('.wb-statusbar', { timeout: 60000 });
  await page.waitForSelector('.tpw-title', { state: 'visible', timeout: 30000 });
  await page.waitForFunction(() => /my-app/.test(document.body.innerText) && /docs-site/.test(document.body.innerText), null, { timeout: 30000 });
  if (want('welcome')) await capture(page, 'desktop/welcome', 'Welcome page: Start, Continue where you left off, Recent folders, This PC with phone access');

  // docs-site once (the switcher's Recent), then my-app.
  await openPlace(page, env.docsWs, 'docs-site');
  await openPlace(page, env.appWs, 'my-app');

  // 1. Explorer + editor + terminal panel running `npm test`.
  await openFile(page, ['src', 'api'], 'routes.ts');
  await openFile(page, ['src'], 'server.ts');
  await showTerminal(page, 'tests', '12 passed');
  if (want('editor')) await capture(page, 'desktop/editor', 'Explorer with git decorations, the Monaco editor (src/server.ts) and the terminal panel running npm test');

  // 2. Source Control: Changes and the Graph (two branches, Incoming / Outgoing Changes), a diff.
  await showView(page, 'scm');
  await page.waitForFunction(() => document.querySelectorAll('.wbc-scm .scm-file').length >= 4, null, { timeout: 30000 });
  await page.waitForFunction(() => {
    const g = document.querySelector('.wbc-scm-pane.graph');
    const t = g ? g.textContent : '';
    return t.includes('Incoming Changes') && t.includes('Outgoing Changes');
  }, null, { timeout: 45000 });
  await page.locator('.wbc-scm .scm-file').filter({ hasText: 'server.ts' }).first().click();
  await page.waitForSelector('.wb-editor-part .monaco-diff-editor', { timeout: 30000 });
  await showTerminal(page, 'dev', 'ready');
  if (want('source-control')) await capture(page, 'desktop/source-control', 'Source Control: staged, modified and untracked changes, the Graph with a merged branch and Incoming / Outgoing Changes, a diff editor');

  // 3. Arabic: docs/README.ar.md in the editor and `cat` of it in bash (RTL rows drawn by rtlview.js).
  await openFile(page, ['docs'], 'README.ar.md');
  await showTerminal(page, 'bash', 'PORT=3000');
  await page.waitForSelector(`${ACTIVE_PANE} .tp-rtl-row`, { timeout: 15000 })
    .catch(() => problems.push('terminal-arabic: no RTL row (.tp-rtl-row) was drawn; the shot shows xterm\'s own order'));
  if (want('terminal-arabic')) await capture(page, 'desktop/terminal-arabic', 'Arabic text: docs/README.ar.md in the editor and printed by bash in the terminal (right-to-left rows)');

  // 4. The switcher (Ctrl+R): recent places, This PC's folders, a saved PC (offline), actions.
  await page.locator('.wb-editor-part .monaco-editor .view-lines').first().click();
  await page.keyboard.press('Control+R');
  const quick = page.locator('.wb-qi');
  if (!(await quick.isVisible().catch(() => false))) {
    await quick.waitFor({ state: 'visible', timeout: 3000 }).catch(async () => { await page.locator('.wb-tb-place').click(); });
  }
  await quick.waitFor({ state: 'visible', timeout: 10000 });
  await page.waitForFunction(() => {
    const q = document.querySelector('.wb-qi');
    const t = q ? q.textContent : '';
    return t.includes('docs-site') && t.includes('STUDIO-MAC');
  }, null, { timeout: 20000 });
  await page.waitForFunction(() => /offline/i.test((document.querySelector('.wb-qi') || {}).textContent || ''), null, { timeout: 15000 })
    .catch(() => problems.push('switcher: STUDIO-MAC was not marked offline yet'));
  if (want('switcher')) await capture(page, 'desktop/switcher', 'The folder / PC switcher (Ctrl+R): recent places, this PC\'s folders, another PC (offline), Clone / New Repository');
  await page.keyboard.press('Escape');
  await context.close();
}

/* ------------------------------------------------------------------------------ phone shots */

async function phoneShots(browser, env) {
  const base = `http://127.0.0.1:${env.stack.port}`;
  const context = await newContext(browser, PHONE, 'phone');
  const page = await context.newPage();
  lastPage = page;
  await page.goto(`${base}/#token=${encodeURIComponent(env.stack.token)}`);
  await page.waitForSelector('#statusPill[data-status="online"]', { timeout: 30000 });

  // 6. Terminals list.
  await page.click('#tab-terminals').catch(() => {});
  await page.waitForSelector('#panel-terminals.active', { timeout: 15000 }).catch(() => {});
  await page.locator('#panel-terminals .row', { hasText: 'claude' }).first().waitFor({ timeout: 30000 });
  await page.locator('#panel-terminals .row', { hasText: 'tests' }).first().waitFor({ timeout: 30000 });
  if (want('phone-terminals')) await capture(page, 'phone/terminals', 'Phone: the Terminals list (the folder\'s terminals on DEV-PC)');

  // 7. A live terminal: the scripted coding-agent session.
  await page.locator('#panel-terminals .row', { hasText: 'claude' }).first().locator('.row-main').click();
  await page.waitForSelector('#views .term-view .xterm-rows', { timeout: 20000 });
  await page.waitForFunction(() => {
    const el = document.querySelector('#views .term-view .xterm-rows');
    return !!el && el.textContent.replace(/\u00a0/g, ' ').includes('accept edits');
  }, null, { timeout: 30000 });
  if (want('phone-terminal')) await capture(page, 'phone/terminal', 'Phone: a live terminal (a scripted AI coding-agent session) with the extra-keys row');
  await context.close();

  // 8. Pairing: a phone that is not paired yet.
  const fresh = await newContext(browser, PHONE, 'phone-pairing');
  const p2 = await fresh.newPage();
  await p2.goto(`${base}/`);
  await p2.waitForSelector('.pair-screen', { state: 'visible', timeout: 30000 });
  if (want('phone-pairing')) await capture(p2, 'phone/pairing', 'Phone: the pairing screen (pairing code or link)');
  await fresh.close();
}

/* ------------------------------------------------------------------------------------- main */

function stageWeb() {
  if (fs.existsSync(path.join(DIST, 'workbench.html')) && fs.existsSync(path.join(DIST, 'vendor', 'xterm.js'))) return;
  log('  staging apps/desktop/dist (stage-web.mjs)');
  execFileSync(process.execPath, [path.join(ROOT, 'apps', 'desktop', 'scripts', 'stage-web.mjs')], { stdio: 'inherit' });
}

let stack = null;
let repos = null;
let browser = null;
let client = null;
let failed = null;
try {
  log(`TermPocket screenshots - out ${OUT}, workspace ${WORKSPACE}`);
  if (path.basename(WORKSPACE) !== 'my-app') throw new Error(`--workspace must end in my-app (got ${WORKSPACE})`);
  stageWeb();

  stack = await startStack();
  log(`  engine on 127.0.0.1:${stack.port} (demo mode), tp-svc + termpocket-ptyd running`);
  FORBIDDEN = forbiddenStrings([stack.base, SVC_BIN, PTYD_BIN]);

  repos = buildDemoRepos({ parent: path.dirname(WORKSPACE), gitEnv: stack.gitEnv, sessionSource: SESSION_SOURCE, tmpDir: stack.base });
  log(`  demo repositories in ${repos.parent}`);

  client = await rpc(stack.port, stack.token, { device: PHONE_NAME, track: false });
  const docs = await client.call('workspace.open', { path: repos.docsSite }, 30000);
  const app = await client.call('workspace.open', { path: repos.workspace }, 30000);
  const appWs = app.ws || app.id;
  const docsWs = docs.ws || docs.id;
  if (!/^[0-9a-f]{16}$/.test(String(appWs)) || !/^[0-9a-f]{16}$/.test(String(docsWs))) throw new Error(`workspace.open gave no workspace ids (${appWs}, ${docsWs})`);

  const bash = await findBash(client);
  const term = (o) => demoTerminal(client, { ws: appWs, bash, bin: repos.bin, ...o });
  await term({ title: 'tests', command: 'npm test' });
  await term({ title: 'dev', command: 'npm run dev' });
  await term({ title: 'bash', command: 'cat docs/README.ar.md' });
  await term({ title: 'claude', command: 'claude', cols: 46, rows: 36 });
  log(`  terminals running in ${path.basename(bash)}`);

  const deadPort = await freePort(); // nothing listens there: the saved PC "STUDIO-MAC" is offline
  const launch = { headless: !HEADED, args: ['--force-color-profile=srgb',
    // Local Network Access (Chrome 142+): the page (http://tauri.localhost, routed here) talks to the engine
    // on 127.0.0.1, which Chrome would block without a permission prompt in headless mode.
    '--disable-features=Translate,LocalNetworkAccessChecks,LocalNetworkAccessChecksWebSockets,BlockInsecurePrivateNetworkRequests,PrivateNetworkAccessSendPreflights'] };
  browser = await chromium.launch(CHROME ? { ...launch, executablePath: CHROME } : { ...launch, channel: 'chrome' });
  const env = { stack, appWs, docsWs, deadPort };
  await desktopShots(browser, env);
  await phoneShots(browser, env);
} catch (err) {
  failed = err;
  console.error(`FAILED: ${err.stack || err.message}`);
  // What the page showed when the step failed (a small JPEG in the logs artifact, never in docs/images).
  try { await lastPage?.screenshot({ path: path.join(LOGS, 'failed.jpg'), type: 'jpeg', quality: 60 }); } catch { /* ignore */ }
} finally {
  try { await browser?.close(); } catch { /* ignore */ }
  try { await client?.close(); } catch { /* ignore */ }
  if (stack) await stack.stop().catch((err) => console.error(`stopping the stack: ${err.message}`));
  if (repos && !KEEP_TEMP) log(`  ${removeDemoRepos(repos, repos.madeParent)}`);
  if (stack && !KEEP_TEMP) {
    try { fs.rmSync(stack.base, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 }); } catch { /* Windows may hold a handle */ }
  }
}

log('');
for (const w of written) log(`${w.file}  ${(w.bytes / 1024).toFixed(0)} KB  ${w.what}`);
if (problems.length) log(`\nnotes:\n  ${problems.join('\n  ')}`);
fs.writeFileSync(path.join(LOGS, 'screenshots-results.json'), `${JSON.stringify({ written, problems, failed: failed ? failed.message : null }, null, 2)}\n`);
if (process.env.GITHUB_STEP_SUMMARY) {
  const rows = written.map((w) => `| \`${w.file}\` | ${(w.bytes / 1024).toFixed(0)} KB | ${w.what} |`).join('\n');
  const md = `### README screenshots\n\n| file | size | shows |\n|---|---|---|\n${rows || '| (none) | | |'}\n\n${failed ? `**Failed:** ${failed.message.split('\n')[0]}\n\n` : ''}${problems.length ? `<details><summary>${problems.length} notes</summary>\n\n${problems.map((p) => `- ${p.replace(/\|/g, '\\|')}`).join('\n')}\n</details>\n` : ''}`;
  fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, md);
}
process.exit(failed ? 1 : 0);
