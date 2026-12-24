// The harness switch of the conformance suite (m67-spec §11.3): which engine and which services binary a stack
// runs, what the target can do (caps), and who owns a part (requireOwner). Every test file goes through
// lib.mjs, which reads this module; a test never spawns agent/src/index.js or a Rust binary itself.
//
//   TERMPOCKET_TEST_ENGINE      = node (default) | rust      "rust" without ENGINE_BIN fails; never falls back
//   TERMPOCKET_TEST_ENGINE_BIN  = tp-door(.exe) | TermPocket(.exe)                     (rust, M7)
//   TERMPOCKET_TEST_ENGINE_ARGS = JSON array; default ["--serve"]; release host ["engine","--managed","--test"]
//   TERMPOCKET_TEST_SVC_BIN     = tp-svc (stack "svc") | tp-door (stack "door")        (node engine only)
//   TERMPOCKET_TEST_PTYD_BIN    = termpocket-ptyd                                       (both, M5)
//   TERMPOCKET_TEST_REQUIRE     = 1      a missing binary, relay node_modules, git, or any self-skip FAILS
//   TERMPOCKET_TEST_OWNERS_FILE = a file requireOwner() appends "<file>\t<part>\t<owner>" to (parity.mjs reads it)
//
// M6 (this file's first form): the engine is always Node (agent/src/index.js --managed); the services binary is
// tp-svc (stack "svc": Node owns the relay and the Upload/Get transport) or tp-door in its Proxy mode (stack
// "door": the door runs them, PROTOCOL.md §10.19).
//
// M7 (WP7): two targets. "node" = Node (`index.js --managed --test` + the front-door knobs) behind the services
// binary, as M6 ships; "rust" = ONE process, `ENGINE_BIN ENGINE_ARGS [--test] --home <home> --data <data>
// [--sync-key-file f] [--ptyd <bin>] --helper-dir agent/src --demo-dir agent/demo --web-root web [knobs…]`
// (§2.7, review RC11): tp-door --serve (tp-services, ptyd and the door in-process), or the release host's
// `TermPocket engine --managed --test` (the release-binary gate: no test-knobs, RELEASE_BINARY). The rust stack
// behaves like the door stack (STACK_KIND "door": the door owns relay and helper, knobs are honoured) but has no
// separate services process and no services pipe (caps).

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const env = process.env;

/** "node" (agent/src/index.js) or "rust" (M7: tp-door --serve / TermPocket engine). */
export const ENGINE_KIND = env.TERMPOCKET_TEST_ENGINE === 'rust' ? 'rust' : 'node';
export const ENGINE_BIN = env.TERMPOCKET_TEST_ENGINE_BIN || '';
/** Every skip fails (CI sets this): a missing binary must never look like a green run. */
export const REQUIRE = env.TERMPOCKET_TEST_REQUIRE === '1';
const SVC_BIN_ENV = env.TERMPOCKET_TEST_SVC_BIN || '';
/** "door" for a tp-door binary (its Proxy mode, M6), else "svc" (tp-svc). */
export const stackKindOf = (bin) => (/(^|[\\/])tp-door(\.exe)?$/i.test(String(bin || '')) ? 'door' : 'svc');
/**
 * The kind of this run's stack: the services binary's (TERMPOCKET_TEST_SVC_BIN) on the node target; "door" on
 * the rust target (the door runs everything in one process: the door-stack timings and owners apply).
 */
export const STACK_KIND = ENGINE_KIND === 'rust' ? 'door' : stackKindOf(SVC_BIN_ENV);
/** 95-handover runs both binaries on one home: tp-svc and tp-door (CI sets both in every cell). */
export const HANDOVER_BINS = { svc: env.TERMPOCKET_TEST_HANDOVER_SVC_BIN || '', door: env.TERMPOCKET_TEST_HANDOVER_DOOR_BIN || '' };

if (env.TERMPOCKET_TEST_ENGINE && !['node', 'rust'].includes(env.TERMPOCKET_TEST_ENGINE)) {
  throw new Error(`TERMPOCKET_TEST_ENGINE must be node or rust, not ${env.TERMPOCKET_TEST_ENGINE}`);
}
if (ENGINE_KIND === 'rust' && !ENGINE_BIN) throw new Error('TERMPOCKET_TEST_ENGINE=rust needs TERMPOCKET_TEST_ENGINE_BIN (never falls back to Node)');

