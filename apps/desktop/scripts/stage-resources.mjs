#!/usr/bin/env node
// Builds apps/desktop/resources/engine/, the engine Tauri bundles as a resource (tauri.conf.json
// bundle.resources -> "engine/"). The app copies it to <data>/runtime/engine-<version>/ and runs
// `node agent/src/index.js --managed` from there. Also stages apps/desktop/resources/helper/
// (bundle.resources -> "helper/", desktop app M6b): the windows helper the app's door runs in place
// (powershell reads winhelper.ps1 once and compiles winhelper.cs in memory, so nothing is locked or copied
// at runtime). On macOS there is no helper (D14): the folder only holds README.txt, so one tauri.conf.json
// serves every OS.
//
//   node apps/desktop/scripts/stage-resources.mjs            (or: npm run stage:resources)
//
//   resources/engine/
//     node(.exe)        the Node.js runtime: by default the one running this script (in CI that is
//                       actions/setup-node's Node 24 for the runner's OS and architecture)
//     agent/            src/, monitor/, package.json, package-lock.json and the production
//                       node_modules (npm ci --omit=dev --ignore-scripts), minus what only the
//                       vendoring step needs (monaco-editor, @xterm/*), .bin and *.pdb
//     web/              all of web/, with web/vendor (xterm.js, Monaco) from `npm ci` in agent/
//     VERSION           the app version (tauri.conf.json "version"), no newline
//     BUILD.json        node version, platform, arch, agent version (information only)
//     MANIFEST.sha256   "<sha256>  <path>" for every other file, sorted (engine-manifest.mjs)
//
//   resources/helper/
//     winhelper.ps1, winhelper.cs   (Windows) copies of agent/src/winhelper.ps1 and winhelper.cs
//     README.txt                    (macOS) "Windows only"
//
// Options:
//   --out <dir>       output folder (default apps/desktop/resources/engine)
//   --helper-out <dir>  the helper folder (default apps/desktop/resources/helper)
//   --node <file>     Node binary to bundle (default: env TERMPOCKET_ENGINE_NODE, else this Node)
//   --arch <x64|arm64>  the target architecture (CI passes it); default: this machine's
//   --no-install      copy agent/node_modules from this checkout instead of running npm ci
//                     (offline local builds; the checkout's modules must match this OS/arch)
//
// No native modules (M6b): node-pty left the bundle with the Node fallback terminal host (m5 D3; it is a
// devDependency now, for the legacy pipe-v1 tests), so the staged agent is plain JavaScript.
//
// Cross-architecture (macOS only): `--arch arm64` on an Intel Mac (or `--arch x64` on Apple
// Silicon) stages the other architecture. GitHub's Apple Silicon runners are often unavailable, so
// CI builds the arm64 app on the Intel runner. The Node runtime is then downloaded from nodejs.org
// (the version running this script, checked against SHASUMS256.txt) and its Mach-O header and
// signature are checked. Nothing of the other architecture can run here, so the load probe is
// skipped (and CI skips the engine smoke test for that job). Other OSes cannot be staged.
//
// Node built-ins only.

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, cpSync, existsSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildManifest, listFiles, MANIFEST_NAME } from './engine-manifest.mjs';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
const AGENT = join(ROOT, 'agent');
const WEB = join(ROOT, 'web');
const IS_WIN = process.platform === 'win32';
const ARCHES = new Set(['x64', 'arm64']);

class StageError extends Error {}
/** Abort staging: the half-built folder is removed and the script exits 1. */
function fail(message) {
  throw new StageError(message);
}
const log = (message) => console.log(`stage-resources: ${message}`);
const warn = (message) => console.log(process.env.GITHUB_ACTIONS ? `::warning::stage-resources: ${message}` : `stage-resources: WARNING: ${message}`);

function parseArgs(argv) {
  const opts = {
    out: join(DESKTOP, 'resources', 'engine'),
    helperOut: join(DESKTOP, 'resources', 'helper'),
    node: process.env.TERMPOCKET_ENGINE_NODE || process.execPath,
    arch: null,
    install: true,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) fail(`${a} needs a value`);
      return argv[++i];
    };
    if (a === '--out') opts.out = resolve(value());
    else if (a === '--helper-out') opts.helperOut = resolve(value());
    else if (a === '--node') opts.node = resolve(value());
    else if (a === '--arch') opts.arch = value();
    else if (a === '--no-install') opts.install = false;
    else if (a === '-h' || a === '--help') {
      console.log(readFileSync(fileURLToPath(import.meta.url), 'utf8').split('\n').slice(1, 44).join('\n'));
      process.exit(0);
    } else fail(`unknown option ${a}`);
  }
  return opts;
}

const rel = (base, p) => relative(base, p).split(sep).join('/');

