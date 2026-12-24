#!/usr/bin/env node
// Stages the bundle resources of the desktop app that come from this repository (desktop app M7, m67-spec §9.2).
// Since M7 the app bundles no Node: its own front door (crates/tp-door, Serve mode, in the app's process) serves
// the web app in place from the install folder, so nothing here is copied to a runtime folder any more.
//
//   node apps/desktop/scripts/stage-resources.mjs            (or: npm run stage:resources)
//
//   resources/web/      all of web/, with web/vendor (xterm.js, Monaco) from `npm ci` in agent/ (its postinstall
//                       vendors them): the PWA the front door serves to phones and browsers. tauri.conf.json
//                       bundle.resources "../resources/web/" -> "web/", installed as <install>\web\ on Windows and
//                       TermPocket.app/Contents/Resources/web/ on macOS; a web root is valid when index.html is a file
//   resources/helper/   the windows helper the front door runs in place (powershell reads winhelper.ps1 once and
//                       compiles winhelper.cs in memory, so nothing is locked or copied at runtime):
//                         winhelper.ps1, winhelper.cs   (Windows) copies of crates/tp-door/helper/winhelper.ps1 and
//                                                       .cs (moved there from agent/src in M7 phase C, review RC20)
//                         README.txt                    (macOS) "Windows only" (D14): the folder exists on every OS,
//                                                       so one tauri.conf.json serves both
//
// resources/ptyd/ (the terminal host) is staged by stage-ptyd.mjs. A resources/engine/ left by an older checkout
// (the M6 bundled Node engine) is deleted: tauri.conf.json no longer bundles it.
//
// Options:
//   --out <dir>         the web folder (default apps/desktop/resources/web)
//   --helper-out <dir>  the helper folder (default apps/desktop/resources/helper)
//   --arch <x64|arm64>  the target architecture (CI passes it). Checked, but it changes nothing: web/ and the
//                       helper are the same on every architecture, so the arm64 cross job stages them as is
//   --no-install        accepted and ignored (nothing is installed since M7)
//
// Removed in M7 (no Node in the app): --node, TERMPOCKET_ENGINE_NODE, the Node download of the cross job,
// `npm ci --omit=dev` of the staged agent, the engine's VERSION, BUILD.json and MANIFEST.sha256.
//
// Node built-ins only.

import { cpSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { listFiles } from './engine-manifest.mjs';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
/** The windows helper's files in the repo (m67 WP7 phase C, review RC20; agent/src until then). */
const HELPER_SRC = join(ROOT, 'crates', 'tp-door', 'helper');
const WEB = join(ROOT, 'web');
const IS_WIN = process.platform === 'win32';
const ARCHES = new Set(['x64', 'arm64']);
/** What an older checkout staged for the M6 engine (and the cross job's Node download). */
const STALE = [join(DESKTOP, 'resources', 'engine'), join(DESKTOP, 'resources', '.node-download')];
/** web/vendor must hold these (agent/scripts/vendor.js, run by `npm ci` in agent/). */
const VENDOR_FILES = [['vendor', 'xterm.js'], ['vendor', 'monaco', 'vs', 'loader.js']];

class StageError extends Error {}
/** Abort staging: the half-built folder is removed and the script exits 1. */
function fail(message) {
  throw new StageError(message);
}
const log = (message) => console.log(`stage-resources: ${message}`);
const warn = (message) => console.log(process.env.GITHUB_ACTIONS ? `::warning::stage-resources: ${message}` : `stage-resources: WARNING: ${message}`);

function parseArgs(argv) {
  const opts = {
    out: join(DESKTOP, 'resources', 'web'),
    helperOut: join(DESKTOP, 'resources', 'helper'),
    arch: null,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) fail(`${a} needs a value`);
      return argv[++i];
    };
    if (a === '--out') opts.out = resolve(value());
    else if (a === '--helper-out') opts.helperOut = resolve(value());
    else if (a === '--arch') opts.arch = value();
    else if (a === '--no-install') log('--no-install has no effect since M7 (nothing is installed)');
    else if (a === '-h' || a === '--help') {
      const lines = readFileSync(fileURLToPath(import.meta.url), 'utf8').split(/\r?\n/);
      const end = lines.findIndex((l, n) => n > 0 && !l.startsWith('//'));
      console.log(lines.slice(1, end).map((l) => l.replace(/^\/\/ ?/, '')).join('\n'));
      process.exit(0);
    } else fail(`unknown option ${a}`);
  }
  if (opts.arch !== null && !ARCHES.has(opts.arch)) fail(`--arch must be x64 or arm64 (got ${opts.arch})`);
  return opts;
}

