#!/usr/bin/env node
// D28 gate (m5 spec D10, D25, D28; §6.5, §6.8): every change to crates/ptyd or crates/tp-ipc must raise
// PTYD_VERSION (crates/ptyd/Cargo.toml "version"). The version names the pipe, the lock and info files
// and the staged runtime folder <data>/runtime/ptyd-<V>/; only a higher version proxy-adopts the
// running ptyd. A change shipped under the same version never runs on installed machines: the app
// keeps connecting to the running copy ("same version, different build; keeping the running copy").
//
//   node tools/check-ptyd-version.mjs          # local: also counts uncommitted changes
//   node tools/check-ptyd-version.mjs --ci     # CI: a shallow clone or no desktop-v* tag is an error
//
// The baseline is the newest desktop-v* tag reachable from HEAD. When that tag is on HEAD itself and
// neither tree has uncommitted changes (the release build), the tag before it is the baseline. The
// working tree (tracked changes and new files) is compared with the baseline:
//   neither tree changed                       ok
//   changed, version higher than the tag's     ok
//   changed, version the same or lower         error (exit 1)
// A Cargo.lock whose termpocket-ptyd entry differs from Cargo.toml is a warning (cargo rewrites it).
// The CI job needs the full history and the tags (actions/checkout with fetch-depth: 0).
//
// Node built-ins only. Exit code 0 = OK, 1 = the version was not raised (or the check cannot run in --ci).

import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

/** Source trees whose changes must raise PTYD_VERSION (D28). */
export const VERSIONED_TREES = ['crates/ptyd', 'crates/tp-ipc'];
export const PTYD_CARGO = 'crates/ptyd/Cargo.toml';
export const TAG_GLOB = 'desktop-v*';
const LOCK = 'Cargo.lock';
const PTYD_PACKAGE = 'termpocket-ptyd';

/** The `[package]` version of a Cargo.toml, or null. */
export function cargoVersion(text) {
  let inPackage = false;
  for (const raw of String(text).split(/\r?\n/)) {
    const line = raw.trim();
    if (line.startsWith('[')) inPackage = line === '[package]';
    else if (inPackage) {
      const m = /^version\s*=\s*"([^"]+)"/.exec(line);
      if (m) return m[1];
    }
  }
  return null;
}

/** The version of package `name` in a Cargo.lock, or null. */
export function lockVersion(text, name = PTYD_PACKAGE) {
  const blocks = String(text).split(/\r?\n(?=\[\[package\]\])/);
  for (const block of blocks) {
    const n = /^name\s*=\s*"([^"]+)"/m.exec(block);
    if (n && n[1] === name) {
      const v = /^version\s*=\s*"([^"]+)"/m.exec(block);
      return v ? v[1] : null;
    }
  }
  return null;
}

/**
 * Dotted-version order, as ptyd and the services compare versions (tp-ipc info.rs `version_cmp`):
 * numeric parts, a missing part is 0, a pre-release (`2.1.0-rc1`) sorts before its release.
 * Returns -1, 0 or 1.
 */
export function versionCmp(a, b) {
  const split = (v) => {
    const i = v.indexOf('-');
    return i < 0 ? [v, null] : [v.slice(0, i), v.slice(i + 1)];
  };
  const [coreA, preA] = split(String(a));
  const [coreB, preB] = split(String(b));
  const pa = coreA.split('.');
  const pb = coreB.split('.');
  const cmp = (x, y) => (x < y ? -1 : x > y ? 1 : 0);
  for (let i = 0; i < Math.max(pa.length, pb.length); i++) {
    const x = pa[i] ?? '0';
    const y = pb[i] ?? '0';
    const numeric = /^\d+$/.test(x) && /^\d+$/.test(y);
    const ord = numeric ? cmp(BigInt(x), BigInt(y)) : cmp(x, y);
    if (ord !== 0) return ord;
  }
  if (preA === null && preB === null) return 0;
  if (preA === null) return 1;
  if (preB === null) return -1;
  return cmp(preA, preB);
}

/** Runs git in `root`: its trimmed stdout, or null when it fails. */
function gitIn(root) {
  return (args) => {
    const r = spawnSync('git', args, { cwd: root, encoding: 'utf8', windowsHide: true, timeout: 60_000, maxBuffer: 64 * 1024 * 1024 });
    return r.status === 0 ? r.stdout.trim() : null;
  };
}

const lines = (text) => (text ? text.split(/\r?\n/).filter(Boolean) : []);

/**
 * The D28 check of the repository at `root`.
 * @param {{root: string, ci?: boolean}} o
 * @returns {{ok: boolean, errors: string[], warnings: string[], notes: string[], baseline: string|null,
 *            version: string|null, baseVersion: string|null, changed: string[]}}
 */
