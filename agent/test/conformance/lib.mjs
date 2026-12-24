// Conformance-suite harness: the real stack the desktop app runs, minus the webview.
//
//   test ──/ws──► engine (node agent/src/index.js --managed) ──services pipe──► tp-svc (crates/tp-services)
//
// Everything is skipped unless TERMPOCKET_TEST_SVC_BIN points at a built `tp-svc` binary
// (cargo build -p tp-services --bin tp-svc). Terminals (M5) live in termpocket-ptyd, which tp-svc launches when
// TERMPOCKET_TEST_PTYD_BIN points at a built binary (cargo build -p termpocket-ptyd), as a plain child
// (TERMPOCKET_PTYD_SPAWN=child). The Node fallback host (agent/test/legacy/ptyhost.js since M6b) is no longer
// a stack option: 71/72 start it directly (ptylib.mjs) as the v1 reference.
// Every stack gets its own temp config and data folders (so its own ptyd, info files, sessions and pipes),
// port 0 and a unique services pipe, and close() shuts down every terminal host it started, so the user's
// real install (port 8765, %APPDATA%\TermPocket, %LOCALAPPDATA%\TermPocketData, its terminal host) is never
// touched.
//
// Desktop app M6 (m67-spec §11.3, target.mjs): TERMPOCKET_TEST_SVC_BIN may also be tp-door (the "door" stack:
// the door runs the relay client and the Upload/Get transport in-process with tp-services, Node delegates them;
// M6b: also the windows helper with sys.* proc.* power clip.* screen.* input.*).
// Safety (M6b): every process of a stack runs with TERMPOCKET_DRYRUN_INPUT=1, so neither Node nor the door
// ever injects input, runs a power action, kills a process or opens a target on the runner.
// Observation is target-neutral: `stack.lines` / `stack.allLines` merge the JSON stdout lines of every process
// of the stack and `stack.log` their stderr; each line carries a non-enumerable `src` ("engine" | "svc").