/** The app version: tauri.conf.json "version", else apps/desktop/package.json. */
function appVersion() {
  for (const file of [join(DESKTOP, 'src-tauri', 'tauri.conf.json'), join(DESKTOP, 'package.json')]) {
    try {
      const v = JSON.parse(readFileSync(file, 'utf8')).version;
      if (typeof v === 'string' && /^\d+\.\d+\.\d+/.test(v)) return v;
    } catch {
      /* try the next one */
    }
  }
  fail('no version in src-tauri/tauri.conf.json or package.json');
}

/** {version, arch, platform} of a Node binary, by running it. */
function nodeInfo(node) {
  const r = spawnSync(node, ['-p', 'JSON.stringify({version: process.version, arch: process.arch, platform: process.platform})'], { encoding: 'utf8' });
  if (r.status !== 0) fail(`cannot run ${node}: ${r.error?.message || r.stderr}`);
  return JSON.parse(r.stdout.trim());
}

function run(cmd, args, cwd) {
  // npm is npm.cmd on Windows, which Node only spawns through a shell. The arguments are fixed words.
  const r = spawnSync(cmd, args, { cwd, stdio: 'inherit', shell: IS_WIN });
  if (r.status !== 0) fail(`${cmd} ${args.join(' ')} failed (${r.error?.message || `exit ${r.status}`})`);
}

/** Dependencies only agent/scripts/vendor.js uses: their output is already in web/vendor. */
const VENDOR_ONLY = new Set(['monaco-editor', '@xterm/xterm', '@xterm/addon-fit']);

/**
 * Top-level package names the engine needs at runtime: the closure of agent/package.json's
 * dependencies minus VENDOR_ONLY, following installed packages' dependencies and the optional
 * dependencies that are installed. devDependencies (@lydell/node-pty, @xterm/headless) never ship.
 */
function runtimePackages(agentDir) {
  const nodeModules = join(agentDir, 'node_modules');
  const deps = (pkg) => [...Object.keys(pkg.dependencies || {}), ...Object.keys(pkg.optionalDependencies || {})];
  const keep = new Set();
  const queue = deps(JSON.parse(readFileSync(join(agentDir, 'package.json'), 'utf8'))).filter((n) => !VENDOR_ONLY.has(n));
  while (queue.length) {
    const name = queue.shift();
    if (keep.has(name)) continue;
    const pj = join(nodeModules, ...name.split('/'), 'package.json');
    if (!existsSync(pj)) continue; // an optional dependency for another platform
    keep.add(name);
    queue.push(...deps(JSON.parse(readFileSync(pj, 'utf8'))));
  }
  return keep;
}

function prune(agentDir) {
  const nodeModules = join(agentDir, 'node_modules');
  const keep = runtimePackages(agentDir);
  for (const d of readdirSync(nodeModules, { withFileTypes: true })) {
    if (d.name.startsWith('@') && d.isDirectory()) {
      const scope = join(nodeModules, d.name);
      for (const s of readdirSync(scope)) if (!keep.has(`${d.name}/${s}`)) rmSync(join(scope, s), { recursive: true, force: true });
      if (!readdirSync(scope).length) rmSync(scope, { recursive: true, force: true });
    } else if (!keep.has(d.name) && d.name !== '.package-lock.json') {
      rmSync(join(nodeModules, d.name), { recursive: true, force: true }); // also .bin (symlinks / shims) and .cache
    }
  }
  // Debug symbols (never loaded).
  const walk = (dir) => {
    for (const d of readdirSync(dir, { withFileTypes: true })) {
      const p = join(dir, d.name);
      if (d.isDirectory()) walk(p);
      else if (d.name.endsWith('.pdb')) rmSync(p, { force: true });
    }
  };
  walk(nodeModules);
}

/** The windows helper's files (agent/src): staged to resources/helper/ on Windows. */
const HELPER_FILES = ['winhelper.ps1', 'winhelper.cs'];
const HELPER_README = [
  'TermPocket windows helper',
  '',
  'Windows only. On Windows this folder holds winhelper.ps1 and winhelper.cs, which the app runs in place',
  'for the screen, input and system features. macOS has no helper: the app reports those features as',
  'unavailable on this PC (sys.info still works).',
  '',
].join('\n');

