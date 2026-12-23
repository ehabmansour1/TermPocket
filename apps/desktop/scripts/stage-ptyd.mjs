#!/usr/bin/env node
// Stages the terminal host (termpocket-ptyd, crates/ptyd) into apps/desktop/resources/ptyd/, which
// Tauri bundles as a resource (bundle.resources "../resources/ptyd/" -> "ptyd/"). The app copies it to
// <data>/runtime/ptyd-<PTYD_VERSION>/ and runs it from there (m5 spec D25).
//
//   node apps/desktop/scripts/stage-ptyd.mjs --arch x64|arm64 --bin <built termpocket-ptyd(.exe)> [--out <dir>]
//
//   resources/ptyd/
//     termpocket-ptyd(.exe)   the binary, built with `cargo build -p termpocket-ptyd --profile release-ptyd`
//     VERSION                 PTYD_VERSION (crates/ptyd/Cargo.toml "version"), no newline
//     MANIFEST.sha256         engine-manifest.mjs format: "<sha256>  <path>\n" per file
//
// Checks: the binary's CPU matches --arch (PE machine on Windows, Mach-O CPU type on macOS); when it
// can run here, `--version` prints VERSION. macOS: ad-hoc signature (`codesign --force -s -`, then
// `codesign -v`). D28: a warning when ptyd or tp-ipc changed since the last release tag while the
// version did not (each change must bump PTYD_VERSION, which keys the pipe, lock and runtime folder).
//
// Node built-ins only. Exit code 1 on any failure (the half-built folder is removed).

import { spawnSync } from 'node:child_process';
import { chmodSync, copyFileSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { buildManifest, MANIFEST_NAME } from './engine-manifest.mjs';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
const ARCHES = new Set(['x64', 'arm64']);
const PTYD_CARGO = join(ROOT, 'crates', 'ptyd', 'Cargo.toml');
/** Source trees whose changes must bump PTYD_VERSION (D28). */
const VERSIONED_TREES = ['crates/ptyd', 'crates/tp-ipc'];

class StageError extends Error {}
function fail(message) {
  throw new StageError(message);
}
const log = (message) => console.log(`stage-ptyd: ${message}`);
const warn = (message) => console.log(process.env.GITHUB_ACTIONS ? `::warning::stage-ptyd: ${message}` : `stage-ptyd: WARNING: ${message}`);

function parseArgs(argv) {
  const opts = { arch: null, bin: null, out: join(DESKTOP, 'resources', 'ptyd') };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) fail(`${a} needs a value`);
      return argv[++i];
    };
    if (a === '--arch') opts.arch = value();
    else if (a === '--bin') opts.bin = resolve(value());
    else if (a === '--out') opts.out = resolve(value());
    else if (a === '-h' || a === '--help') {
      console.log(readFileSync(fileURLToPath(import.meta.url), 'utf8').split('\n').slice(1, 19).join('\n'));
      process.exit(0);
    } else fail(`unknown option ${a}`);
  }
  if (!opts.arch) opts.arch = process.arch;
  if (!ARCHES.has(opts.arch)) fail(`--arch must be x64 or arm64 (got ${opts.arch})`);
  if (!opts.bin) fail('--bin <path of the built termpocket-ptyd> is required');
  return opts;
}

const rel = (base, p) => relative(base, p).split(sep).join('/');

/** `version` of the [package] section of a Cargo.toml text. */
function cargoVersion(text) {
  let inPackage = false;
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith('[')) inPackage = line === '[package]';
    else if (inPackage) {
      const m = /^version\s*=\s*"([^"]+)"/.exec(line);
      if (m) return m[1];
    }
  }
  return null;
}

/** CPU of a thin 64-bit Mach-O file: 'arm64', 'x64', or null (as stage-resources.mjs). */
function machoArch(file) {
  const b = readFileSync(file).subarray(0, 8);
  if (b.length < 8 || b.readUInt32LE(0) !== 0xfeedfacf) return null;
  return { 0x0100000c: 'arm64', 0x01000007: 'x64' }[b.readUInt32LE(4)] ?? null;
}

/** CPU of a PE image ('x64', 'arm64'), or null. */
function peArch(file) {
  const b = readFileSync(file);
  if (b.length < 0x40 || b.readUInt16LE(0) !== 0x5a4d) return null;
  const at = b.readUInt32LE(0x3c);
  if (at + 6 > b.length || b.readUInt32LE(at) !== 0x00004550) return null;
  return { 0x8664: 'x64', 0xaa64: 'arm64' }[b.readUInt16LE(at + 4)] ?? null;
}