import { spawn, execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { WebSocket } from 'ws';

import { generateMachineId, generateToken } from '../../src/config.js';
import { shutdownPtyHost, readHostInfo } from '../legacy/ptyhostClient.js';
import { hostProof, clientProof } from '../legacy/ptyhost.js';
import { REQUIRE, STACK_KIND, stackKindOf, svcArgs } from './target.mjs';

export { ENGINE, HANDOVER_BINS, REQUIRE, STACK_KIND, expectedOwner, requireCap, requireOwner, skipOrFail } from './target.mjs';

/**
 * A file-level skip reason, or false. Under TERMPOCKET_TEST_REQUIRE=1 a reason throws instead (CI: a missing
 * binary or relay/node_modules must never look like a green run).
 */
export function skipUnlessRequired(reason) {
  if (!reason) return false;
  if (REQUIRE) throw new Error(`not run (TERMPOCKET_TEST_REQUIRE=1): ${reason}`);
  return reason;
}

export const SVC_BIN = process.env.TERMPOCKET_TEST_SVC_BIN || '';
/** The services process's name in messages: tp-svc, or tp-door on the door stack. */
export const SVC_LABEL = STACK_KIND === 'door' ? 'tp-door' : 'tp-svc';
/** `{skip}` option for every conformance test file. */
export const SKIP = skipUnlessRequired(SVC_BIN ? false : 'set TERMPOCKET_TEST_SVC_BIN to the tp-svc binary (cargo build -p tp-services --bin tp-svc) or tp-door');
/** termpocket-ptyd (M5): the terminal host tp-svc launches for the stack (`--ptyd`). */
export const PTYD_BIN = process.env.TERMPOCKET_TEST_PTYD_BIN || '';
/** `{skip}` option for tests that need ptyd (and tp-svc). */
export const SKIP_PTYD = SKIP || (PTYD_BIN ? false : 'set TERMPOCKET_TEST_PTYD_BIN to the termpocket-ptyd binary (cargo build -p termpocket-ptyd)');

export const AGENT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', 'src', 'index.js');
/** The relay (relay/server.js) the two-PC tests start; it needs its own node_modules (npm ci in relay/). */
export const RELAY_SERVER = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..', 'relay', 'server.js');
export const RELAY_AVAILABLE = fs.existsSync(path.join(path.dirname(RELAY_SERVER), 'node_modules', 'ws'));
export const MACHINE_ID = '01CONFORMANCE000000000000A';
export const SVC_FEATURES = ['fs', 'git', 'workspace', 'state', 'buffer', 'sync', 'syncAuto', 'gitClone'];
/** What the door offers the engine (ready.door: M6a "relay", M6b "helper"), before config.json nodeFallback. */
export const DOOR_PARTS = ['relay', 'helper'];
export const IS_WIN = process.platform === 'win32';
/** Case-insensitive file systems (Windows, and macOS by default). */
export const CASE_INSENSITIVE = IS_WIN || process.platform === 'darwin';
/** The temp folder with 8.3 names expanded (Windows runners) and /var → /private/var (macOS). */
export const REAL_TMP = fs.realpathSync.native(os.tmpdir());

export const delay = (ms) => new Promise((r) => setTimeout(r, ms));
export const sha256hex = (data) => crypto.createHash('sha256').update(data).digest('hex');

export async function waitFor(fn, timeoutMs = 10_000, what = 'condition') {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out after ${timeoutMs} ms waiting for ${what}`);
    await delay(25);
  }
}

/** Compare two absolute paths the way clients do (case-insensitive on Windows and macOS, either separator on Windows). */
export function samePath(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string') return false;
  const norm = (p) => {
    let s = IS_WIN ? p.replace(/\//g, '\\') : p;
    while (s.length > 1 && /[\\/]$/.test(s) && !/^[A-Za-z]:\\$/.test(s)) s = s.slice(0, -1);
    return CASE_INSENSITIVE ? s.toLowerCase() : s;
  };
  return norm(a) === norm(b);
}

let seq = 0;
const uniq = () => `${process.pid}-${++seq}-${crypto.randomBytes(3).toString('hex')}`;

/** A services pipe name of our own (never the app's `termpocket-svc-<h>`). */
export function testPipeName() {
  return IS_WIN ? `\\\\.\\pipe\\termpocket-svc-test-${uniq()}` : path.join(os.tmpdir(), `tp-svc-test-${uniq()}.sock`);
}


// ------------------------------------------------------------------------------------------------
// Workspace ids and git (the same rules as crates/tp-services, PROTOCOL.md §10.7)
// ------------------------------------------------------------------------------------------------

/** The root key: real path, no trailing separator (except a bare drive / `/`), lowercased on Windows. */
export function rootKey(p) {
  let k = fs.realpathSync.native(p);
  while (k.length > 1 && /[\\/]$/.test(k) && !/^[A-Za-z]:\\$/.test(k)) k = k.slice(0, -1);
  return IS_WIN ? k.toLowerCase() : k;
}

/** ws = first 16 hex of sha256(machineId + "\n" + sorted unique root keys joined by "\n"). */
export function wsId(machineId, roots) {
  const keys = [...new Set(roots.map(rootKey))].sort((a, b) => Buffer.compare(Buffer.from(a), Buffer.from(b)));
  return sha256hex(`${machineId}\n${keys.join('\n')}`).slice(0, 16);
}

export function gitAvailable() {
  try {
    execFileSync('git', ['--version'], { stdio: 'ignore', windowsHide: true });
    return true;
  } catch {
    return false;
  }
}

/**
 * Git settings of the stack (also given to tp-svc): no system config (Windows runners set
 * core.autocrlf=true there), a temp global config with an identity, `main`, no CRLF conversion.
 */
export function makeGitEnv(dir) {
  const file = path.join(dir, 'gitconfig');
  fs.writeFileSync(file, '[user]\n\tname = TermPocket Conformance\n\temail = conformance@example.com\n[init]\n\tdefaultBranch = main\n[core]\n\tautocrlf = false\n[commit]\n\tgpgsign = false\n');
  return { GIT_CONFIG_NOSYSTEM: '1', GIT_CONFIG_GLOBAL: file, GIT_TERMINAL_PROMPT: '0' };
}

/** Run git in `cwd` with the stack's git env; returns trimmed stdout. */
export function git(cwd, env, ...args) {
  return execFileSync('git', args, { cwd, env: { ...process.env, ...env }, encoding: 'utf8', windowsHide: true, stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

/** `git init` in `dir` (created if needed). */
export function makeRepo(dir, env) {
  fs.mkdirSync(dir, { recursive: true });
  git(dir, env, 'init', '-q');
  return dir;
}

/**
 * A bare "remote" with one commit on `main` and clones of it (same root commit, so the same Upload/Get root tag;
 * a local remote URL gives no remote tag). `<baseDir>/<name>.git` is the bare repository; the clones go to
 * `into` (default `<baseDir>/<name>-a` and `-b`; their parent folders are created) and track origin/main.
 * `files` maps '/'-separated relative paths to contents (string or Buffer) for the first commit.
 * → {bare, dirs, a, b, head} (head = the commit's oid).
 */
export function makeClones(baseDir, env, { name = 'repo', into = null, files = { 'README.md': '# test\n' }, message = 'Initial commit' } = {}) {
  fs.mkdirSync(baseDir, { recursive: true });
  const bare = path.join(baseDir, `${name}.git`);
  git(baseDir, env, 'init', '-q', '--bare', bare);
  git(baseDir, env, '--git-dir', bare, 'symbolic-ref', 'HEAD', 'refs/heads/main');
  const seed = makeRepo(path.join(baseDir, `${name}-seed`), env);
  git(seed, env, 'symbolic-ref', 'HEAD', 'refs/heads/main');
  for (const [rel, content] of Object.entries(files)) {
    const file = path.join(seed, ...rel.split('/'));
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, content);
  }
  git(seed, env, 'add', '-A');
  git(seed, env, 'commit', '-q', '-m', message);
  git(seed, env, 'push', '-q', bare, 'HEAD:refs/heads/main');
  const head = git(seed, env, 'rev-parse', 'HEAD');
  fs.rmSync(seed, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 });
  const dirs = into ?? [path.join(baseDir, `${name}-a`), path.join(baseDir, `${name}-b`)];
  for (const d of dirs) {
    fs.mkdirSync(path.dirname(d), { recursive: true });
    git(path.dirname(d), env, 'clone', '-q', bare, d);
  }
  return { bare, dirs, a: dirs[0], b: dirs[1], head };
}

// ------------------------------------------------------------------------------------------------
// Processes
// ------------------------------------------------------------------------------------------------

/** The inherited environment minus every TERMPOCKET_ / VSCONTROL_ setting. */
function cleanEnv() {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) if (!/^(TERMPOCKET|VSCONTROL)_/i.test(k)) env[k] = v;
  return env;
}

/** Like managed.test.mjs: a temp home, port 0, loopback, dry-run input (the engine has no terminals itself). */
function agentEnv(home, extra = {}) {
  return {
    ...cleanEnv(),
    TERMPOCKET_HOME: home,
    TERMPOCKET_PORT: '0',
    TERMPOCKET_HOST: '127.0.0.1',
    TERMPOCKET_DRYRUN_INPUT: '1',
    ...extra,
  };
}

/**
 * Spawn a child with JSON-lines stdout; `next(pred)` resolves with the first parsed line matching. `tap`:
 * {onLine(obj), onErr(text)} see every parsed line and stderr chunk as they arrive (the stack's merged view).
 */
function startChild(file, args, env, label, tap = null) {
  const child = spawn(file, args, { env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  const lines = [];
  let out = '';
  let err = '';
  child.stdout.setEncoding('utf8');
  child.stdout.on('data', (d) => {
    out += d;
    let i;
    while ((i = out.indexOf('\n')) >= 0) {
      const line = out.slice(0, i).replace(/\r$/, '');
      out = out.slice(i + 1);
      try {
        const obj = JSON.parse(line);
        lines.push(obj);
        tap?.onLine?.(obj);
      } catch {
        /* not a JSON line */
      }
    }
  });
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', (d) => {
    err += d;
    if (err.length > 200_000) err = err.slice(-100_000);
    tap?.onErr?.(d);
  });
  child.stdin.on('error', () => {});
  const exited = new Promise((resolve) => {
    child.once('exit', (code, signal) => resolve({ code, signal }));
    child.once('error', (e) => resolve({ code: null, signal: null, error: e }));
  });
  const next = (pred, what, timeoutMs = 30_000) =>
    waitFor(
      () => {
        const hit = lines.find(pred);
        if (hit) return hit;
        if (child.exitCode !== null || child.signalCode !== null) throw new Error(`${label} exited (${child.exitCode ?? child.signalCode}) before ${what}:\n${err}`);
        return null;
      },
      timeoutMs,
      `${label}: ${what}\n${err.slice(-4000)}`,
    );
  return { child, lines, next, exited, stderr: () => err };
}

/** Is a child (a startChild() wrapper) still running? */
function alive(c) {
  return !!c && c.child.exitCode === null && c.child.signalCode === null;
}

/** End a child: close stdin (both programs exit on EOF), then kill if it lingers. */
async function stopChild(c, { graceful = true, timeoutMs = 8000 } = {}) {
  if (!c || c.child.exitCode !== null || c.child.signalCode !== null) return c ? c.exited : null;
  if (graceful) {
    try {
      c.child.stdin.end();
    } catch {
      /* already closed */
    }
    const t = setTimeout(() => c.child.kill(), timeoutMs);
    const r = await c.exited;
    clearTimeout(t);
    return r;
  }
  c.child.kill();
  return c.exited;
}

/**
 * Spawn the services binary (`tp-svc --config home --data data --pipe <unique>`, or tp-door with the same flag
 * names as `TermPocket engine`, target.mjs svcArgs) and read its handoff line `{"t":"svc","pipe","secret"}`.
 * `onChild(child)` gets the process wrapper before the line is read. `opts`: svcArgs options (syncKeyFile, ptyd,
 * knobs, extraRoot). `tap`: see startChild. The process always runs dry-run (TERMPOCKET_DRYRUN_INPUT=1).
 */
async function spawnSvc(home, data, gitEnv, onChild = () => {}, opts = {}, extraEnv = {}, tap = null, bin = SVC_BIN) {
  const kind = stackKindOf(bin);
  const label = kind === 'door' ? 'tp-door' : 'tp-svc';
  const args = svcArgs({ home, data, pipe: testPipeName(), ...opts }, kind);
  const s = startChild(bin, args, { ...cleanEnv(), TERMPOCKET_DRYRUN_INPUT: '1', ...gitEnv, ...extraEnv }, label, tap);
  onChild(s);
  const line = await s.next((l) => l.t === 'svc' || l.t === 'fatal', 'the svc handoff line');
  if (line.t === 'fatal') throw new Error(`${label} failed to start: ${line.message}\n${s.stderr()}`);
  if (typeof line.pipe !== 'string' || typeof line.secret !== 'string') throw new Error(`bad handoff line (keys ${Object.keys(line).join(', ')})`);
  return { proc: s, pipe: line.pipe, secret: line.secret };
}

/**
 * Write a test config.json (the agent's field names; tp-svc reads `machineId` from it). `extra`: more keys
 * (e.g. `nodeFallback`, or an unknown key a handover test checks is kept).
 */
function writeConfig(home, token, machineId = MACHINE_ID, extra = {}) {
  fs.writeFileSync(
    path.join(home, 'config.json'),
    `${JSON.stringify({ port: 0, host: '127.0.0.1', token, machineId, defaultShell: IS_WIN ? 'cmd.exe' : '/bin/sh', ...extra }, null, 2)}\n`,
  );
}

/** Write relay.json: {url, key} plus `"default": false` when `mayDefault === false`. */
function writeRelayJson(home, { url, key, mayDefault = true }) {
  fs.writeFileSync(
    path.join(home, 'relay.json'),
    `${JSON.stringify({ url, key, ...(mayDefault === false ? { default: false } : {}) }, null, 2)}\n`,
  );
}

/**
 * tp-svc alone (no engine), for the pipe tests: {home, data, pipe, secret, child, log(), close()}.
 */
export async function startSvcOnly() {
  if (!SVC_BIN) throw new Error('TERMPOCKET_TEST_SVC_BIN is not set');
  const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf-svc-'));
  const home = path.join(base, 'home');
  const data = path.join(base, 'data');
  for (const d of [home, data]) fs.mkdirSync(d, { recursive: true });
  writeConfig(home, crypto.randomBytes(32).toString('base64url'));
  let proc = null;
  const close = async () => {
    open.delete(handle);
    await stopChild(proc);
    try {
      fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
    } catch {
      /* best effort */
    }
  };
  const handle = { close };
  open.add(handle);
  try {
    const s = await spawnSvc(home, data, makeGitEnv(base), (c) => {
      proc = c;
    });
    return { home, data, pipe: s.pipe, secret: s.secret, child: s.proc.child, log: () => s.proc.stderr(), close };
  } catch (err) {
    await close();
    throw err;
  }
}

// ------------------------------------------------------------------------------------------------
// Terminal hosts of a stack (M5): termpocket-ptyd, or the Node fallback
// ------------------------------------------------------------------------------------------------

/** The ptyd info files of a data folder (`<data>/ptyd/ptyd-<V>.json`, PROTOCOL.md §10.18): [{file, info}]. */
export function ptydInfos(data) {
  const dir = path.join(data, 'ptyd');
  let names = [];
  try {
    names = fs.readdirSync(dir).filter((n) => /^ptyd-.+\.json$/.test(n));
  } catch {
    return [];
  }
  const out = [];
  for (const n of names) {
    try {
      const info = JSON.parse(fs.readFileSync(path.join(dir, n), 'utf8').replace(/^\uFEFF/, ''));
      if (info && typeof info.pipe === 'string' && typeof info.secret === 'string') out.push({ file: path.join(dir, n), info });
    } catch {
      /* being written, or not an info file */
    }
  }
  return out;
}

/**
 * One authenticated request on a terminal-host pipe (v1 framing, PROTOCOL.md §7.1): hello, check the host's
 * proof (never authenticate to anything that cannot prove the secret), auth, then `{id:1, op, …args}`.
 * Resolves the reply's `r` (rejects on `ok:false`, a refused handshake or a timeout). A rejection carries
 * `connected` (something accepted the connection on that pipe) and `proven` (it proved the secret: it is the
 * host that wrote the info file).
 */
export function hostRequest({ pipe, secret }, op, args = {}, { want = 1, timeoutMs = 5000 } = {}) {
  return new Promise((resolve, reject) => {
    const sock = net.connect(pipe);
    const cn = crypto.randomBytes(32).toString('base64url');
    let sn = null;
    let buf = '';
    let done = false;
    let connected = false;
    let proven = false;
    const finish = (err, r) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      sock.destroy();
      if (err) reject(Object.assign(err, { connected, proven }));
      else resolve(r);
    };
    const timer = setTimeout(() => finish(new Error(`terminal host on ${pipe}: no answer to ${op}`)), timeoutMs);
    sock.on('error', (e) => finish(Object.assign(new Error(`terminal host on ${pipe}: ${e.message}`), { code: e.code })));
    sock.on('close', () => finish(new Error(`terminal host on ${pipe} closed the connection`)));
    sock.on('connect', () => {
      connected = true;
      sock.write(`${JSON.stringify(want > 1 ? { op: 'hello', nonce: cn, want } : { op: 'hello', nonce: cn })}\n`);
    });
    sock.setEncoding('utf8');
    sock.on('data', (d) => {
      buf += d;
      let nl;
      while ((nl = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        let msg;
        try {
          msg = JSON.parse(line);
        } catch {
          finish(new Error('invalid line from the terminal host'));
          return;
        }
        if (sn === null) {
          if (msg.t !== 'hello' || typeof msg.nonce !== 'string' || msg.proof !== hostProof(secret, cn, msg.nonce)) {
            finish(new Error('the terminal host could not prove the secret'));
            return;
          }
          sn = msg.nonce;
          proven = true;
          sock.write(`${JSON.stringify({ op: 'auth', proof: clientProof(secret, cn, sn) })}\n`);
        } else if (msg.t === 'ready') {
          sock.write(`${JSON.stringify({ ...args, id: 1, op })}\n`);
        } else if (msg.t === 'res' && msg.id === 1) {
          if (msg.ok) finish(null, msg.r);
          else finish(new Error(msg.e || `${op} failed`));
        }
      }
    });
  });
}

/** Is a process with this pid alive? */
export function pidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

/**
 * End every terminal host of a stack's own folders: each ptyd of `<data>/ptyd` (authenticated `shutdown`, then a
 * kill if it lingers) and a Node host (or a ptyd legacy face) of `<home>/ptyhost.json`. Only ever called with a
 * stack's temp folders.
 */
async function shutdownTerminalHosts(home, data) {
  for (const { info } of ptydInfos(data)) {
    // A kill only for a ptyd that proved this stack's secret on its pipe (a stale info file's pid may belong to
    // another process by now): one that answered the shutdown, or proved the secret and then hung.
    let reached = false;
    try {
      await hostRequest(info, 'shutdown', {}, { timeoutMs: 5000 });
      reached = true;
    } catch (err) {
      reached = err.proven === true;
    }
    if (reached && Number.isInteger(info.pid) && info.pid !== process.pid) {
      await waitFor(() => !pidAlive(info.pid), 5000, 'ptyd exit').catch(() => {
        try {
          process.kill(info.pid);
        } catch {
          /* gone */
        }
      });
    }
  }
  const legacy = readHostInfo(home);
  if (legacy && typeof legacy.pipe === 'string') {
    const had = await shutdownPtyHost({ pipe: legacy.pipe, configDir: home }).catch(() => false);
    if (had && Number.isInteger(legacy.pid) && legacy.pid !== process.pid) {
      await waitFor(() => !pidAlive(legacy.pid), 5000, 'terminal host exit').catch(() => {
        try {
          process.kill(legacy.pid);
        } catch {
          /* gone */
        }
      });
    }
  }
}

/** Open sockets and stacks, closed by closeAll() (call it in `after`). */
const open = new Set();

export async function closeAll() {
  for (const x of [...open].reverse()) {
    try {
      await x.close();
    } catch {
      /* best effort */
    }
  }
  open.clear();
}

/**
 * Start tp-svc and the engine on fresh temp folders.
 * @param {{ptyd?: boolean, ptyHost?: boolean, machineId?: string, demo?: boolean,
 *          relay?: {url: string, key: string, mayDefault?: boolean}, syncKeyFile?: string|null}} [opts]
 *   ptyd: tp-svc runs termpocket-ptyd (`--ptyd $TERMPOCKET_TEST_PTYD_BIN`, launched as a plain child) and the stack
 *   waits for `pty2`; it throws when the binary is not set. Default: on when TERMPOCKET_TEST_PTYD_BIN is set (then
 *   a missing `pty2` only logs), else no terminal host at all. ptyHost: true is ptyd:true (older callers;
 *   the Node fallback host left the stack in M6b). Every terminal host is shut down by close(). demo: both
 *   processes run with TERMPOCKET_DEMO=1 (the demo identity and desktop; agent/demo via --demo-dir on the door). machineId: this stack's id in config.json (default MACHINE_ID). relay: write
 *   relay.json so the engine registers with that relay (a test relay from startRelay(), never a real one).
 *   syncKeyFile: an absolute path passed to tp-svc as `--sync-key-file` (the Upload/Get key in its stored
 *   form, see syncStoredForm / writeSyncKeyFile; never the keychain). tp-svc reads it when it first needs the
 *   key, so rewrite the file before restartAll() to change the key; a missing file means "no key".
 *   M6 (m67 §11.3): nodeFallback: config.json `nodeFallback` (the parts Node keeps on the door stack); knobs:
 *   tp-door's --test knobs (["--test-relay-retry-ms", "2000"]; tp-svc gets none); extraRoot: a PEM the door's
 *   relay client trusts (with engineEnv {NODE_EXTRA_CA_CERTS} for Node); engineEnv: more engine environment;
 *   config: more config.json keys; home: an existing config folder to reuse (never removed; its config.json
 *   and token are kept); files: more config-folder files ({"devices.json": text}) written before the start;
 *   svcBin: another services binary than TERMPOCKET_TEST_SVC_BIN (95-handover: tp-svc and tp-door on one home).
 */
export async function startStack({
  ptyd = undefined,
  ptyHost = false,
  demo = false,
  machineId = MACHINE_ID,
  relay = null,
  syncKeyFile = null,
  nodeFallback = null,
  knobs = [],
  extraRoot = null,
  engineEnv = {},
  config = {},
  home: givenHome = null,
  files = {},
  svcBin = SVC_BIN,
} = {}) {
  if (!svcBin) throw new Error('TERMPOCKET_TEST_SVC_BIN is not set');
  if (!fs.existsSync(svcBin)) throw new Error(`the services binary does not exist: ${svcBin}`);
  const kind = stackKindOf(svcBin);
  if (syncKeyFile !== null && !path.isAbsolute(syncKeyFile)) throw new Error(`syncKeyFile must be an absolute path: ${syncKeyFile}`);
  if (ptyHost === 'node') throw new Error('the Node fallback terminal host left the stack in M6b (m5 D3)');
  // Which terminal host: 'ptyd' or 'none'; `explicit` makes a missing pty2 fatal.
  const explicit = ptyd === true || ptyHost === true;
  const ptyMode = explicit || (ptyd === undefined && PTYD_BIN) ? 'ptyd' : 'none';
  if (ptyMode === 'ptyd' && !PTYD_BIN) throw new Error('TERMPOCKET_TEST_PTYD_BIN is not set');
  if (ptyMode === 'ptyd' && !fs.existsSync(PTYD_BIN)) throw new Error(`TERMPOCKET_TEST_PTYD_BIN does not exist: ${PTYD_BIN}`);
  const svcOpts = {
    syncKeyFile,
    ptyd: ptyMode === 'ptyd' ? PTYD_BIN : null,
    knobs,
    extraRoot,
  };
  // A plain child of tp-svc (no WMI / Task Scheduler process on CI runners); close() ends it.
  const svcEnv = { ...(ptyMode === 'ptyd' ? { TERMPOCKET_PTYD_SPAWN: 'child' } : {}), ...(demo ? { TERMPOCKET_DEMO: '1' } : {}) };
  const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf-'));
  // `home`: reuse a config folder (95-handover: one home across stacks); it is never removed by close().
  const home = givenHome ?? path.join(base, 'home');
  const data = path.join(base, 'data');
  const work = path.join(base, 'work');
  for (const d of [home, data, work]) fs.mkdirSync(d, { recursive: true });
  let token;
  if (givenHome && fs.existsSync(path.join(home, 'config.json'))) {
    token = JSON.parse(fs.readFileSync(path.join(home, 'config.json'), 'utf8').replace(/^\uFEFF/, '')).token;
  } else {
    token = crypto.randomBytes(32).toString('base64url');
    writeConfig(home, token, machineId, { ...(nodeFallback ? { nodeFallback } : {}), ...config });
  }
  if (relay) writeRelayJson(home, relay);
  // `files`: more config-folder files written before the start ({"devices.json": "…"}).
  for (const [name, text] of Object.entries(files)) fs.writeFileSync(path.join(home, name), text);
  const gitEnv = makeGitEnv(base);
  const engineExtra = { ...gitEnv, ...(demo ? { TERMPOCKET_DEMO: '1' } : {}), ...engineEnv };
  /** Merged stdout lines (each with a non-enumerable src) and stderr of every process of the stack. */
  const merged = { all: [], run: [], log: '' };
  const tapOf = (src) => ({
    onLine(obj) {
      Object.defineProperty(obj, 'src', { value: src, enumerable: false });
      merged.all.push(obj);
      merged.run.push(obj);
      if (merged.all.length > 20_000) merged.all.splice(0, 10_000);
    },
    onErr(d) {
      merged.log += String(d);
      if (merged.log.length > 400_000) merged.log = merged.log.slice(-200_000);
    },
  });

  const stack = {
    base,
    home,
    data,
    /** A folder for the test's own workspaces (outside the data dir). */
    work,
    token,
    machineId,
    gitEnv,
    /** The --sync-key-file of tp-svc, or null. */
    syncKeyFile,
    /** The terminal host tp-svc runs: 'ptyd' or 'none'. */
    ptyMode,
    /** Both processes run in demo mode (TERMPOCKET_DEMO=1). */
    demo,
    /** "svc" (tp-svc) or "door" (tp-door, M6). */
    kind,
    /** config.json `nodeFallback` of this stack (the parts Node keeps on the door stack), or null. */
    nodeFallback,
    svc: null,
    engine: null,
    svcLine: '',
    /** {pipe, secret} of the running tp-svc. */
    endpoint: null,
    port: 0,
    get engineLog() {
      return stack.engine ? stack.engine.stderr() : '';
    },
    get svcLog() {
      return stack.svc ? stack.svc.stderr() : '';
    },
    /**
     * The parsed stdout lines since the current engine started, of every process (managed mode: ready, relay,
     * pair.request, …; on the door stack the door's `relay` lines come from tp-door): each has `src`.
     */
    get lines() {
      return merged.run;
    },
    /** Every parsed stdout line of every process since the stack started. */
    get allLines() {
      return merged.all;
    },
    /** The merged stderr of every process of the stack (engine and services). */
    get log() {
      return merged.log;
    },
  };

  /** Writes one JSON line to the current engine's stdin (managed control lines such as pair.decide). */
  stack.control = (obj) => {
    if (!stack.engine) throw new Error('the engine is not running');
    stack.engine.child.stdin.write(`${JSON.stringify(obj)}\n`);
  };
  /** The first stdout line of the current engine matching `pred` (waits; rejects if the engine exits). */
  stack.nextLine = (pred, what = 'a stdout line', timeoutMs = 30_000) => {
    if (!stack.engine) throw new Error('the engine is not running');
    const e = stack.engine;
    return waitFor(
      () => {
        const hit = merged.run.find(pred);
        if (hit) return hit;
        if (e.child.exitCode !== null || e.child.signalCode !== null) throw new Error(`the engine exited (${e.child.exitCode ?? e.child.signalCode}) before ${what}:\n${e.stderr()}`);
        return null;
      },
      timeoutMs,
      `${what}\n--- stack stderr ---\n${merged.log.slice(-4000)}`,
    );
  };

  async function startSvc() {
    const s = await spawnSvc(
      home,
      data,
      gitEnv,
      (child) => {
        stack.svc = child;
      },
      svcOpts,
      svcEnv,
      tapOf('svc'),
      svcBin,
    );
    stack.svcLine = JSON.stringify({ t: 'svc', pipe: s.pipe, secret: s.secret });
    stack.endpoint = { pipe: s.pipe, secret: s.secret };
  }

  async function startEngine() {
    merged.run = [];
    const e = startChild(process.execPath, [AGENT, '--managed'], agentEnv(home, engineExtra), 'engine', tapOf('engine'));
    stack.engine = e;
    e.child.stdin.write(`${stack.svcLine}\n`);
    const ready = await e.next((l) => l.t === 'ready', 'the ready line');
    stack.port = ready.port;
    await waitConnected(stack);
    // The door stack: Node saw the door's offer (ready.door) before any test looks at who runs what. With
    // nodeFallback covering every part the door offers nothing, and the engine logs no such line.
    const offered = DOOR_PARTS.filter((p) => !(Array.isArray(nodeFallback) && nodeFallback.includes(p)));
    if (kind === 'door' && offered.length) {
      await waitFor(() => /the host is the door/.test(e.stderr()), 15_000, `the engine to see the door\n${e.stderr().slice(-3000)}`);
    }
    if (ptyMode === 'ptyd') {
      try {
        await waitFeature(stack, 'pty2', explicit ? 60_000 : 20_000);
      } catch (err) {
        if (explicit) throw err;
        console.log(`# the stack runs without pty2 (termpocket-ptyd did not connect): ${err.message.split('\n')[0]}`);
      }
    }
  }

  stack.startSvc = startSvc;
  /** Kill tp-svc (no clean shutdown). */
  stack.killSvc = async () => stopChild(stack.svc, { graceful: false });
  /** Stop the engine (stdin EOF); tp-svc keeps running. */
  stack.stopEngine = async () => stopChild(stack.engine);
  /** Stop the engine (stdin EOF) and start a new one with the same tp-svc; `port` changes. */
  stack.restartEngine = async () => {
    await stopChild(stack.engine);
    await startEngine();
  };
  /** The ptyd info files of this stack's data folder. */
  stack.ptydInfos = () => ptydInfos(data);
  /**
   * Kill every running ptyd of this stack hard (no shutdown: its sessions stay on disk, as after a crash). Only a
   * ptyd that proves this stack's secret on its pipe and reports the info file's pid is killed.
   */
  stack.killPtyd = async () => {
    const pids = [];
    for (const { info } of ptydInfos(data)) {
      const st = await hostRequest(info, 'status').catch(() => null);
      if (st && st.pid === info.pid && info.pid !== process.pid) pids.push(info.pid);
    }
    if (!pids.length) throw new Error('no running ptyd of this stack');
    for (const pid of pids) {
      try {
        process.kill(pid, IS_WIN ? undefined : 'SIGKILL');
      } catch {
        /* gone */
      }
    }
    await waitFor(() => pids.every((pid) => !pidAlive(pid)), 10_000, 'ptyd killed');
    return pids;
  };
  /** Stop both, then start both again on the same folders (a new secret, a new pipe). */
  stack.restartAll = async () => {
    await stopChild(stack.engine);
    await stopChild(stack.svc);
    await startSvc();
    await startEngine();
  };
  /** Kill the engine hard (no stdin EOF): the services process keeps running. */
  stack.killEngine = async () => stopChild(stack.engine, { graceful: false });
  /** Start the engine again on the running services process (after stopEngine / killEngine). */
  stack.startEngine = startEngine;
  stack.close = async () => {
    open.delete(stack);
    await stopChild(stack.engine);
    await stopChild(stack.svc);
    // tp-svc leaves its terminal host running on exit (as the app does): end it, it is ours.
    await shutdownTerminalHosts(home, data).catch(() => {});
    await delay(100);
    try {
      fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
    } catch {
      /* Windows may still hold a handle briefly */
    }
  };
  open.add(stack);

  try {
    await startSvc();
    await startEngine();
  } catch (err) {
    const logs = `\n--- engine stderr ---\n${stack.engineLog.slice(-4000)}\n--- tp-svc stderr ---\n${stack.svcLog.slice(-4000)}`;
    await stack.close();
    err.message += logs;
    throw err;
  }
  return stack;
}

