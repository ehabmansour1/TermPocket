#!/usr/bin/env node
// Builds apps/desktop/dist/, the frontend Tauri bundles (tauri.conf.json build.frontendDist):
//
//   node apps/desktop/scripts/stage-web.mjs      (or: npm run stage, in apps/desktop)
//
//   1. empties dist/,
//   2. copies web/** (with web/vendor: xterm.js and Monaco, vendored by `npm ci` in agent/),
//      minus what only the PWA needs: sw.js, manifest.webmanifest, tools/ and README.md,
//   3. copies apps/desktop/ui/* (launcher.html, ...) over the top.
//
// Node built-ins only, no build step: the files are served exactly as the agent serves web/.

import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, statSync } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
const WEB = join(ROOT, 'web');
const UI = join(DESKTOP, 'ui');
const DIST = join(DESKTOP, 'dist');

/** Paths under web/ (forward slashes) that the desktop app does not ship. */
const SKIP = new Set(['sw.js', 'manifest.webmanifest', 'tools', 'README.md']);
/** Files that must be present after staging (vendored ones first: the usual thing to be missing). */
const REQUIRED = ['vendor/xterm.js', 'vendor/addon-fit.js', 'vendor/monaco/vs/loader.js', 'index.html', 'app.js', 'launcher.html'];

function fail(message) {
  console.error(`stage-web: ${message}`);
  process.exit(1);
}

const rel = (base, p) => relative(base, p).split(sep).join('/');

if (!existsSync(join(WEB, 'index.html'))) fail(`web/ not found at ${WEB}`);
if (!existsSync(join(WEB, 'vendor', 'xterm.js'))) {
  fail('web/vendor is missing (xterm.js, Monaco): run npm ci in agent/ first.');
}
if (!existsSync(UI) || !statSync(UI).isDirectory()) fail(`apps/desktop/ui not found at ${UI}`);

rmSync(DIST, { recursive: true, force: true });
mkdirSync(DIST, { recursive: true });

// dereference: web/vendor may be a symlink / junction to another checkout's vendor folder.
cpSync(WEB, DIST, {
  recursive: true,
  dereference: true,
  filter: (src) => !SKIP.has(rel(WEB, src)),
});
for (const name of readdirSync(UI)) {
  cpSync(join(UI, name), join(DIST, name), { recursive: true, dereference: true });
}

const missing = REQUIRED.filter((f) => !existsSync(join(DIST, f)));
if (missing.length) {
  const hint = missing.some((f) => f.startsWith('vendor/')) ? ' (run npm ci in agent/ first)' : '';
  fail(`missing after staging: ${missing.join(', ')}${hint}`);
}

let files = 0;
const count = (dir) => {
  for (const d of readdirSync(dir, { withFileTypes: true })) {
    if (d.isDirectory()) count(join(dir, d.name));
    else files++;
  }
};
count(DIST);
console.log(`stage-web: ${files} files in ${rel(ROOT, DIST)}/ (web/ + apps/desktop/ui/)`);