/** The engine arguments of the rust target: default ["--serve"] (tp-door); release host ["engine","--managed","--test"]. */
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
export const RELEASE_BINARY = ENGINE_KIND === 'rust' && ENGINE_ARGS[0] === 'engine';

const REPO = path.resolve(HERE, '..', '..', '..');
/** The folders every front door is given (the same on both targets). */
export const DIRS = {
  helper: path.join(REPO, 'agent', 'src'),
  demo: path.join(REPO, 'agent', 'demo'),
  web: path.join(REPO, 'web'),
};

/**
 * Knobs of the FRONT door (§11.6), each with one value. On the node target they go to Node (index.js --test);
 * every other knob (relay/sync retry, --fake-helper, the helper start delay) goes to the services binary (tp-door
 * Proxy mode). On the rust target all of them go to the one process.
 */
export const FRONT_KNOBS = new Set(['--test-auth-timeout-ms', '--test-rate-limit', '--test-web-root', '--test-vsc-call-timeout-ms', '--test-pair-approval-ms']);

/** Split a knob list into {front, back} (see FRONT_KNOBS). */
export function splitKnobs(knobs = []) {
  const front = [];
  const back = [];
  for (let i = 0; i < knobs.length; i++) {
    if (FRONT_KNOBS.has(knobs[i])) {
      if (i + 1 >= knobs.length) throw new Error(`knob ${knobs[i]} needs a value`);
      front.push(knobs[i], knobs[i + 1]);
      i++;
    } else back.push(knobs[i]);
  }
  return { front, back };
}

/**
 * The rust target's command line (§2.7, RC11): `ENGINE_ARGS [--test] --home --data [--sync-key-file] [--ptyd]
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

/** The node target's engine argv after `node`: `index.js --managed --test [front knobs…]`. */
export function nodeEngineArgs(agentFile, frontKnobs = []) {
  return [agentFile, '--managed', '--test', ...frontKnobs];
}

/** The door part names (PROTOCOL.md §10.19): relay (M6a), helper (M6b). */
export const PARTS = ['relay', 'helper'];

/**
 * What this target can do. svcPipe: there is a services pipe a test can talk to (00-pipe); separateSvcProcess:
 * tp-svc / the door runs in its own process (kill it alone); nodeEngine: the engine is agent/src/index.js;
 * knobs: the binaries honour the --test knobs and stdin test.clock (§11.6; Node always, tp-door built with
 * test-knobs; not the release binary).
 */
export const ENGINE = {
  kind: ENGINE_KIND,
  stack: STACK_KIND,
  releaseBinary: RELEASE_BINARY,
  caps: {
    svcPipe: ENGINE_KIND === 'node',
    separateSvcProcess: ENGINE_KIND === 'node',
    nodeEngine: ENGINE_KIND === 'node',
    knobs: !RELEASE_BINARY,
  },
};

/**
 * The services binary's arguments: tp-svc keeps its M5 form (`--config`); tp-door (Proxy mode) takes the same
 * flag names as `TermPocket engine` (§2.7, review RC11). `opts`: {home, data, pipe, syncKeyFile, ptyd, knobs
 * (tp-door only: ["--test-relay-retry-ms", "200", …], "--fake-helper", …), extraRoot (tp-door only: a PEM file
 * the relay client trusts, the TLS test relay)}. M6b: the Node fallback terminal host is gone (m5 D3), so no
 * `--node-fallback`; the door gets `--helper-dir agent/src` (winhelper.ps1/.cs) and `--demo-dir agent/demo`.
 */
export function svcArgs({ home, data, pipe, syncKeyFile = null, ptyd = null, knobs = [], extraRoot = null }, kind = STACK_KIND) {
  if (kind === 'svc') {
    const a = ['--config', home, '--data', data, '--pipe', pipe];
    if (syncKeyFile) a.push('--sync-key-file', syncKeyFile);
    if (ptyd) a.push('--ptyd', ptyd);
    return a;
  }
  const a = ['--home', home, '--data', data, '--pipe', pipe];
  if (syncKeyFile) a.push('--sync-key-file', syncKeyFile);
  if (ptyd) a.push('--ptyd', ptyd);
  a.push('--helper-dir', path.resolve(HERE, '..', '..', 'src'), '--demo-dir', path.resolve(HERE, '..', '..', 'demo'));
  if (knobs.length || extraRoot) a.push('--test', ...knobs);
  if (extraRoot) a.push('--test-extra-root', extraRoot);
  return a;
}