// ------------------------------------------------------------------------------------------------
// The app's terminal stack for the end-to-end tests (e2e/durable*.e2e.mjs)
// ------------------------------------------------------------------------------------------------

/**
 * tp-svc with termpocket-ptyd and the engine (--managed), wired the way the app wires them, on a GIVEN home and
 * a FIXED port: an isolated VS Code reads the token from `<home>/config.json` and connects to that port. Same
 * safety as startStack: only the caller's temp folders, TERMPOCKET_DRYRUN_INPUT, pipes of its own, and
 * stop() ends the terminal host it started. Its interface follows AgentProcess of e2e/lib/harness.mjs
 * (start, stop, close, base, token, running, output, mark). Needs TERMPOCKET_TEST_SVC_BIN and
 * TERMPOCKET_TEST_PTYD_BIN.
 */
export class ManagedAgent {
  /** @param {{home: string, data: string, port: number, logFile?: string|null}} opts */
  constructor({ home, data, port, logFile = null }) {
    if (!SVC_BIN || !PTYD_BIN) throw new Error('set TERMPOCKET_TEST_SVC_BIN (cargo build -p tp-services --bin tp-svc) and TERMPOCKET_TEST_PTYD_BIN (cargo build -p termpocket-ptyd)');
    for (const [name, file] of [['TERMPOCKET_TEST_SVC_BIN', SVC_BIN], ['TERMPOCKET_TEST_PTYD_BIN', PTYD_BIN]]) {
      if (!fs.existsSync(file)) throw new Error(`${name} does not exist: ${file}`);
    }
    this.home = home;
    this.data = data;
    this.port = port;
    this.base = `http://127.0.0.1:${port}`;
    this.output = '';
    this.svc = null;
    this.engine = null;
    this.svcLine = null;
    this.runs = 0;
    this.log = logFile ? fs.createWriteStream(logFile, { flags: 'w' }) : null;
    for (const d of [home, data]) fs.mkdirSync(d, { recursive: true });
    const cfg = path.join(home, 'config.json');
    if (!fs.existsSync(cfg)) {
      fs.writeFileSync(cfg, `${JSON.stringify({ port, host: '127.0.0.1', token: generateToken(), machineId: generateMachineId() }, null, 2)}\n`);
    }
  }

