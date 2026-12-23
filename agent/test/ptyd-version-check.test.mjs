// tools/check-ptyd-version.mjs: the D28 gate (a change to crates/ptyd or crates/tp-ipc must raise
// PTYD_VERSION above the last desktop-v* release), against throwaway git repositories.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { pathToFileURL } from 'node:url';

import { cargoVersion, checkPtydVersion, lockVersion, versionCmp } from '../../tools/check-ptyd-version.mjs';

const cargo = (v) => `[package]\nname = "termpocket-ptyd"\n# a comment\nversion = "${v}"\n\n[dependencies]\nserde = { version = "1" }\n`;
const lock = (v) => `version = 4\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n\n[[package]]\nname = "termpocket-ptyd"\nversion = "${v}"\ndependencies = [\n "serde",\n]\n`;

function repo(t) {
  const dir = mkdtempSync(join(tmpdir(), 'tp-ptyd-version-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const git = (...args) =>
    execFileSync('git', ['-c', 'user.name=test', '-c', 'user.email=test@example.invalid', '-c', 'commit.gpgsign=false', '-c', 'tag.gpgsign=false', ...args], {
      cwd: dir,
      encoding: 'utf8',
      windowsHide: true,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
  const write = (rel, text) => {
    mkdirSync(dirname(join(dir, rel)), { recursive: true });
    writeFileSync(join(dir, rel), text);
  };
  const commit = (msg) => {
    git('add', '-A');
    git('commit', '-q', '-m', msg);
  };
  git('init', '-q');
  write('crates/ptyd/Cargo.toml', cargo('2.0.0'));
  write('crates/ptyd/src/lib.rs', 'pub fn a() {}\n');
  write('crates/tp-ipc/src/lib.rs', 'pub fn b() {}\n');
  write('crates/tp-services/src/lib.rs', 'pub fn c() {}\n');
  write('Cargo.lock', lock('2.0.0'));
  commit('first');
  return { dir, git, write, commit };
}

test('versionCmp follows tp-ipc version_cmp', () => {
  assert.equal(versionCmp('2.1.0', '2.0.0'), 1);
  assert.equal(versionCmp('2.0.0', '2.0.0'), 0);
  assert.equal(versionCmp('2.0', '2.0.0'), 0);
  assert.equal(versionCmp('2.10.0', '2.9.1'), 1);
  assert.equal(versionCmp('1.9.0', '2.0.0'), -1);
  assert.equal(versionCmp('2.0.0-rc1', '2.0.0'), -1);
  assert.equal(versionCmp('2.0.0', '2.0.0-rc1'), 1);
});

test('cargoVersion and lockVersion read the package version only', () => {
  assert.equal(cargoVersion(cargo('2.1.0')), '2.1.0');
  assert.equal(cargoVersion('[dependencies]\nversion = "9"\n'), null);
  assert.equal(lockVersion(lock('2.1.0')), '2.1.0');
  assert.equal(lockVersion(lock('2.1.0'), 'nope'), null);
});

test('no release tag yet: nothing to compare locally, an error in CI', (t) => {
  const r = repo(t);
  const local = checkPtydVersion({ root: r.dir });
  assert.equal(local.ok, true);
  assert.equal(local.baseline, null);
  assert.equal(checkPtydVersion({ root: r.dir, ci: true }).ok, false);
});

test('a ptyd change under the same version fails; raising it passes', (t) => {
  const r = repo(t);
  r.git('tag', 'desktop-v0.6.2');
  r.write('crates/tp-services/src/lib.rs', 'pub fn c() { /* services only */ }\n');
  r.commit('services only');
  let res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.ok, true, res.errors.join('\n'));
  assert.deepEqual(res.changed, []);

  r.write('crates/ptyd/src/lib.rs', 'pub fn a() { /* bundled ConPTY */ }\n');
  r.commit('ptyd change');
  res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.ok, false);
  assert.equal(res.baseline, 'desktop-v0.6.2');
  assert.deepEqual(res.changed, ['crates/ptyd/src/lib.rs']);
  assert.match(res.errors[0], /crates\/ptyd changed since desktop-v0\.6\.2, but PTYD_VERSION is still 2\.0\.0/);

  // Uncommitted: the working tree counts locally.
  r.write('crates/ptyd/Cargo.toml', cargo('2.1.0'));
  res = checkPtydVersion({ root: r.dir });
  assert.equal(res.ok, true, res.errors.join('\n'));
  assert.match(res.warnings.join('\n'), /Cargo\.lock has termpocket-ptyd 2\.0\.0/);
  r.write('Cargo.lock', lock('2.1.0'));
  r.commit('ptyd 2.1.0');
  res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.ok, true, res.errors.join('\n'));
  assert.deepEqual(res.warnings, []);
});

test('tp-ipc counts too, and a new file in it as well; a lower version fails', (t) => {
  const r = repo(t);
  r.git('tag', 'desktop-v0.6.2');
  r.write('crates/tp-ipc/src/new.rs', '// new\n');
  let res = checkPtydVersion({ root: r.dir });
  assert.equal(res.ok, false);
  assert.deepEqual(res.changed, ['crates/tp-ipc/src/new.rs']);
  r.write('crates/ptyd/Cargo.toml', cargo('1.9.0'));
  res = checkPtydVersion({ root: r.dir });
  assert.equal(res.ok, false);
  assert.match(res.errors[0], /is 1\.9\.0, lower than 2\.0\.0/);
});

test('the release commit itself is checked against the release before it', (t) => {
  const r = repo(t);
  r.git('tag', 'desktop-v0.6.1');
  r.write('crates/ptyd/src/lib.rs', 'pub fn a() { /* changed */ }\n');
  r.commit('ptyd change, no bump');
  r.git('tag', 'desktop-v0.6.2');
  let res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.baseline, 'desktop-v0.6.1');
  assert.equal(res.ok, false, 'a release that forgot the bump is caught on its own tag');

  // The newest tag reachable from HEAD is the baseline, not a newer one elsewhere.
  r.write('crates/ptyd/Cargo.toml', cargo('2.1.0'));
  r.commit('bump');
  r.git('tag', 'desktop-v0.6.3');
  const branch = r.git('rev-parse', '--abbrev-ref', 'HEAD').trim();
  r.git('checkout', '-q', '-b', 'side', 'desktop-v0.6.2');
  r.write('crates/ptyd/src/side.rs', '// side\n');
  r.commit('side branch');
  r.git('tag', 'desktop-v0.7.0');
  r.git('checkout', '-q', branch);
  res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.baseline, 'desktop-v0.6.2');
  assert.equal(res.ok, true, res.errors.join('\n'));
});