export function checkPtydVersion({ root, ci = false }) {
  const git = gitIn(root);
  const res = { ok: true, errors: [], warnings: [], notes: [], baseline: null, version: null, baseVersion: null, changed: [] };
  const error = (m) => {
    res.ok = false;
    res.errors.push(m);
  };
  // `skip` is an error in CI: there a check that cannot run must not pass silently.
  const skip = (m) => (ci ? error(m) : res.warnings.push(`${m}; the check is skipped`));

  const cargoPath = join(root, PTYD_CARGO);
  res.version = existsSync(cargoPath) ? cargoVersion(readFileSync(cargoPath, 'utf8')) : null;
  if (!res.version) {
    error(`no version in ${PTYD_CARGO}`);
    return res;
  }
  const head = git(['rev-parse', 'HEAD']);
  if (!head) {
    skip('not a git checkout');
    return res;
  }
  if (git(['rev-parse', '--is-shallow-repository']) === 'true') {
    skip('shallow clone: the release tags and their history are missing (actions/checkout needs fetch-depth: 0)');
    return res;
  }

  // Uncommitted changes in the versioned trees (tracked and new files).
  const dirty = lines(git(['status', '--porcelain', '--untracked-files=all', '--', ...VERSIONED_TREES]));
  // Newest first. versionsort.suffix=- puts a pre-release before its release (desktop-v0.7.0-rc1 <
  // desktop-v0.7.0); git's plain version sort puts it after, and the rc would become the baseline.
  const tags = lines(git(['-c', 'versionsort.suffix=-', 'tag', '-l', TAG_GLOB, '--merged', 'HEAD', '--sort=-v:refname']));
  if (!tags.length) {
    const any = lines(git(['tag', '-l', TAG_GLOB])).length > 0;
    if (any) res.notes.push(`no ${TAG_GLOB} tag is reachable from HEAD; nothing to compare`);
    else skip(`no ${TAG_GLOB} tags in this clone (git fetch --tags)`);
    return res;
  }
  const atHead = (tag) => git(['rev-parse', `${tag}^{commit}`]) === head;
  let baseline = tags[0];
  if (dirty.length === 0 && atHead(baseline)) {
    // HEAD is the release itself: check it against the release before (any other tag on the same
    // commit, an rc retagged as the release, is the same build and is skipped too).
    baseline = tags.find((t) => !atHead(t)) ?? null;
    if (!baseline) {
      res.notes.push(`HEAD is ${tags[0]}, the first release; nothing to compare`);
      return res;
    }
  }
  res.baseline = baseline;

  const taggedCargo = git(['show', `${baseline}:${PTYD_CARGO}`]);
  res.baseVersion = taggedCargo ? cargoVersion(taggedCargo) : null;
  if (!res.baseVersion) {
    res.notes.push(`${baseline} has no ${PTYD_CARGO}; nothing to compare`);
    return res;
  }

  const tracked = git(['diff', '--name-only', baseline, '--', ...VERSIONED_TREES]);
  if (tracked === null) {
    skip(`git diff against ${baseline} failed`);
    return res;
  }
  const untracked = lines(git(['ls-files', '--others', '--exclude-standard', '--', ...VERSIONED_TREES]));
  res.changed = [...new Set([...lines(tracked), ...untracked])].sort();

  const order = versionCmp(res.version, res.baseVersion);
  if (!res.changed.length) {
    res.notes.push(`${VERSIONED_TREES.join(' and ')} unchanged since ${baseline}; PTYD_VERSION ${res.version}`);
  } else if (order > 0) {
    res.notes.push(`${res.changed.length} file(s) changed since ${baseline}; PTYD_VERSION ${res.baseVersion} -> ${res.version}`);
  } else {
    const trees = VERSIONED_TREES.filter((t) => res.changed.some((f) => f === t || f.startsWith(`${t}/`)));
    const how = order === 0 ? `is still ${res.version}` : `is ${res.version}, lower than ${res.baseVersion}`;
    error(
      `${trees.join(' and ')} changed since ${baseline}, but PTYD_VERSION ${how}: raise "version" in ${PTYD_CARGO} ` +
        `(and the ${PTYD_PACKAGE} entry of ${LOCK}) above ${res.baseVersion} (D28). Under the same version installed ` +
        'apps keep running the old build and never adopt the new one.',
    );
  }

  const lockPath = join(root, LOCK);
  if (existsSync(lockPath)) {
    const locked = lockVersion(readFileSync(lockPath, 'utf8'));
    if (locked && locked !== res.version) {
      res.warnings.push(`${LOCK} has ${PTYD_PACKAGE} ${locked}, ${PTYD_CARGO} ${res.version}: update ${LOCK} too`);
    }
  }
  return res;
}

function main() {
  const ci = process.argv.includes('--ci');
  const root = resolve(dirname(fileURLToPath(import.meta.url)), '..');
  const res = checkPtydVersion({ root, ci });
  const gha = !!process.env.GITHUB_ACTIONS;
  for (const m of res.notes) console.log(`check-ptyd-version: ${m}`);
  if (res.changed.length && !res.ok) {
    const shown = res.changed.slice(0, 30);
    console.log(`check-ptyd-version: changed since ${res.baseline}:\n  ${shown.join('\n  ')}${res.changed.length > shown.length ? `\n  … and ${res.changed.length - shown.length} more` : ''}`);
  }
  for (const m of res.warnings) console.log(gha ? `::warning title=PTYD_VERSION::${m}` : `check-ptyd-version: WARNING: ${m}`);
  for (const m of res.errors) console.log(gha ? `::error title=PTYD_VERSION::${m}` : `check-ptyd-version: ERROR: ${m}`);
  if (res.ok) console.log(`check-ptyd-version: OK (PTYD_VERSION ${res.version}${res.baseline ? `, last release ${res.baseline}: ${res.baseVersion}` : ''})`);
  process.exitCode = res.ok ? 0 : 1;
}

const invoked = process.argv[1] && resolve(process.argv[1]).toLowerCase() === fileURLToPath(import.meta.url).toLowerCase();
if (invoked) main();