  get token() {
    return JSON.parse(fs.readFileSync(path.join(this.home, 'config.json'), 'utf8').replace(/^\uFEFF/, '')).token;
  }

  get running() {
    return alive(this.engine);
  }

  get engineLog() {
    return this.engine ? this.engine.stderr() : '';
  }

  get svcLog() {
    return this.svc ? this.svc.stderr() : '';
  }

  /** Offset into `output` (for log checks after a point). */
  mark() {
    return this.output.length;
  }

  #tap(c, label) {
    const write = (d) => {
      const text = String(d)
        .split(/\r?\n/)
        .filter((l) => l.trim())
        .map((l) => `[${label}] ${l}\n`)
        .join('');
      this.output += text;
      if (this.output.length > 4_000_000) this.output = this.output.slice(-2_000_000);
      this.log?.write(text);
    };
    c.child.stdout.on('data', write);
    c.child.stderr.on('data', write);
  }

  /** The pid of this stack's running ptyd (from its info file), or null. */
  ptydPid() {
    return ptydInfos(this.data).map((x) => x.info.pid).find((pid) => pidAlive(pid)) ?? null;
  }

  /**
   * Start tp-svc (with ptyd) unless it runs, then the engine; resolves the engine's pid once /ws lists the
   * services features and `pty2`.
   */
  async start() {
    this.runs++;
    const marker = `----- run ${this.runs} -----\n`;
    this.output += marker;
    this.log?.write(marker);
    if (!alive(this.svc)) {
      const s = await spawnSvc(
        this.home,
        this.data,
        {},
        (c) => {
          this.svc = c;
          this.#tap(c, 'tp-svc');
        },
        { ptyd: PTYD_BIN },
        { TERMPOCKET_PTYD_SPAWN: 'child' },
      );
      this.svcLine = JSON.stringify({ t: 'svc', pipe: s.pipe, secret: s.secret });
    }
    const e = startChild(process.execPath, [AGENT, '--managed'], agentEnv(this.home, { TERMPOCKET_PORT: String(this.port) }), 'engine');
    this.engine = e;
    this.#tap(e, 'engine');
    e.child.stdin.write(`${this.svcLine}\n`);
    await e.next((l) => l.t === 'ready', 'the ready line', 60_000);
    await waitConnected(this, 60_000);
    await waitFeature(this, 'pty2', 60_000);
    return e.child.pid;
  }

  /**
   * Stop the engine. `keepTerminals`: like an engine restart in the app (tp-svc and ptyd keep running, the
   * terminals with them); otherwise tp-svc stops too and the terminal host is shut down.
   */
  async stop({ keepTerminals = false } = {}) {
    const pid = this.engine?.child.pid;
    await stopChild(this.engine);
    if (keepTerminals) return `engine ${pid} stopped (tp-svc and ptyd kept)`;
    const ptyd = this.ptydPid();
    await stopChild(this.svc);
    await shutdownTerminalHosts(this.home, this.data).catch(() => {});
    return `engine ${pid} and tp-svc stopped${ptyd ? `, ptyd ${ptyd} shut down` : ''}`;
  }

  close() {
    this.log?.end();
  }
}

