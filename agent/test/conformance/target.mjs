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
// "door": the door runs them, PROTOCOL.md §10.19). The rust engine (tp-door --serve) arrives with M7 (WP7).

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
/** The kind of this run's services binary (TERMPOCKET_TEST_SVC_BIN). */
export const STACK_KIND = stackKindOf(SVC_BIN_ENV);
/** 95-handover runs both binaries on one home: tp-svc and tp-door (CI sets both in every cell). */
export const HANDOVER_BINS = { svc: env.TERMPOCKET_TEST_HANDOVER_SVC_BIN || '', door: env.TERMPOCKET_TEST_HANDOVER_DOOR_BIN || '' };

if (env.TERMPOCKET_TEST_ENGINE && !['node', 'rust'].includes(env.TERMPOCKET_TEST_ENGINE)) {
  throw new Error(`TERMPOCKET_TEST_ENGINE must be node or rust, not ${env.TERMPOCKET_TEST_ENGINE}`);
}
if (ENGINE_KIND === 'rust' && !ENGINE_BIN) throw new Error('TERMPOCKET_TEST_ENGINE=rust needs TERMPOCKET_TEST_ENGINE_BIN (never falls back to Node)');
if (ENGINE_KIND === 'rust') throw new Error('TERMPOCKET_TEST_ENGINE=rust is the M7 target (tp-door --serve); this tree is M6');

/** The engine arguments of the rust target (M7). */
export const ENGINE_ARGS = (() => {
  if (!env.TERMPOCKET_TEST_ENGINE_ARGS) return ['--serve'];
  const a = JSON.parse(env.TERMPOCKET_TEST_ENGINE_ARGS);
  if (!Array.isArray(a) || !a.every((x) => typeof x === 'string')) throw new Error('TERMPOCKET_TEST_ENGINE_ARGS must be a JSON array of strings');
  return a;
})();

/** The door part names (PROTOCOL.md §10.19): relay (M6a), helper (M6b). */
export const PARTS = ['relay', 'helper'];

/**
 * What this target can do. svcPipe: there is a services pipe a test can talk to (00-pipe); separateSvcProcess:
 * tp-svc / the door runs in its own process (kill it alone); nodeEngine: the engine is agent/src/index.js;
 * knobs: the binaries honour the --test knobs (§11.6; always on in the M6 matrix: tp-door is built with
 * test-knobs, tp-svc ignores them).
 */
export const ENGINE = {
  kind: ENGINE_KIND,
  stack: STACK_KIND,
  caps: { svcPipe: true, separateSvcProcess: true, nodeEngine: ENGINE_KIND === 'node', knobs: true },
};

/**
 * The services binary's arguments: tp-svc keeps its M5 form (`--config`); tp-door (Proxy mode) takes the same
 * flag names as `TermPocket engine` (§2.7, review RC11). `opts`: {home, data, pipe, syncKeyFile, ptyd,
 * nodeFallback ([node, ptyhost.js]: the Node fallback terminal host, M5), knobs (tp-door only: ["--test-relay-retry-ms", "200", …]),
 * extraRoot (tp-door only: a PEM file the relay client trusts, the TLS test relay)}.
 */
export function svcArgs({ home, data, pipe, syncKeyFile = null, ptyd = null, nodeFallback = null, knobs = [], extraRoot = null }, kind = STACK_KIND) {
  if (kind === 'svc') {
    const a = ['--config', home, '--data', data, '--pipe', pipe];
    if (syncKeyFile) a.push('--sync-key-file', syncKeyFile);
    if (ptyd) a.push('--ptyd', ptyd);
    if (nodeFallback) a.push('--node-fallback', ...nodeFallback);
    return a;
  }
  const a = ['--home', home, '--data', data, '--pipe', pipe];
  if (syncKeyFile) a.push('--sync-key-file', syncKeyFile);
  if (ptyd) a.push('--ptyd', ptyd);
  if (nodeFallback) a.push('--node-fallback', ...nodeFallback);
  a.push('--helper-dir', path.resolve(HERE, '..', '..', 'src'), '--demo-dir', path.resolve(HERE, '..', '..', 'demo'));
  if (knobs.length || extraRoot) a.push('--test', ...knobs);
  if (extraRoot) a.push('--test-extra-root', extraRoot);
  return a;
}

/** node-only.json: {"file::test name": "reason", "release-binary": {…}} (architecture, not behaviour). */
export const NODE_ONLY = JSON.parse(fs.readFileSync(path.join(HERE, 'node-only.json'), 'utf8'));

/**
 * A self-skip of a test (`t` from node:test): under REQUIRE=1 it FAILS, unless node-only.json lists
 * `key` ("file::test name") for this target. Returns true when the caller must stop (skipped).
 */
export function skipOrFail(t, reason, key = null) {
  if (REQUIRE && !(key && typeof NODE_ONLY[key] === 'string')) assert.fail(`not run (TERMPOCKET_TEST_REQUIRE=1): ${reason}`);
  t.skip(reason);
  return true;
}

/**
 * The test needs capability `cap` (ENGINE.caps). Skips only when node-only.json lists `key`
 * ("<file>::<test name>"); any other missing capability fails under REQUIRE=1. Returns true when skipped.
 */
export function requireCap(t, cap, key) {
  if (ENGINE.caps[cap]) return false;
  return skipOrFail(t, `this target has no ${cap}`, key);
}

/** Who runs `part` on this stack: "door" (tp-door with the part delegated) or "engine" (Node). */
export function expectedOwner(stack, part) {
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
  const src = owner === 'door' ? 'svc' : 'engine';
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
  } else {
    const other = owner === 'door' ? stack.engineLog : stack.svcLog;
    assert.ok(!/\[(dryrun|winhelper)\]/.test(other), `[dryrun]/[winhelper] lines in the ${owner === 'door' ? 'engine' : 'svc'} process`);
  }
  const out = env.TERMPOCKET_TEST_OWNERS_FILE;
  if (out) {
    const who = file ?? path.basename(process.argv[1] || 'unknown');
    fs.appendFileSync(out, `${who}\t${part}\t${owner}\n`);
  }
}