test('a pre-release tag sorts before its release; tags on the release commit are skipped', (t) => {
  const r = repo(t);
  r.git('tag', 'desktop-v0.7.0-rc1');
  r.write('crates/ptyd/src/lib.rs', 'pub fn a() { /* fix */ }\n');
  r.write('crates/ptyd/Cargo.toml', cargo('2.1.0'));
  r.commit('fix, bumped');
  r.git('tag', 'desktop-v0.7.0');
  r.write('crates/ptyd/src/lib.rs', 'pub fn a() { /* later, not bumped */ }\n');
  r.commit('later');
  let res = checkPtydVersion({ root: r.dir, ci: true });
  assert.equal(res.baseline, 'desktop-v0.7.0', 'the release, not its rc');
  assert.equal(res.ok, false);

  // Two tags on the release commit (an rc retagged as the release): the baseline is the one before.
  const s = repo(t);
  s.git('tag', 'desktop-v0.6.2');
  s.write('crates/ptyd/src/lib.rs', 'pub fn a() { /* not bumped */ }\n');
  s.commit('change');
  s.git('tag', 'desktop-v0.7.0-rc1');
  s.git('tag', 'desktop-v0.7.0');
  res = checkPtydVersion({ root: s.dir, ci: true });
  assert.equal(res.baseline, 'desktop-v0.6.2');
  assert.equal(res.ok, false);
});

test('a shallow clone cannot be checked in CI', (t) => {
  const r = repo(t);
  r.git('tag', 'desktop-v0.6.2');
  const clone = mkdtempSync(join(tmpdir(), 'tp-ptyd-shallow-'));
  t.after(() => rmSync(clone, { recursive: true, force: true }));
  execFileSync('git', ['clone', '-q', '--depth', '1', pathToFileURL(r.dir).href, clone], { windowsHide: true, stdio: 'ignore' });
  const res = checkPtydVersion({ root: clone, ci: true });
  assert.equal(res.ok, false);
  assert.match(res.errors[0], /fetch-depth: 0/);
  assert.equal(checkPtydVersion({ root: clone }).ok, true, 'locally only a warning');
});