/** Wait until a fresh auth on the engine lists `feature` (e.g. `pty2`: tp-svc's terminal host is ptyd). */
export async function waitFeature(stack, feature, timeoutMs = 30_000) {
  await waitFor(
    async () => {
      let c = null;
      try {
        c = await rpc(stack.port, stack.token, { track: false });
        return c.info.features.includes(feature);
      } catch {
        return false;
      } finally {
        c?.close();
      }
    },
    timeoutMs,
    `the feature ${feature}\n--- engine ---\n${stack.engineLog.slice(-3000)}\n--- tp-svc ---\n${stack.svcLog.slice(-3000)}`,
  );
}

/** Wait until a fresh auth on the engine lists the services features (the svc pipe is connected). */
export async function waitConnected(stack, timeoutMs = 30_000) {
  await waitFor(
    async () => {
      let c = null;
      try {
        c = await rpc(stack.port, stack.token, { track: false });
        return SVC_FEATURES.every((f) => c.info.features.includes(f));
      } catch {
        return false;
      } finally {
        c?.close();
      }
    },
    timeoutMs,
    `the engine to connect to tp-svc\n--- engine ---\n${stack.engineLog.slice(-3000)}\n--- tp-svc ---\n${stack.svcLog.slice(-3000)}`,
  );
}