function run(cmd, args) {
  const r = spawnSync(cmd, args, { encoding: 'utf8', windowsHide: true, timeout: 60_000 });
  if (r.error) fail(`${cmd} ${args.join(' ')}: ${r.error.message}`);
  if (r.status !== 0) fail(`${cmd} ${args.join(' ')} exited with ${r.status}: ${(r.stderr || r.stdout || '').trim()}`);
  return r.stdout;
}

/** Output of a git command in the repository, or null when git or the object is unavailable. */
function git(args) {
  const r = spawnSync('git', args, { cwd: ROOT, encoding: 'utf8', windowsHide: true, timeout: 30_000 });
  return r.status === 0 ? r.stdout.trim() : null;
}

/** D28: the version must change whenever ptyd or tp-ipc changed since the last release. */
function checkVersionBump(version) {
  const tag = git(['describe', '--tags', '--abbrev=0', 'HEAD']);
  if (!tag) {
    log('no release tag in this checkout; the D28 version check is skipped');
    return;
  }
  const tagged = git(['show', `${tag}:crates/ptyd/Cargo.toml`]);
  const taggedVersion = tagged ? cargoVersion(tagged) : null;
  if (!taggedVersion) {
    log(`${tag} has no crates/ptyd; nothing to compare`);
    return;
  }
  if (taggedVersion !== version) {
    log(`PTYD_VERSION ${version} (last release ${tag}: ${taggedVersion})`);
    return;
  }
  const changed = VERSIONED_TREES.filter((tree) => {
    const before = git(['rev-parse', `${tag}:${tree}`]);
    const now = git(['rev-parse', `HEAD:${tree}`]);
    const dirty = git(['status', '--porcelain', '--', tree]);
    return before !== now || !!dirty;
  });
  if (changed.length) {
    warn(`${changed.join(' and ')} changed since ${tag}, but PTYD_VERSION is still ${version}: bump crates/ptyd/Cargo.toml (D28), or installed apps keep running the old build under the same version`);
  } else {
    log(`PTYD_VERSION ${version}, unchanged since ${tag}`);
  }
}

function main() {
  const opts = parseArgs(process.argv.slice(2));
  if (!existsSync(opts.bin) || !statSync(opts.bin).isFile()) fail(`no binary at ${opts.bin} (cargo build -p termpocket-ptyd --profile release-ptyd)`);
  const version = cargoVersion(readFileSync(PTYD_CARGO, 'utf8'));
  if (!version || !/^\d+\.\d+\.\d+/.test(version)) fail(`no version in ${rel(ROOT, PTYD_CARGO)}`);

  const isMacho = machoArch(opts.bin) !== null;
  const isPe = peArch(opts.bin) !== null;
  const actual = isMacho ? machoArch(opts.bin) : isPe ? peArch(opts.bin) : null;
  if (!actual) fail(`${opts.bin} is not a 64-bit PE or Mach-O executable`);
  if (actual !== opts.arch) fail(`${opts.bin} is built for ${actual}, not ${opts.arch}`);
  const name = isPe ? 'termpocket-ptyd.exe' : 'termpocket-ptyd';

  const out = opts.out;
  const tmp = `${out}.tmp-${process.pid}`;
  rmSync(tmp, { recursive: true, force: true });
  try {
    mkdirSync(tmp, { recursive: true });
    const exe = join(tmp, name);
    copyFileSync(opts.bin, exe);
    if (!isPe) chmodSync(exe, 0o755);

    if (isMacho && process.platform === 'darwin') {
      run('codesign', ['--force', '-s', '-', exe]);
      run('codesign', ['-v', exe]);
      log(`ad-hoc signed ${name}`);
    } else if (isMacho) {
      warn(`${name} is not signed (codesign needs macOS)`);
    }

    // It runs here only when the OS and CPU match (not in the cross-built arm64 job).
    const native = (isPe ? process.platform === 'win32' : process.platform === 'darwin') && process.arch === opts.arch;
    if (native) {
      const printed = run(exe, ['--version']).trim();
      if (printed !== version) fail(`${name} --version printed ${JSON.stringify(printed)}, Cargo.toml says ${version}`);
      log(`${name} --version: ${printed}`);
    }

    writeFileSync(join(tmp, 'VERSION'), version);
    writeFileSync(join(tmp, MANIFEST_NAME), buildManifest(tmp));

    rmSync(out, { recursive: true, force: true });
    mkdirSync(dirname(out), { recursive: true });
    renameSync(tmp, out);
  } catch (err) {
    rmSync(tmp, { recursive: true, force: true });
    throw err;
  }

  checkVersionBump(version);
  const size = statSync(join(out, name)).size;
  log(`${name} ${version} (${opts.arch}, ${(size / 1048576).toFixed(1)} MB) in ${rel(ROOT, out) || out}/`);
}

try {
  main();
} catch (err) {
  console.error(`stage-ptyd: ${err instanceof StageError ? err.message : err.stack || err}`);
  process.exit(1);
}