/** resources/helper/: the helper's two files (Windows) or README.txt (macOS); built next to it, then swapped in. */
function stageHelper(dir) {
  const tmp = join(dirname(dir), `.${basename(dir)}.staging-${process.pid}`);
  rmSync(tmp, { recursive: true, force: true });
  mkdirSync(tmp, { recursive: true });
  try {
    if (IS_WIN) {
      for (const f of HELPER_FILES) {
        const src = join(AGENT, 'src', f);
        if (!existsSync(src) || !statSync(src).size) fail(`the windows helper file ${rel(ROOT, src)} is missing or empty`);
        cpSync(src, join(tmp, f));
      }
    } else {
      writeFileSync(join(tmp, 'README.txt'), HELPER_README);
    }
    rmSync(dir, { recursive: true, force: true });
    mkdirSync(dirname(dir), { recursive: true });
    renameSync(tmp, dir);
  } catch (err) {
    rmSync(tmp, { recursive: true, force: true });
    throw err;
  }
  log(`helper: ${listFiles(dir).join(', ')} in ${rel(ROOT, dir) || dir}/`);
}

/** CPU of a thin 64-bit Mach-O file: 'arm64', 'x64', or null (anything else). */
function machoArch(file) {
  const b = readFileSync(file).subarray(0, 8);
  if (b.length < 8 || b.readUInt32LE(0) !== 0xfeedfacf) return null;
  return { 0x0100000c: 'arm64', 0x01000007: 'x64' }[b.readUInt32LE(4)] ?? null;
}

/**
 * Downloads the official macOS Node binary `version` for `arch` into `dir`, verified against the
 * release's SHASUMS256.txt. Returns the path of its bin/node.
 */