// ------------------------------------------------------------------------------------------------
// A raw /ws client that keeps `code` / `data`
// ------------------------------------------------------------------------------------------------

/**
 * Connect and authenticate. Returns {info, clientId, device, events, frame(m,p), call(m,p), waitEvent(ev,
 * pred, ms), eventsOf(ev), close()}. `call` resolves `r` or rejects with an Error carrying `code`, `data`
 * and the whole `frame`. `screen: true` (86) also keeps `screen`: every `screen.meta` event and binary
 * message in arrival order, `{kind:"meta", p}` / `{kind:"frame", buf}`.
 */
export async function rpc(port, token, { device, track = true, screen = false } = {}) {
  const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
  await new Promise((resolve, reject) => {
    ws.once('open', resolve);
    ws.once('error', reject);
  });
  ws.on('error', () => {});
  let nextId = 1;
  const pending = new Map();
  const events = [];
  /** screen: true — screen.meta events and binary frames, in arrival order. */
  const screenLog = [];
  const closed = new Promise((r) => ws.once('close', () => r()));
  ws.on('message', (data, isBinary) => {
    if (isBinary) {
      if (screen) screenLog.push({ kind: 'frame', buf: Buffer.isBuffer(data) ? data : Buffer.from(data) });
      return;
    }
    let msg;
    try {
      msg = JSON.parse(String(data));
    } catch {
      return;
    }
    if (msg.t === 'res') {
      const p = pending.get(msg.id);
      if (p) {
        pending.delete(msg.id);
        p(msg);
      }
    } else if (msg.t === 'evt') {
      events.push(msg);
      if (screen && msg.ev === 'screen.meta') screenLog.push({ kind: 'meta', p: msg.p });
    }
  });
  ws.once('close', () => {
    for (const [, p] of pending) p({ t: 'res', ok: false, e: 'socket closed', code: 'TEST_CLOSED' });
    pending.clear();
  });

  const client = {
    ws,
    events,
    screen: screenLog,
    device: device ?? '',
    frame(m, p = {}, timeoutMs = 90_000) {
      const id = nextId++;
      return new Promise((resolve, reject) => {
        const t = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`no answer to ${m} within ${timeoutMs} ms`));
        }, timeoutMs);
        pending.set(id, (msg) => {
          clearTimeout(t);
          resolve(msg);
        });
        ws.send(JSON.stringify({ t: 'req', id, m, p }));
      });
    },
    async call(m, p = {}, timeoutMs) {
      const f = await client.frame(m, p, timeoutMs);
      if (f.ok) return f.r;
      throw Object.assign(new Error(f.e), { code: f.code, data: f.data, frame: f });
    },
    eventsOf(ev, pred = () => true) {
      return events.filter((e) => e.ev === ev && pred(e.p ?? {}));
    },
    waitEvent(ev, pred = () => true, timeoutMs = 10_000) {
      return waitFor(() => events.find((e) => e.ev === ev && pred(e.p ?? {})), timeoutMs, `event ${ev}`);
    },
    async close() {
      open.delete(client);
      if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) ws.close();
      await Promise.race([closed, delay(1000)]);
    },
  };
  if (track) open.add(client);
  const auth = await client.frame('auth', { token, client: 'conformance', ...(device !== undefined ? { device } : {}) }, 10_000);
  if (!auth.ok) {
    await client.close();
    throw new Error(`auth failed: ${auth.e}`);
  }
  client.info = auth.r;
  client.clientId = auth.r.clientId;
  return client;
}

