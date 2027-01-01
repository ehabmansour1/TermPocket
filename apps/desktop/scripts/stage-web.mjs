#!/usr/bin/env node
// Builds apps/desktop/dist/, the frontend Tauri bundles (tauri.conf.json build.frontendDist):
//
//   node apps/desktop/scripts/stage-web.mjs      (or: npm run stage, in apps/desktop)
//
//   1. empties dist/,
//   2. copies web/** (with web/vendor: xterm.js, Monaco and the picture decoders, vendored by `npm ci` in agent/),
//      minus what only the phone app (PWA) needs: index.html, app.js, sw.js, manifest.webmanifest,
//      tools/ and README.md. The desktop windows load workbench.html, never the phone app,
//   3. copies apps/desktop/ui/* (workbench.html, workbench.js, update.html, ...) over the top (an
//      M0 launcher.* left in a working tree is not copied),
//   4. checks the update window's script (update.js) with node --check: it is not in check-refs'
//      graph, which lives under web/.
//
// The copy of web/ the front door serves to phones (resources/web/) is staged separately by
// stage-resources.mjs. Node built-ins only, no build step: the files are served as they are.

import { cpSync, existsSync, mkdirSync, readdirSync, rmSync, statSync } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
const WEB = join(ROOT, 'web');
const UI = join(DESKTOP, 'ui');
const DIST = join(DESKTOP, 'dist');

/** Paths under web/ (forward slashes) that the desktop app does not ship. */
const SKIP = new Set(['index.html', 'app.js', 'sw.js', 'manifest.webmanifest', 'tools', 'README.md']);
/** apps/desktop/ui/ files that are never staged (the M0 launcher, removed in M1). */
const UI_SKIP = /^launcher\./;
/** Files that must be present after staging (vendored ones first: the usual thing to be missing). */
const REQUIRED = [
  'vendor/xterm.js', 'vendor/addon-fit.js', 'vendor/monaco/vs/loader.js', 'vendor/images/utif.js', 'vendor/images/libheif.js',
  'workbench.html', 'workbench.js',
  'update.html', 'update.js', 'update.css',
];

function fail(message) {
  console.error(`stage-web: ${message}`);
  process.exit(1);
}

const rel = (base, p) => relative(base, p).split(sep).join('/');

if (!existsSync(join(WEB, 'js'))) fail(`web/ not found at ${WEB}`);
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
  if (UI_SKIP.test(name)) continue;
  cpSync(join(UI, name), join(DIST, name), { recursive: true, dereference: true });
}

const missing = REQUIRED.filter((f) => !existsSync(join(DIST, f)));
if (missing.length) {
  const hint = missing.some((f) => f.startsWith('vendor/')) ? ' (run npm ci in agent/ first)' : '';
  fail(`missing after staging: ${missing.join(', ')}${hint}`);
}

// The update window's script: a syntax error would leave that window blank.
const checked = spawnSync(process.execPath, ['--check', join(DIST, 'update.js')], { encoding: 'utf8' });
if (checked.status !== 0) {
  const why = (checked.stderr || (checked.error && checked.error.message) || '').trim();
  fail(`update.js does not parse (node --check): ${why}`);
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