async function downloadNode(version, arch, dir) {
  const name = `node-${version}-darwin-${arch}`;
  const base = `https://nodejs.org/dist/${version}`;
  const get = async (url) => {
    const res = await fetch(url);
    if (!res.ok) fail(`GET ${url}: HTTP ${res.status}`);
    return Buffer.from(await res.arrayBuffer());
  };
  const sums = (await get(`${base}/SHASUMS256.txt`)).toString('utf8');
  const want = sums
    .split('\n')
    .map((line) => line.trim().split(/\s+/))
    .find((parts) => parts[1] === `${name}.tar.gz`)?.[0];
  if (!want) fail(`${name}.tar.gz is not listed in ${base}/SHASUMS256.txt`);
  const tarball = await get(`${base}/${name}.tar.gz`);
  const got = createHash('sha256').update(tarball).digest('hex');
  if (got !== want) fail(`${name}.tar.gz: sha256 ${got}, expected ${want}`);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  const archive = join(dir, `${name}.tar.gz`);
  writeFileSync(archive, tarball);
  const r = spawnSync('tar', ['-xzf', archive, '-C', dir, `${name}/bin/node`], { stdio: 'inherit' });
  if (r.status !== 0) fail(`tar could not extract ${name}/bin/node`);
  log(`downloaded ${name}.tar.gz (sha256 ${got.slice(0, 16)}..., matches SHASUMS256.txt)`);
  return join(dir, name, 'bin', 'node');
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const version = appVersion();

  if (!existsSync(join(AGENT, 'src', 'index.js'))) fail(`agent/ not found at ${AGENT}`);
  if (!existsSync(join(WEB, 'vendor', 'xterm.js')) || !existsSync(join(WEB, 'vendor', 'monaco', 'vs', 'loader.js'))) {
    fail('web/vendor is incomplete (xterm.js, Monaco): run npm ci in agent/ first.');
  }
  if (opts.arch && !ARCHES.has(opts.arch)) fail(`--arch must be x64 or arm64 (got ${opts.arch})`);
  const targetArch = opts.arch || process.arch;
  const cross = targetArch !== process.arch;
  if (cross && process.platform !== 'darwin') fail(`cannot stage ${targetArch} on ${process.platform}-${process.arch}: cross-architecture staging is macOS only`);
  if (cross && opts.node !== process.execPath) fail('--node / TERMPOCKET_ENGINE_NODE cannot be combined with a cross-architecture --arch (the runtime is downloaded)');
  if (cross && !opts.install) fail('--no-install cannot be combined with a cross-architecture --arch (the checkout was installed for this machine)');
  const target = `${process.platform}-${targetArch}`;

  let node;
  if (cross) {
    log(`cross-architecture staging: ${process.platform}-${process.arch} -> ${target}`);
    opts.node = await downloadNode(process.version, targetArch, join(DESKTOP, 'resources', '.node-download'));
    const arch = machoArch(opts.node);
    if (arch !== targetArch) fail(`the downloaded Node is ${arch ?? 'not a thin Mach-O 64 binary'}, expected ${targetArch}`);
    node = { version: process.version, platform: process.platform, arch: targetArch };
  } else {
    if (!existsSync(opts.node)) fail(`Node binary not found: ${opts.node}`);
    node = nodeInfo(opts.node);
    if (node.platform !== process.platform) fail(`${opts.node} is for ${node.platform}, this is ${process.platform}`);
    if (node.arch !== process.arch) fail(`${opts.node} is ${node.arch} but this Node is ${process.arch}: pass --arch for a cross-architecture build`);
  }
  if (Number(node.version.slice(1).split('.')[0]) < 20) fail(`Node ${node.version} is too old (the agent needs >= 20)`);

  // Build next to the target, then swap it in: an interrupted run never leaves a half-staged tree.
  const out = opts.out;
  const tmp = join(dirname(out), `.${basename(out)}.staging-${process.pid}`);
  rmSync(tmp, { recursive: true, force: true });
  mkdirSync(tmp, { recursive: true });
  try {
    // 1. The runtime.
    const nodeName = IS_WIN ? 'node.exe' : 'node';
    cpSync(opts.node, join(tmp, nodeName), { dereference: true });
    if (!IS_WIN) chmodSync(join(tmp, nodeName), 0o755);
    log(`node ${node.version} (${node.platform}-${node.arch}) from ${opts.node}`);

    // 2. The agent and its production dependencies.
    const agent = join(tmp, 'agent');
    mkdirSync(agent);
    for (const d of ['src', 'monitor']) cpSync(join(AGENT, d), join(agent, d), { recursive: true, dereference: true });
    for (const f of ['package.json', 'package-lock.json']) cpSync(join(AGENT, f), join(agent, f));
    const nodeModules = join(agent, 'node_modules');
    if (opts.install) {
      // --os/--cpu: the target's optional dependencies, should a production dependency ever have any.
      const platformArgs = cross ? [`--os=${process.platform}`, `--cpu=${targetArch}`] : [];
      log(['npm ci --omit=dev --ignore-scripts', ...platformArgs, 'in the staged agent'].join(' '));
      run(IS_WIN ? 'npm.cmd' : 'npm', ['ci', '--omit=dev', '--ignore-scripts', '--no-audit', '--no-fund', ...platformArgs], agent);
    } else {
      if (!existsSync(join(AGENT, 'node_modules', 'ws'))) fail('--no-install: agent/node_modules is missing (run npm ci in agent/)');
      // monaco-editor alone is ~100 MB: leave it out of the copy (prune() drops the rest).
      const skip = new Set(['monaco-editor', '.bin', '.cache']);
      log('copying agent/node_modules from this checkout (--no-install)');
      cpSync(join(AGENT, 'node_modules'), nodeModules, {
        recursive: true,
        dereference: true,
        filter: (src) => !skip.has(rel(join(AGENT, 'node_modules'), src).split('/')[0]),
      });
    }
    prune(agent);
    if (existsSync(join(nodeModules, '@lydell'))) fail('@lydell/node-pty is staged: it is a devDependency since M6b and must not ship');

    if (cross) {
      if (spawnSync('codesign', ['--verify', opts.node]).status !== 0) fail(`the downloaded Node has no valid signature (${opts.node})`);
      warn(`cross-architecture build: the ${target} engine is staged but was not run (no ${targetArch} CPU here)`);
    } else {
      // The bundled Node loads the agent's runtime dependencies from the staged folder.
      const probe = spawnSync(join(tmp, nodeName), ['-e', "require('ws');require('qrcode-terminal');"], { cwd: agent, encoding: 'utf8' });
      if (probe.status !== 0) fail(`the bundled Node cannot load the agent's dependencies: ${(probe.stderr || probe.error?.message || '').trim().split('\n').slice(-3).join(' | ')}`);
    }

    // 3. The web app the engine serves to phones and browsers (all of it, with vendor/).
    cpSync(WEB, join(tmp, 'web'), { recursive: true, dereference: true });

    // 4. Version, build info, manifest.
    const agentVersion = JSON.parse(readFileSync(join(AGENT, 'package.json'), 'utf8')).version;
    writeFileSync(join(tmp, 'VERSION'), version);
    writeFileSync(
      join(tmp, 'BUILD.json'),
      `${JSON.stringify({ appVersion: version, agentVersion, node: node.version, platform: node.platform, arch: node.arch }, null, 2)}\n`,
    );
    writeFileSync(join(tmp, MANIFEST_NAME), buildManifest(tmp));

    rmSync(out, { recursive: true, force: true });
    mkdirSync(dirname(out), { recursive: true });
    renameSync(tmp, out);
  } catch (err) {
    rmSync(tmp, { recursive: true, force: true });
    throw err;
  }

  stageHelper(opts.helperOut);

  const files = listFiles(out);
  const bytes = files.reduce((n, f) => n + statSync(join(out, ...f.split('/'))).size, 0);
  log(`${files.length} files, ${(bytes / 1048576).toFixed(1)} MB in ${rel(ROOT, out) || out}/ (engine ${version})`);
}

main().catch((err) => {
  console.error(`stage-resources: ${err instanceof StageError ? err.message : err.stack || err}`);
  process.exit(1);
});