/** Assert-style helper: the promise rejects with this error code (and optionally a message pattern). */
export async function rejectsWith(promise, code, re) {
  let err = null;
  try {
    await promise;
  } catch (e) {
    err = e;
  }
  if (!err) throw new Error(`expected an error with code ${code}, got a result`);
  if (err.code !== code) throw new Error(`expected code ${code}, got ${err.code}: ${err.message}`);
  if (re && !re.test(err.message)) throw new Error(`expected the message to match ${re}: ${err.message}`);
  return err;
}

/**
 * Waits for an event on any client of this file (rpc() or wsClient(): both keep `events`): the first `ev` whose
 * payload matches `pred(p, frame)`, looking only at events from index `from` on (take `client.events.length`
 * before the action that should cause it). Resolves with the whole frame.
 */
export function waitEvent(client, ev, pred = () => true, timeoutMs = 10_000, from = 0) {
  return waitFor(() => client.events.slice(from).find((e) => e.ev === ev && pred(e.p ?? {}, e)), timeoutMs, `event ${ev}`);
}

/** Every file and folder under `dir` (relative, '/'-joined), for "nothing was created" checks. */
export function listTree(dir) {
  const out = [];
  const walk = (d, rel) => {
    let entries = [];
    try {
      entries = fs.readdirSync(d, { withFileTypes: true });
    } catch {
      return;
    }
    for (const e of entries) {
      const r = rel ? `${rel}/${e.name}` : e.name;
      out.push(r);
      if (e.isDirectory()) walk(path.join(d, e.name), r);
    }
  };
  walk(dir, '');
  return out.sort();
}

// ------------------------------------------------------------------------------------------------
// A test relay (relay/server.js) and raw /ws clients through it
// ------------------------------------------------------------------------------------------------

/** A free TCP port on 127.0.0.1 (the relay needs an explicit PORT). */
export function freePort() {
  return new Promise((resolve, reject) => {
    const s = http.createServer();
    s.once('error', reject);
    s.listen(0, '127.0.0.1', () => {
      const { port } = s.address();
      s.close(() => resolve(port));
    });
  });
}

/**
 * Start relay/server.js on 127.0.0.1 with a fresh key, an explicit free PORT, its own WEB_ROOT and a temp
 * RELAY_DATA (`data` reuses a folder, e.g. for a restart), and an empty RELAY_DEFAULT_MACHINE (a developer's
 * relay/.env must not leak in). Never the user's relay. Resolves {url: "ws://127.0.0.1:<port>", http, port,
 * key, data, out(), stop()}; stopped by closeAll() too.
 * Relay 1.2's Upload/Get store (RELAY_DATA/sync) is on with its defaults except SYNC_MIN_FREE_MB=0 (a test
 * must not depend on the runner's free disk); `env` adds or overrides relay settings (e.g. SYNC_QUOTA_MB).
 * Resolves once the store has started (or reported that it is off).
 */