const rel = (base, p) => relative(base, p).split(sep).join('/');

/** Files and bytes under `dir`. */
function sizeOf(dir) {
  const files = listFiles(dir);
  const bytes = files.reduce((n, f) => n + statSync(join(dir, ...f.split('/'))).size, 0);
  return { files, bytes };
}

/** Builds `dir` through `build(tmp)` in a temporary folder next to it, then swaps it in: never half-staged. */
function stageInto(dir, build) {
  const tmp = join(dirname(dir), `.${basename(dir)}.staging-${process.pid}`);
  rmSync(tmp, { recursive: true, force: true });
  mkdirSync(dirname(dir), { recursive: true });
  try {
    build(tmp);
    rmSync(dir, { recursive: true, force: true });
    renameSync(tmp, dir);
  } catch (err) {
    rmSync(tmp, { recursive: true, force: true });
    throw err;
  }
}

/** resources/web/: all of web/ (vendor/ included; a symlinked web/vendor is copied as files). */
function stageWeb(dir) {
  if (!existsSync(join(WEB, 'index.html'))) fail(`web/ not found at ${WEB}`);
  const missing = VENDOR_FILES.map((p) => join(WEB, ...p)).filter((f) => !existsSync(f));
  if (missing.length) fail(`web/vendor is incomplete (xterm.js, Monaco): run npm ci in agent/ first (missing ${missing.map((f) => rel(ROOT, f)).join(', ')})`);
  stageInto(dir, (tmp) => {
    cpSync(WEB, tmp, { recursive: true, dereference: true });
    const index = join(tmp, 'index.html');
    if (!existsSync(index) || !statSync(index).isFile()) fail('the staged web app has no index.html');
    for (const p of VENDOR_FILES) if (!existsSync(join(tmp, ...p))) fail(`the staged web app has no ${p.join('/')}`);
    listFiles(tmp); // throws on a symlink left in the copy
  });
}

/** The windows helper's files (crates/tp-door/helper): staged to resources/helper/ on Windows. */
const HELPER_FILES = ['winhelper.ps1', 'winhelper.cs'];
const HELPER_README = [
  'TermPocket windows helper',
  '',
  'Windows only. On Windows this folder holds winhelper.ps1 and winhelper.cs, which the app runs in place',
  'for the screen, input and system features. macOS has no helper: the app reports those features as',
  'unavailable on this PC (sys.info still works).',
  '',
].join('\n');

/** resources/helper/: the helper's two files (Windows) or README.txt (macOS). */
function stageHelper(dir) {
  stageInto(dir, (tmp) => {
    mkdirSync(tmp, { recursive: true });
    if (IS_WIN) {
      for (const f of HELPER_FILES) {
        const src = join(HELPER_SRC, f);
        if (!existsSync(src) || !statSync(src).size) fail(`the windows helper file ${rel(ROOT, src)} is missing or empty`);
        cpSync(src, join(tmp, f));
      }
    } else {
      writeFileSync(join(tmp, 'README.txt'), HELPER_README);
    }
  });
}

function removeStale(keep) {
  for (const dir of STALE) {
    if (!existsSync(dir) || keep.some((k) => resolve(k) === resolve(dir))) continue;
    rmSync(dir, { recursive: true, force: true });
    log(`removed the old ${rel(DESKTOP, dir)}/ (no Node since M7)`);
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (process.env.TERMPOCKET_ENGINE_NODE) warn('TERMPOCKET_ENGINE_NODE is set but has no effect since M7 (the app bundles no Node)');
  const arch = opts.arch || process.arch;
  if (arch !== process.arch) log(`--arch ${arch} on ${process.platform}-${process.arch}: web/ and the helper do not depend on the architecture`);

  stageWeb(opts.out);
  stageHelper(opts.helperOut);
  removeStale([opts.out, opts.helperOut]);

  const web = sizeOf(opts.out);
  const helper = sizeOf(opts.helperOut);
  const where = (dir) => `${rel(ROOT, dir) || dir}/`;
  log(
    `web: ${web.files.length} files, ${(web.bytes / 1048576).toFixed(1)} MB in ${where(opts.out)}; ` +
      `helper: ${helper.files.join(', ')} in ${where(opts.helperOut)} (${process.platform}-${arch})`,
  );
}

try {
  main();
} catch (err) {
  console.error(`stage-resources: ${err instanceof StageError ? err.message : err.stack || err}`);
  process.exit(1);
}
