#!/usr/bin/env node
// Copies the UMD builds of xterm.js and its fit addon into ../web/vendor/ so the PWA can load
// them locally (no CDN), plus Monaco's minified AMD build (node_modules/monaco-editor/min/vs →
// ../web/vendor/monaco/vs) for the desktop Code workbench, and the decoders for TIFF and HEIC pictures
// (../web/vendor/images/, js/images.js). Run automatically on `npm install` (postinstall) or via
// `npm run vendor`.
import fs from 'node:fs';
import path from 'node:path';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const agentDir = path.resolve(here, '..');
const outDir = path.resolve(agentDir, '..', 'web', 'vendor');
const require = createRequire(path.join(agentDir, 'package.json'));

/** [package-relative source, output file name] — names fixed by PROTOCOL.md §6. */
const FILES = [
  ['@xterm/xterm/lib/xterm.js', 'xterm.js'],
  ['@xterm/xterm/css/xterm.css', 'xterm.css'],
  ['@xterm/addon-fit/lib/addon-fit.js', 'addon-fit.js'],
];

/** Resolve a file inside an installed package without relying on its "exports" map. */
function resolvePackageFile(spec) {
  const parts = spec.split('/');
  const pkgName = spec.startsWith('@') ? parts.slice(0, 2).join('/') : parts[0];
  const rest = parts.slice(spec.startsWith('@') ? 2 : 1).join('/');
  // Walk node_modules directories upward from the agent dir (handles hoisting).
  let dir = agentDir;
  for (;;) {
    const candidate = path.join(dir, 'node_modules', pkgName, rest);
    if (fs.existsSync(candidate)) return candidate;
    const parent = path.dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
  // Last resort: Node's resolver (works when the package exposes package.json).
  const pkgJson = require.resolve(`${pkgName}/package.json`);
  return path.join(path.dirname(pkgJson), rest);
}

/**
 * Monaco (optional): copy ONLY monaco-editor/min/vs to web/vendor/monaco/vs. Skipped when the
 * installed version is already there (web/vendor/monaco/VERSION), so re-running is cheap.
 * Returns false when Monaco is installed but could not be copied.
 */
function vendorMonaco() {
  let pkgDir;
  try {
    pkgDir = path.dirname(resolvePackageFile('monaco-editor/package.json'));
  } catch {
    console.warn('vendor: monaco-editor not installed — the desktop Code workbench falls back to the plain editor');
    return true;
  }
  const src = path.join(pkgDir, 'min', 'vs');
  const dest = path.join(outDir, 'monaco', 'vs');
  const stamp = path.join(outDir, 'monaco', 'VERSION');
  try {
    const version = JSON.parse(fs.readFileSync(path.join(pkgDir, 'package.json'), 'utf8')).version;
    if (fs.existsSync(path.join(dest, 'loader.js')) && fs.existsSync(stamp)
      && fs.readFileSync(stamp, 'utf8').trim() === version) {
      console.log(`vendor: monaco-editor ${version} already in web/vendor/monaco/vs`);
      return true;
    }
    fs.rmSync(dest, { recursive: true, force: true });
    fs.mkdirSync(path.dirname(dest), { recursive: true });
    fs.cpSync(src, dest, { recursive: true, filter: (f) => !f.endsWith('.map') });
    fs.writeFileSync(stamp, `${version}
`);
    console.log(`vendor: monaco-editor ${version} min/vs -> web/vendor/monaco/vs`);
    return true;
  } catch (err) {
    console.error(`vendor: failed to copy monaco-editor/min/vs: ${err.message}`);
    return false;
  }
}

/**
 * The picture decoders (optional): ES modules for the worker of js/images.js, with their licences.
 *   utif.js     utif2 (TIFF, MIT) with the pako (inflate, MIT) it needs. Both are written for
 *               <script> or require(), so each runs in a function where those names are its own.
 *   libheif.js  libheif-js (HEIC, LGPL-3.0), unchanged: its build with the WebAssembly inside.
 * Returns false when they are installed but could not be written.
 */
export function vendorImages(dest = path.join(outDir, 'images'), find = resolvePackageFile) {
  let files;
  try {
    files = Object.fromEntries(Object.entries({
      utif: 'utif2/UTIF.js', utifLicense: 'utif2/LICENSE',
      pako: 'pako/dist/pako_inflate.min.js', pakoLicense: 'pako/LICENSE',
      heif: 'libheif-js/libheif-wasm/libheif-bundle.mjs', heifLicense: 'libheif-js/libheif-wasm/LICENSE', heifPackage: 'libheif-js/package.json',
    }).map(([k, spec]) => [k, fs.readFileSync(find(spec), 'utf8')]));
  } catch {
    console.warn('vendor: utif2 / libheif-js not installed — TIFF and HEIC pictures are shown only where the browser knows them');
    return true;
  }
  try {
    const { version } = JSON.parse(files.heifPackage);
    fs.mkdirSync(dest, { recursive: true });
    const write = (name, text) => fs.writeFileSync(path.join(dest, name), text);
    write('utif.js', `// Made by agent/scripts/vendor.js from utif2 and pako (MIT, see utif.LICENSE.txt and pako.LICENSE.txt).
const pako = (function (module, exports, define) {
${files.pako}
return module.exports; }).call({}, ...((m) => [m, m.exports])({ exports: {} }), undefined);
const UTIF = (function (module, exports, define, require, process, window, console) {
${files.utif}
return module.exports; }).call({}, ...((m) => [m, m.exports])({ exports: {} }), undefined, () => pako, undefined, {}, { log() {} });
export default UTIF;
`);
    write('utif.LICENSE.txt', files.utifLicense);
    write('pako.LICENSE.txt', files.pakoLicense);
    write('libheif.js', files.heif);
    write('libheif.LICENSE.txt', `libheif.js is libheif-wasm/libheif-bundle.mjs of the npm package libheif-js ${version}, unchanged:
libheif (https://github.com/strukturag/libheif) and libde265 (https://github.com/strukturag/libde265),
built by https://github.com/catdad-experiments/libheif-emscripten. To use another build of them, replace
libheif.js by a module with the same interface.

${files.heifLicense}`);
    console.log(`vendor: utif2, pako, libheif-js ${version} -> web/vendor/images/`);
    return true;
  } catch (err) {
    console.error(`vendor: failed to write the picture decoders: ${err.message}`);
    return false;
  }
}

function main() {
  fs.mkdirSync(outDir, { recursive: true });
  let failed = 0;
  for (const [src, name] of FILES) {
    try {
      const from = resolvePackageFile(src);
      const to = path.join(outDir, name);
      fs.copyFileSync(from, to);
      console.log(`vendor: ${src} -> ${path.relative(path.resolve(agentDir, '..'), to)}`);
    } catch (err) {
      failed++;
      console.error(`vendor: failed to copy ${src}: ${err.message}`);
    }
  }
  if (!vendorMonaco()) failed++;
  if (!vendorImages()) failed++;
  if (failed) {
    console.error(`vendor: ${failed} file(s) could not be copied — is "npm install" complete?`);
    process.exitCode = 1;
  }
}

// Not when a test imports vendorImages (the real path: the folder may be reached through a link).
if (process.argv[1] && fs.realpathSync(process.argv[1]) === fs.realpathSync(fileURLToPath(import.meta.url))) main();
