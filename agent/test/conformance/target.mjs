// The harness switch of the conformance suite (m67-spec §11.3): which front door a stack runs, what it can do
// (caps), and who owns a part (requireOwner). Every test file goes through lib.mjs, which reads this module; a
// test never spawns a Rust binary itself.
//
//   TERMPOCKET_TEST_ENGINE      = rust (or unset)      "node" is gone (m67 WP7 Phase C); anything else throws
//   TERMPOCKET_TEST_ENGINE_BIN  = tp-door(.exe) | TermPocket(.exe)      (missing: lib.mjs SKIP reports it)
//   TERMPOCKET_TEST_ENGINE_ARGS = JSON array; default ["--serve"]; release host ["engine","--managed","--test"]
//   TERMPOCKET_TEST_PTYD_BIN    = termpocket-ptyd
//   TERMPOCKET_TEST_REQUIRE     = 1      a missing binary, relay node_modules, git, or any self-skip FAILS
//   TERMPOCKET_TEST_OWNERS_FILE = a file requireOwner() appends "<file>\t<part>\t<owner>" to (parity.mjs reads it)
//
// One target since the deletion PR (m67 WP7 Phase C; M6 ran stacks "svc" and "door", M7 targets "node" and
// "rust"): ONE process, `ENGINE_BIN ENGINE_ARGS [--test] --home <home> --data <data> [--sync-key-file f]
// [--ptyd <bin>] --helper-dir crates/tp-door/helper --demo-dir agent/demo --web-root web [knobs…]` (§2.7,
// review RC11): tp-door --serve (tp-services, ptyd and the front door in-process), or the release host's
// `TermPocket engine --managed --test` (the release-binary gate: no test-knobs, RELEASE_BINARY). The front
// door owns every part (relay, helper) and honours the knobs (tp-door built with test-knobs). STACK_KIND stays
// "door" for the tests that read it (82, 86, 88; the rename is M7.1 work).

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const env = process.env;

if (env.TERMPOCKET_TEST_ENGINE === 'node') {
  throw new Error('TERMPOCKET_TEST_ENGINE=node: the node target is gone (m67 WP7 Phase C); unset it or use rust');
}
if (env.TERMPOCKET_TEST_ENGINE && env.TERMPOCKET_TEST_ENGINE !== 'rust') {
  throw new Error(`TERMPOCKET_TEST_ENGINE must be rust (or unset), not ${env.TERMPOCKET_TEST_ENGINE}`);
}

/** Always "rust": the front door is tp-door --serve or TermPocket engine (one process). */
export const ENGINE_KIND = 'rust';
/** The front door binary; '' when unset (lib.mjs SKIP / skipUnlessRequired report it, never a throw here). */
export const ENGINE_BIN = env.TERMPOCKET_TEST_ENGINE_BIN || '';
/** Every skip fails (CI sets this): a missing binary must never look like a green run. */
export const REQUIRE = env.TERMPOCKET_TEST_REQUIRE === '1';
/** The stack kind the tests read: always "door" (the front door runs every part in one process). */
export const STACK_KIND = 'door';

/** The engine arguments: default ["--serve"] (tp-door); release host ["engine","--managed","--test"]. */
export const ENGINE_ARGS = (() => {
  if (!env.TERMPOCKET_TEST_ENGINE_ARGS) return ['--serve'];
  const a = JSON.parse(env.TERMPOCKET_TEST_ENGINE_ARGS);
  if (!Array.isArray(a) || !a.every((x) => typeof x === 'string')) throw new Error('TERMPOCKET_TEST_ENGINE_ARGS must be a JSON array of strings');
  return a;
})();

/**
 * The release-binary gate (§12.2): the shipping `TermPocket engine --managed --test`, built without the cargo
 * feature test-knobs. It still reads `--test` (stdin `test.clock` is refused without the feature) but no knob.
 */
export const RELEASE_BINARY = ENGINE_ARGS[0] === 'engine';

const REPO = path.resolve(HERE, '..', '..', '..');
/** The folders every front door is given. */
export const DIRS = {
  helper: path.join(REPO, 'crates', 'tp-door', 'helper'),
  demo: path.join(REPO, 'agent', 'demo'),
  web: path.join(REPO, 'web'),
};

/**
 * The front door's command line (§2.7, RC11): `ENGINE_ARGS [--test] --home --data [--sync-key-file] [--ptyd]
 * --helper-dir --demo-dir --web-root [knobs…] [--test-extra-root]`. `--test` is added unless ENGINE_ARGS has it
 * (CI builds tp-door with test-knobs). Knobs on the release binary are a harness error: a test that needs one
 * calls requireCap(t, 'knobs', key) first (listed under node-only.json "release-binary").
 */
export function rustArgs({ home, data, syncKeyFile = null, ptyd = null, knobs = [], extraRoot = null, webRoot = DIRS.web }) {
  const a = [...ENGINE_ARGS];
  if (!a.includes('--test')) a.push('--test');
  a.push('--home', home, '--data', data);
  if (syncKeyFile) a.push('--sync-key-file', syncKeyFile);
  if (ptyd) a.push('--ptyd', ptyd);
  a.push('--helper-dir', DIRS.helper, '--demo-dir', DIRS.demo, '--web-root', webRoot);
  if (RELEASE_BINARY && (knobs.length || extraRoot)) {
    throw new Error(`the release binary has no test knobs (${[...knobs, ...(extraRoot ? ['--test-extra-root'] : [])].join(' ')}): call requireCap(t, 'knobs', key) first`);
  }
  a.push(...knobs);
  if (extraRoot) a.push('--test-extra-root', extraRoot);
  return a;
}