export async function startRelay({ data = null, env = {} } = {}) {
  if (!RELAY_AVAILABLE) throw new Error('relay/node_modules is missing (npm ci in relay/)');
  const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-relay-'));
  const web = path.join(base, 'web');
  fs.mkdirSync(web, { recursive: true });
  fs.writeFileSync(path.join(web, 'index.html'), '<!doctype html><title>relay</title>\n');
  const dataDir = data ?? path.join(base, 'data');
  const port = await freePort();
  const key = crypto.randomBytes(32).toString('base64url');
  const child = spawn(process.execPath, [RELAY_SERVER], {
    env: {
      ...cleanEnv(),
      RELAY_KEY: key,
      PORT: String(port),
      HOST: '127.0.0.1',
      WEB_ROOT: web,
      RELAY_DATA: dataDir,
      RELAY_DEFAULT_MACHINE: '',
      RELAY_MAX_MACHINES: '',
      SYNC: '',
      SYNC_QUOTA_MB: '',
      SYNC_TTL_DAYS: '',
      SYNC_MIN_FREE_MB: '0',
      SYNC_MAX_OBJ: '',
      SYNC_SWEEP_MS: '',
      SYNC_MAX_DEVICES: '',
      ...env,
    },
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  let out = '';
  const collect = (d) => {
    out += d;
    if (out.length > 200_000) out = out.slice(-100_000);
  };
  child.stdout.setEncoding('utf8');
  child.stderr.setEncoding('utf8');
  child.stdout.on('data', collect);
  child.stderr.on('data', collect);
  const exited = new Promise((resolve) => {
    child.once('exit', (code, signal) => resolve({ code, signal }));
    child.once('error', (e) => resolve({ code: null, signal: null, error: e }));
  });
  const relay = {
    url: `ws://127.0.0.1:${port}`,
    http: `http://127.0.0.1:${port}`,
    port,
    key,
    data: dataDir,
    out: () => out,
    async stop() {
      open.delete(relay);
      if (child.exitCode === null && child.signalCode === null) {
        child.kill();
        await exited;
      }
    },
    async close() {
      await relay.stop();
      try {
        fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
      } catch {
        /* best effort */
      }
    },
  };
  open.add(relay);
  try {
    await waitFor(
      () => {
        if (child.exitCode !== null || child.signalCode !== null) throw new Error(`the relay exited (${child.exitCode ?? child.signalCode}):\n${out}`);
        // Relay 1.2 logs "sync: ready" once its store started ("sync: off" when it cannot or must not).
        return out.includes('TermPocket relay') && /sync: (ready|off)/.test(out);
      },
      15_000,
      `the relay to listen\n${out}`,
    );
  } catch (err) {
    await relay.close();
    throw err;
  }
  return relay;
}

/**
 * A raw WebSocket client (e.g. through the relay: `${relay.url}/ws?m=<id>`). Resolves once open:
 * {ws, events, closed: Promise<{code, reason}>, request(m, p, ms) → the whole res frame, call(m, p, ms) → r
 * (rejects with an Error carrying `code`), waitEvent(ev, pred, ms), close()}. Rejects when the upgrade fails.
 */
export async function wsClient(url, { headers = {} } = {}) {
  const ws = new WebSocket(url, { headers });
  const closed = new Promise((resolve) => ws.once('close', (code, reason) => resolve({ code, reason: String(reason) })));
  await new Promise((resolve, reject) => {
    ws.once('open', resolve);
    ws.once('error', reject);
  });
  ws.on('error', () => {});
  let nextId = 1;
  const pending = new Map();
  const events = [];
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let msg;
    try {
      msg = JSON.parse(String(data));
    } catch {
      return;
    }
    if (msg.t === 'res') {
      const p = pending.get(msg.id);
      if (p) {
        pending.delete(msg.id);
        p(msg);
      }
    } else if (msg.t === 'evt') {
      events.push(msg);
    }
  });
  closed.then(({ code, reason }) => {
    for (const [, p] of pending) p({ t: 'res', ok: false, e: `socket closed (${code} ${reason})`, code: 'TEST_CLOSED' });
    pending.clear();
  });
  const client = {
    ws,
    events,
    closed,
    request(m, p = {}, timeoutMs = 30_000) {
      if (ws.readyState !== WebSocket.OPEN) return Promise.resolve({ t: 'res', ok: false, e: 'socket not open', code: 'TEST_CLOSED' });
      const id = nextId++;
      return new Promise((resolve, reject) => {
        const t = setTimeout(() => {
          pending.delete(id);
          reject(new Error(`no answer to ${m} within ${timeoutMs} ms`));
        }, timeoutMs);
        pending.set(id, (msg) => {
          clearTimeout(t);
          resolve(msg);
        });
        ws.send(JSON.stringify({ t: 'req', id, m, p }));
      });
    },
    async call(m, p = {}, timeoutMs) {
      const f = await client.request(m, p, timeoutMs);
      if (f.ok) return f.r;
      throw Object.assign(new Error(f.e), { code: f.code, data: f.data, frame: f });
    },
    waitEvent(ev, pred = () => true, timeoutMs = 10_000) {
      return waitFor(() => events.find((e) => e.ev === ev && pred(e.p ?? {})), timeoutMs, `event ${ev}`);
    },
    async close() {
      open.delete(client);
      if (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING) ws.close();
      await Promise.race([closed, delay(1000)]);
    },
  };
  open.add(client);
  return client;
}

// ------------------------------------------------------------------------------------------------
// Upload/Get sync keys for tp-svc --sync-key-file (m4-spec §3.1–3.2; never the keychain)
// ------------------------------------------------------------------------------------------------

/**
 * The stored form "v1.<kid 16 hex>.<base64url(K)>" of a 16-byte sync key K (random when omitted; a Buffer or 32
 * hex characters). kid = HMAC-SHA256(K_index, "kid")[0..8], K_index = HKDF-SHA256(salt "termpocket-sync v1",
 * K, info "index", 32): the same derivation as crates/tp-services/src/synckey.rs.
 */
export function syncStoredForm(k = crypto.randomBytes(16)) {
  const key = Buffer.isBuffer(k) ? k : Buffer.from(String(k), 'hex');
  if (key.length !== 16) throw new Error('a sync key is 16 bytes');
  const index = Buffer.from(crypto.hkdfSync('sha256', key, Buffer.from('termpocket-sync v1'), Buffer.from('index'), 32));
  const kid = crypto.createHmac('sha256', index).update('kid').digest().subarray(0, 8).toString('hex');
  return `v1.${kid}.${key.toString('base64url')}`;
}

/** The kid (16 hex) of a stored form. */
export const kidOfStored = (stored) => String(stored).split('.')[1];

/** Writes a stored form to `file` (0600, created with its folder) and returns `file`. */
export function writeSyncKeyFile(file, stored = syncStoredForm()) {
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, `${stored}\n`, { mode: 0o600 });
  return file;
}

/** `n` random bytes as lowercase hex (e.g. a sync.export nonce: randomHex(16) → 32 hex). */
export const randomHex = (n) => crypto.randomBytes(n).toString('hex');