/** node-only.json: {"file::test name": "reason", "release-binary": {…}} (architecture, not behaviour). */
export const NODE_ONLY = JSON.parse(fs.readFileSync(path.join(HERE, 'node-only.json'), 'utf8'));

/** Is `key` ("file::test name") listed in `table` (exactly, or by its file's "file::*")? */
function listedIn(table, key) {
  if (!key || !table || typeof table !== 'object') return false;
  const file = key.split('::')[0];
  return typeof table[key] === 'string' || typeof table[`${file}::*`] === 'string';
}

/**
 * A self-skip of a test (`t` from node:test): under REQUIRE=1 it FAILS, unless node-only.json lists
 * `key` ("file::test name", or "file::*") for this target; a missing `knobs` capability on the release binary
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

/** Who runs `part` on this stack: "door" (tp-door with the part delegated, or the rust front door) or "engine" (Node). */
export function expectedOwner(stack, part) {
  // The rust target: one process owns everything; config.json nodeFallback is ignored from M7.
  if (stack?.single ?? ENGINE_KIND === 'rust') return 'door';
  if ((stack?.kind ?? STACK_KIND) !== 'door') return 'engine';
  const fallback = Array.isArray(stack?.nodeFallback) ? stack.nodeFallback : [];
  return fallback.includes(part) ? 'engine' : 'door';
}

/**
 * Ownership is asserted, not assumed (§11.3, review RC8). `owner`: "door" | "engine". For `relay`:
 * (a) every `relay` line of the stack came from that process (`src` "svc" for the door, "engine" for Node),
 * (b) the relay's control sockets were (not) offered permessage-deflate (Node's `ws` always offers it on
 * `/agent`, the Rust client never does) — `opts.agentHeaders`: the headers of every `/agent` upgrade the
 * stand-in relay saw (skip (b) when the test uses the real relay). For `helper` (M6b): `[dryrun]` and
 * `[winhelper]` lines only in that process's stderr.
 */
export function requireOwner(stack, part, owner, { agentHeaders = null, file = null } = {}) {
  assert.ok(PARTS.includes(part), `unknown part ${part}`);
  assert.ok(owner === 'door' || owner === 'engine', `owner must be door or engine, not ${owner}`);
  assert.equal(owner, expectedOwner(stack, part), `on the ${stack?.kind ?? STACK_KIND} stack ${part} belongs to ${expectedOwner(stack, part)}`);
  // The rust target is one process: its lines are tagged "engine", and there is no other process to compare.
  const single = stack?.single === true;
  const src = single || owner !== 'door' ? 'engine' : 'svc';
  if (part === 'relay') {
    const lines = stack.allLines.filter((l) => l.t === 'relay');
    assert.ok(lines.length > 0, 'no relay line at all');
    for (const l of lines) assert.equal(l.src, src, `a relay line from ${l.src}: ${JSON.stringify(l)}`);
    if (Array.isArray(agentHeaders)) {
      assert.ok(agentHeaders.length > 0, 'the relay saw no control socket');
      for (const h of agentHeaders) {
        const ext = h['sec-websocket-extensions'];
        if (owner === 'door') assert.equal(ext, undefined, `the door's relay client offered extensions (${ext}): Node ran the relay`);
        else assert.match(String(ext ?? ''), /permessage-deflate/, 'the control socket did not come from Node');
      }
    }
  } else if (!single) {
    const other = owner === 'door' ? stack.engineLog : stack.svcLog;
    assert.ok(!/\[(dryrun|winhelper)\]/.test(other), `[dryrun]/[winhelper] lines in the ${owner === 'door' ? 'engine' : 'svc'} process`);
  }
  const out = env.TERMPOCKET_TEST_OWNERS_FILE;
  if (out) {
    const who = file ?? path.basename(process.argv[1] || 'unknown');
    fs.appendFileSync(out, `${who}\t${part}\t${owner}\n`);
  }
}