/** The part names the front door owns (PROTOCOL.md §10.14, §7): relay (M6a), helper (M6b). */
export const PARTS = ['relay', 'helper'];

/**
 * What this front door can do. knobs: it honours the --test knobs and stdin test.clock (§11.6; tp-door built
 * with test-knobs; not the release binary). (svcPipe, separateSvcProcess and nodeEngine left with the node
 * target, m67 WP7 Phase C.)
 */
export const ENGINE = {
  kind: ENGINE_KIND,
  stack: STACK_KIND,
  releaseBinary: RELEASE_BINARY,
  caps: {
    knobs: !RELEASE_BINARY,
  },
};

/** node-only.json: {"release-binary": {"file::test name": "reason", …}} (knob tests the release binary skips). */
export const NODE_ONLY = JSON.parse(fs.readFileSync(path.join(HERE, 'node-only.json'), 'utf8'));

/** Is `key` ("file::test name") listed in `table` (exactly, or by its file's "file::*")? */
function listedIn(table, key) {
  if (!key || !table || typeof table !== 'object') return false;
  const file = key.split('::')[0];
  return typeof table[key] === 'string' || typeof table[`${file}::*`] === 'string';
}

/**
 * A self-skip of a test (`t` from node:test): under REQUIRE=1 it FAILS, unless node-only.json lists
 * `key` ("file::test name", or "file::*") at its top level; a missing `knobs` capability on the release binary
 * may skip only when node-only.json["release-binary"] lists the key. Returns true when the caller must stop.
 */
export function skipOrFail(t, reason, key = null, cap = null) {
  const allowed = listedIn(NODE_ONLY, key) || (cap === 'knobs' && RELEASE_BINARY && listedIn(NODE_ONLY['release-binary'], key));
  if (REQUIRE && !allowed) assert.fail(`not run (TERMPOCKET_TEST_REQUIRE=1): ${reason}${key ? ` [${key}]` : ''}`);
  t.skip(reason);
  return true;
}

/**
 * The test needs capability `cap` (ENGINE.caps). Skips only when node-only.json lists `key`
 * ("<file>::<test name>" or "<file>::*"; for `knobs` on the release binary: its "release-binary" table);
 * any other missing capability fails under REQUIRE=1. Returns true when skipped.
 */
export function requireCap(t, cap, key) {
  assert.ok(cap in ENGINE.caps, `unknown capability ${cap}`);
  if (ENGINE.caps[cap]) return false;
  return skipOrFail(t, `this target has no ${cap}`, key, cap);
}

/**
 * node:test's `test` for a describe whose stack needs a front-door knob (it starts the stack with `knobs`, and
 * the later tests use that stack): on the release binary every test skips through
 * requireCap(t, 'knobs', "<file>::<name>"), which node-only.json "release-binary" must list; elsewhere it runs.
 */
export function knobTest(file, test) {
  return (name, opts, fn) => {
    if (typeof opts === 'function') [opts, fn] = [{}, opts];
    return test(name, opts, async (t) => {
      if (requireCap(t, 'knobs', `${file}::${name}`)) return;
      return fn(t);
    });
  };
}

/**
 * Who runs `part`: always "door", the front door (one process owns everything; config.json nodeFallback has
 * no effect since M7). `stack` is accepted for the callers' sake.
 */
export function expectedOwner(_stack, _part) {
  return 'door';
}

/**
 * Ownership is asserted, not assumed (§11.3, review RC8). `owner` must be "door" (the front door). For `relay`:
 * (a) the stack wrote at least one `relay` line, every one from the front door process (`src` "engine": the
 * one process of the stack), (b) the relay's control sockets were not offered permessage-deflate (Node's `ws`
 * always offers it on `/agent`, the Rust client never does) — `opts.agentHeaders`: the headers of every
 * `/agent` upgrade the stand-in relay saw (skip (b) when the test uses the real relay). For `helper` there is
 * no other process to compare. Every call is recorded in TERMPOCKET_TEST_OWNERS_FILE (parity.mjs).
 */
export function requireOwner(stack, part, owner, { agentHeaders = null, file = null } = {}) {
  assert.ok(PARTS.includes(part), `unknown part ${part}`);
  assert.equal(owner, expectedOwner(stack, part), `${part} belongs to the front door ("door"), not ${owner}`);
  if (part === 'relay') {
    const lines = stack.allLines.filter((l) => l.t === 'relay');
    assert.ok(lines.length > 0, 'no relay line at all');
    for (const l of lines) assert.equal(l.src, 'engine', `a relay line from ${l.src}: ${JSON.stringify(l)}`);
    if (Array.isArray(agentHeaders)) {
      assert.ok(agentHeaders.length > 0, 'the relay saw no control socket');
      for (const h of agentHeaders) {
        const ext = h['sec-websocket-extensions'];
        assert.equal(ext, undefined, `the relay client offered extensions (${ext}): not the front door's client`);
      }
    }
  }
  const out = env.TERMPOCKET_TEST_OWNERS_FILE;
  if (out) {
    const who = file ?? path.basename(process.argv[1] || 'unknown');
    fs.appendFileSync(out, `${who}\t${part}\t${owner}\n`);
  }
}
