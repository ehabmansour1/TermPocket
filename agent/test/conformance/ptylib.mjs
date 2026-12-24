// Terminal-host harness for the pipe suites (71-ptyhost-v1, 72-ptyd-v2): start the Node ptyhost
// (agent/test/legacy/ptyhost.js) or termpocket-ptyd as child processes, talk to them with raw v1/v2 clients, and lay
// out the fake Claude CLI.
//
// Safety (the user's live terminals run on this machine): every host gets its own temp config and data
// folders and a unique pipe (`termpocket-ptyd-test-<pid>-<n>` / `termpocket-ptyhost-test-<pid>-<n>`), so the
// real %APPDATA%\TermPocket, %LOCALAPPDATA%\TermPocketData and the live ptyhost pipe are never touched.
// `shutdown` is only ever sent to hosts this harness started; `stopAll()` ends every one of them.
//
// ptyd tests are skipped unless TERMPOCKET_TEST_PTYD_BIN points at a built termpocket-ptyd binary
// (cargo build -p termpocket-ptyd).

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { hostProof, clientProof, PTYHOST_ENTRY } from '../legacy/ptyhost.js';

export const IS_WIN = process.platform === 'win32';
export const IS_MAC = process.platform === 'darwin';
export const PTYD_BIN = process.env.TERMPOCKET_TEST_PTYD_BIN || '';
/** `{skip}` option for tests that need termpocket-ptyd. */
export const SKIP_PTYD = PTYD_BIN ? false : 'set TERMPOCKET_TEST_PTYD_BIN to the termpocket-ptyd binary (cargo build -p termpocket-ptyd)';
/** The shell the suites type into: cmd on Windows, sh elsewhere (both start fast and echo predictably). */
export const TEST_SHELL = IS_WIN ? 'cmd.exe' : 'sh';
/** The repository's fake Claude layout (claude.cmd / claude → node …/@anthropic-ai/claude-code/cli.js). */
export const FAKE_CLAUDE_FIXTURE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'fixtures', 'fake-claude');
export const NODE_HOST_ENTRY = PTYHOST_ENTRY;

export const delay = (ms) => new Promise((r) => setTimeout(r, ms));
export const bytes = (s) => Buffer.byteLength(s, 'utf8');
export const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

export async function waitFor(fn, timeoutMs = 10_000, what = 'condition') {
  const end = Date.now() + timeoutMs;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timed out after ${timeoutMs} ms waiting for ${what}`);
    await delay(25);
  }
}

/**
 * True when `client` closes within `ms`, else false. (A `Promise.race` with `delay(ms).then(assert.fail)`
 * leaves a rejection behind when the close wins, which node:test reports as a failure.)
 */
export function closesWithin(client, ms) {
  let timer;
  const late = new Promise((resolve) => {
    timer = setTimeout(() => resolve(false), ms);
  });
  return Promise.race([client.closed.then(() => true), late]).finally(() => clearTimeout(timer));
}

// ------------------------------------------------------------------------------------------------
// Names and folders
// ------------------------------------------------------------------------------------------------

let counter = 0;
let tmpRoot = null;

/** A temp root for this test process (removed by `cleanup()`). */
export function tmp() {
  if (!tmpRoot) tmpRoot = fs.realpathSync.native(fs.mkdtempSync(path.join(os.tmpdir(), 'tp-ptyconf-')));
  return tmpRoot;
}

/** A fresh folder under the temp root. */
export function newDir(prefix = 'd') {
  return fs.mkdtempSync(path.join(tmp(), `${prefix}-`));
}

/** A pipe name of our own: never the app's `termpocket-ptyd-<V>-…` or `termpocket-ptyhost-<h16>`. */
export function pipeName(kind = 'ptyd') {
  const name = `termpocket-${kind}-test-${process.pid}-${++counter}`;
  return IS_WIN ? `\\\\.\\pipe\\${name}` : path.join(os.tmpdir(), `${name}.sock`);
}

/** The inherited environment minus every TERMPOCKET_ / VSCONTROL_ setting (no override reaches a host). */
export function cleanEnv(extra = {}) {
  const env = {};
  for (const [k, v] of Object.entries(process.env)) if (!/^(TERMPOCKET|VSCONTROL)_/i.test(k)) env[k] = v;
  return { ...env, ...extra };
}

// ------------------------------------------------------------------------------------------------
// Host processes
// ------------------------------------------------------------------------------------------------

const started = new Set();

class HostProc {
  constructor(kind, child, opts) {
    this.kind = kind;
    this.child = child;
    this.pid = child.pid;
    this.pipe = opts.pipe;
    this.home = opts.home;
    this.data = opts.data ?? null;
    this.stderr = '';
    this.exitCode = undefined;
    this.exited = new Promise((resolve) => {
      child.once('exit', (code, signal) => {
        this.exitCode = code;
        started.delete(this);
        resolve({ code, signal });
      });
    });
    child.stdout?.setEncoding('utf8');
    child.stdout?.on('data', () => {});
    child.stderr?.setEncoding('utf8');
    child.stderr?.on('data', (d) => {
      if (this.stderr.length < 65536) this.stderr += d;
    });
    started.add(this);
  }

  get alive() {
    return this.exitCode === undefined;
  }

  /** The v1 info file (`<home>/ptyhost.json`), or null. */
  v1Info() {
    return readJson(path.join(this.home, 'ptyhost.json'));
  }

  /** ptyd's own info file (`<data>/ptyd/ptyd-<V>.json`) of this process, or null. */
  ptydInfo() {
    if (!this.data) return null;
    return listPtydInfo(this.data).find((i) => i.pid === this.pid) ?? null;
  }

  /** `{pipe, secret}` to connect with. */
  creds() {
    const i = this.kind === 'node' ? this.v1Info() : this.ptydInfo() ?? this.v1Info();
    if (!i) throw new Error(`${this.kind} host ${this.pid} has no info file`);
    return { pipe: i.pipe, secret: i.secret };
  }

  /** An authenticated raw client (`want: 2` asks for v2; Node answers protocol 1). */
  async connect({ want } = {}) {
    const { pipe, secret } = this.creds();
    const c = await RawClient.open(pipe);
    await c.handshake(secret, { want });
    return c;
  }

  /** `shutdown` through the pipe (only ever to hosts we started), then wait for the exit. */
  async shutdown(args = {}, timeoutMs = 15_000) {
    if (!this.alive) return;
    try {
      const c = await this.connect({ want: this.kind === 'ptyd' ? 2 : undefined });
      await c.request('shutdown', args).catch(() => {});
      c.close();
    } catch {
      /* not reachable: killed below */
    }
    await Promise.race([this.exited, delay(timeoutMs)]);
    if (this.alive) this.hardKill();
    await this.exited;
  }

  /** A hard kill of this host process only (TerminateProcess / SIGKILL), as a crash or power loss would. */
  hardKill() {
    if (!this.alive) return;
    try {
      this.child.kill('SIGKILL');
    } catch {
      /* gone */
    }
  }

  async waitExit(timeoutMs = 15_000) {
    const r = await Promise.race([this.exited, delay(timeoutMs).then(() => null)]);
    if (!r) throw new Error(`${this.kind} host ${this.pid} did not exit within ${timeoutMs} ms\n${this.stderr}`);
    return r.code;
  }
}

function readJson(file) {
  try {
    return JSON.parse(fs.readFileSync(file, 'utf8').replace(/^\uFEFF/, ''));
  } catch {
    return null;
  }
}

/** Every `<data>/ptyd/ptyd-<V>.json`. */
export function listPtydInfo(data) {
  let names = [];
  try {
    names = fs.readdirSync(path.join(data, 'ptyd'));
  } catch {
    return [];
  }
  return names
    .filter((n) => /^ptyd-.+\.json$/.test(n))
    .map((n) => readJson(path.join(data, 'ptyd', n)))
    .filter((j) => j && typeof j.pid === 'number');
}

async function waitStarted(host, ready, timeoutMs) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    if (!host.alive) return false;
    if (ready()) return true;
    await delay(25);
  }
  throw new Error(`${host.kind} host did not start within ${timeoutMs} ms\n${host.stderr}`);
}

/**
 * `node agent/test/legacy/ptyhost.js --pipe P --home H [...]`. Resolves once its ptyhost.json names it, or (when it
 * exits instead, e.g. exit codes 3/4) with the exited handle.
 */
export async function startNodeHost({ pipe = pipeName('ptyhost'), home = newDir('home'), args = [], timeoutMs = 20_000 } = {}) {
  fs.mkdirSync(home, { recursive: true });
  const child = spawn(process.execPath, [PTYHOST_ENTRY, '--pipe', pipe, '--home', home, ...args], {
    env: cleanEnv(),
    stdio: ['ignore', 'pipe', 'pipe'],
    windowsHide: true,
  });
  const host = new HostProc('node', child, { pipe, home });
  await waitStarted(host, () => host.v1Info()?.pid === host.pid, timeoutMs);
  return host;
}

/**
 * `termpocket-ptyd --pipe P --home H --data D [--v1-info H/ptyhost.json] [--no-adopt] [--no-legacy] --test [...]`.
 * Resolves once its info file is written (after the bind and the adoption import), or with the exited handle.
 */
export async function startPtyd({
  pipe = pipeName('ptyd'),
  home = newDir('home'),
  data = newDir('data'),
  v1Info = false,
  adopt = false,
  legacy = false,
  test = true,
  args = [],
  env = {},
  detached = false,
  timeoutMs = 30_000,
} = {}) {
  if (!PTYD_BIN) throw new Error('TERMPOCKET_TEST_PTYD_BIN is not set');
  fs.mkdirSync(home, { recursive: true });
  fs.mkdirSync(data, { recursive: true });
  const argv = ['--home', home, '--data', data];
  if (pipe) argv.push('--pipe', pipe);
  if (v1Info) argv.push('--v1-info', path.join(home, 'ptyhost.json'));
  if (!adopt) argv.push('--no-adopt');
  if (!legacy) argv.push('--no-legacy');
  if (test) argv.push('--test');
  argv.push(...args);
  // `detached`: a new process group (Windows: CREATE_NEW_PROCESS_GROUP, which sets the inherited "ignore
  // Ctrl+C" flag ptyd must clear; macOS: setsid), as the host's own launch does.
  const child = spawn(PTYD_BIN, argv, { env: cleanEnv(env), stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true, detached });
  const host = new HostProc('ptyd', child, { pipe, home, data });
  await waitStarted(host, () => host.ptydInfo() !== null && (!v1Info || host.v1Info()?.pid === host.pid), timeoutMs);
  return host;
}

/** Run a host command line to its exit (startup failures: exit codes 1, 3, 4) and return the code. */
export async function runToExit(file, args, timeoutMs = 20_000) {
  const child = spawn(file, args, { env: cleanEnv(), stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  const host = new HostProc(file === PTYD_BIN ? 'ptyd' : 'node', child, { pipe: null, home: null });
  try {
    return await host.waitExit(timeoutMs);
  } finally {
    host.hardKill();
  }
}

/** `termpocket-ptyd <args>` with stdin text → {code, stdout, stderr} (subcommands: hook, conlist). */
export function runPtydSync(args, input = '') {
  const r = spawnSync(PTYD_BIN, args, { input, env: cleanEnv(), encoding: 'utf8', windowsHide: true, timeout: 20_000 });
  return { code: r.status, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

/** Shut down every host this process started (through the pipe), killing what does not answer. */
export async function stopAll() {
  await Promise.all([...started].map((h) => h.shutdown().catch(() => h.hardKill())));
}

/** stopAll(), then remove the temp root (Windows may hold a handle for a moment). */
export async function cleanup() {
  await stopAll();
  if (!tmpRoot) return;
  for (let i = 0; i < 5; i++) {
    try {
      fs.rmSync(tmpRoot, { recursive: true, force: true });
      break;
    } catch {
      await delay(300);
    }
  }
  tmpRoot = null;
}

// ------------------------------------------------------------------------------------------------
// Raw pipe client (v1 and v2)
// ------------------------------------------------------------------------------------------------

export class RawClient {
  constructor(sock) {
    this.sock = sock;
    this.buf = '';
    /** Every line received, verbatim (no newline). */
    this.lines = [];
    /** Every parsed message, in order. */
    this.msgs = [];
    this.waiters = [];
    this.nextId = 1;
    this.lastResAt = 0;
    this.closedFlag = false;
    this.closed = new Promise((resolve) => sock.once('close', () => {
      this.closedFlag = true;
      for (const w of this.waiters.splice(0)) w.reject(new Error('connection closed'));
      resolve();
    }));
    sock.on('error', () => {});
    sock.setEncoding('utf8');
    sock.on('data', (chunk) => this.onData(chunk));
  }

  static open(pipe, timeoutMs = 5000) {
    return new Promise((resolve, reject) => {
      const sock = net.connect(pipe);
      const timer = setTimeout(() => {
        sock.destroy();
        reject(new Error(`no answer on ${pipe}`));
      }, timeoutMs);
      sock.once('connect', () => {
        clearTimeout(timer);
        resolve(new RawClient(sock));
      });
      sock.once('error', (err) => {
        clearTimeout(timer);
        reject(err);
      });
    });
  }

  onData(chunk) {
    this.buf += chunk;
    let nl;
    while ((nl = this.buf.indexOf('\n')) !== -1) {
      const line = this.buf.slice(0, nl);
      this.buf = this.buf.slice(nl + 1);
      this.lines.push(line);
      let msg = null;
      try {
        msg = JSON.parse(line);
      } catch {
        /* recorded in lines */
      }
      this.msgs.push(msg);
      for (const w of [...this.waiters]) {
        if (w.pred(msg)) {
          this.waiters.splice(this.waiters.indexOf(w), 1);
          clearTimeout(w.timer);
          w.resolve(msg);
        }
      }
    }
  }

  sendRaw(text) {
    if (!this.sock.destroyed) this.sock.write(text);
  }

  send(obj) {
    this.sendRaw(`${JSON.stringify(obj)}\n`);
  }

  /** The first message (from index `from`) matching `pred`, waiting up to `timeoutMs`. */
  next(pred, timeoutMs = 10_000, from = 0) {
    for (let i = from; i < this.msgs.length; i++) if (pred(this.msgs[i])) return Promise.resolve(this.msgs[i]);
    if (this.closedFlag) return Promise.reject(new Error('connection closed'));
    return new Promise((resolve, reject) => {
      const w = { pred, resolve, reject };
      w.timer = setTimeout(() => {
        this.waiters.splice(this.waiters.indexOf(w), 1);
        reject(new Error(`timed out after ${timeoutMs} ms waiting for a message`));
      }, timeoutMs);
      this.waiters.push(w);
    });
  }

  /** hello → (proof check) → auth → ready. Returns {hello, ready}; throws when the host's proof is wrong. */
  async handshake(secret, { want, nonce = crypto.randomBytes(32).toString('base64url') } = {}) {
    this.send(want ? { op: 'hello', nonce, want } : { op: 'hello', nonce });
    const hello = await this.next((m) => m && m.t === 'hello');
    if (hello.proof !== hostProof(secret, nonce, hello.nonce)) throw new Error('host proof mismatch');
    this.send({ op: 'auth', proof: clientProof(secret, nonce, hello.nonce) });
    const ready = await this.next((m) => m && m.t === 'ready');
    this.hello = hello;
    this.ready = ready;
    this.protocol = hello.protocol;
    return { hello, ready };
  }

  /** `{...args, id, op}` → r, or rejects with Error(e). */
  async request(op, args = {}, timeoutMs = 15_000) {
    const id = this.nextId++;
    this.send({ ...args, id, op });
    const res = await this.next((m) => m && m.t === 'res' && m.id === id, timeoutMs);
    /** Index just after the latest reply: events from here on came after it (same-chunk events included). */
    this.lastResAt = this.msgs.indexOf(res) + 1;
    if (!res.ok) throw new Error(res.e);
    return res.r;
  }

  /** A request without an id (no reply). */
  notify(op, args = {}) {
    this.send({ ...args, op });
  }

  events(ev, sid) {
    return this.msgs.filter((m) => m && m.t === 'evt' && (!ev || m.ev === ev) && (!sid || m.sid === sid));
  }

  /** Every `data` text received for `sid`. */
  output(sid) {
    return this.events('data', sid).map((m) => m.d).join('');
  }

  waitEvent(ev, sid, pred = () => true, timeoutMs = 15_000) {
    return this.next((m) => m && m.t === 'evt' && m.ev === ev && (!sid || m.sid === sid) && pred(m), timeoutMs);
  }

  /** Wait until the output of `sid` matches `re`. */
  waitOutput(sid, re, timeoutMs = 20_000) {
    return waitFor(() => re.test(this.output(sid)), timeoutMs, `output ${re} of ${sid}`);
  }

  close() {
    this.sock.destroy();
  }
}

// ------------------------------------------------------------------------------------------------
// Shell helpers
// ------------------------------------------------------------------------------------------------

/**
 * A command line that prints `word` without the typed echo containing it (cmd: `he^llo`, sh: `he''llo`), so
 * a match on the output proves the command ran.
 */
export function echoLine(word) {
  const a = word.slice(0, 2);
  const b = word.slice(2);
  return IS_WIN ? `echo ${a}^${b}\r` : `echo ${a}''${b}\r`;
}

/** `cd <dir>` for the test shell. */
export function cdLine(dir) {
  return IS_WIN ? `cd /d "${dir}"\r` : `cd '${dir}'\r`;
}

/** A command that prints the current folder (cmd: `cd`, sh: `pwd`). */
export const PWD_LINE = IS_WIN ? 'cd\r' : 'pwd\r';

/** A command that runs for `secs` seconds. */
export function sleepLine(secs) {
  return IS_WIN ? `ping -n ${secs + 1} 127.0.0.1 >nul\r` : `sleep ${secs}\r`;
}

/** Spawn args for a node program as the session's "shell" (not an interactive shell: never restored). */
export function nodeProgram(code) {
  return { shell: process.execPath, args: ['-e', code] };
}

// ------------------------------------------------------------------------------------------------
// Fake Claude
// ------------------------------------------------------------------------------------------------

const FAKE_CLI = `#!/usr/bin/env node
process.stdout.write(\`FAKE CLAUDE \${process.argv.slice(2).join(' ')}\\r\\n\`);
setInterval(() => {}, 1 << 30);
`;
const FAKE_CMD = '@ECHO off\r\nIF EXIST "%~dp0\\node.exe" (\r\n  "%~dp0\\node.exe" "%~dp0\\node_modules\\@anthropic-ai\\claude-code\\cli.js" %*\r\n) ELSE (\r\n  node "%~dp0\\node_modules\\@anthropic-ai\\claude-code\\cli.js" %*\r\n)\r\n';
const FAKE_SH = '#!/bin/sh\nbasedir=$(dirname "$0")\nif [ -x "$basedir/node" ]; then\n  exec "$basedir/node" "$basedir/node_modules/@anthropic-ai/claude-code/cli.js" "$@"\nelse\n  exec node "$basedir/node_modules/@anthropic-ai/claude-code/cli.js" "$@"\nfi\n';

let fakeDir = null;

/**
 * A temp copy of the fake Claude layout (`--test-path` puts it first on the sessions' PATH): claude.cmd,
 * claude (0755) and node_modules/@anthropic-ai/claude-code/cli.js, taken from agent/test/fixtures/fake-claude
 * when present (else the same text built in). `node` next to the launchers is the running Node, so the
 * fake runs even when PATH has none.
 */
export function fakeClaudeDir() {
  if (fakeDir) return fakeDir;
  const dir = newDir('fake-claude');
  const cliRel = path.join('node_modules', '@anthropic-ai', 'claude-code', 'cli.js');
  const pick = (rel, fallback) => {
    try {
      return fs.readFileSync(path.join(FAKE_CLAUDE_FIXTURE, rel), 'utf8');
    } catch {
      return fallback;
    }
  };
  fs.mkdirSync(path.join(dir, path.dirname(cliRel)), { recursive: true });
  fs.writeFileSync(path.join(dir, cliRel), pick(cliRel, FAKE_CLI), { mode: 0o755 });
  fs.writeFileSync(path.join(dir, 'claude.cmd'), pick('claude.cmd', FAKE_CMD).replace(/\r?\n/g, '\r\n'));
  fs.writeFileSync(path.join(dir, 'claude'), pick('claude', FAKE_SH).replace(/\r\n/g, '\n'), { mode: 0o755 });
  if (IS_WIN) {
    const to = path.join(dir, 'node.exe');
    try {
      fs.linkSync(process.execPath, to);
    } catch {
      fs.copyFileSync(process.execPath, to);
    }
  } else fs.symlinkSync(process.execPath, path.join(dir, 'node'));
  fakeDir = dir;
  return dir;
}

/** A session folder of a ptyd data dir. */
export const sessionDir = (data, uid) => path.join(data, 'sessions', uid);

/** `<data>/sessions/<uid>/meta.json`, or null. */
export const readMeta = (data, uid) => readJson(path.join(sessionDir(data, uid), 'meta.json'));

// ------------------------------------------------------------------------------------------------
// Session log (TPLOG, m5 §4.3)
// ------------------------------------------------------------------------------------------------

/**
 * Decode `log.0`/`log.1` of a session folder into `[{startSeq, raw:Buffer}]` in seq order (stops at a torn or
 * corrupt segment, as ptyd's reader does).
 */
export async function readLogSegments(dir) {
  const zlib = await import('node:zlib');
  const segs = [];
  for (const file of ['log.0', 'log.1']) {
    let buf;
    try {
      buf = fs.readFileSync(path.join(dir, file));
    } catch {
      continue;
    }
    if (buf.length < 8 || buf.subarray(0, 8).toString('hex') !== '54504c4f47000001') continue;
    let off = 8;
    while (off + 24 <= buf.length) {
      const codec = buf[off];
      const startSeq = Number(buf.readBigUInt64LE(off + 4));
      const rawLen = buf.readUInt32LE(off + 12);
      const compLen = buf.readUInt32LE(off + 16);
      const crc = buf.readUInt32LE(off + 20);
      const end = off + 24 + compLen;
      if (end > buf.length) break;
      const payload = buf.subarray(off + 24, end);
      let raw;
      try {
        raw = codec === 0 ? Buffer.from(payload) : codec === 1 ? zlib.inflateRawSync(payload) : null;
      } catch {
        raw = null;
      }
      if (!raw || raw.length !== rawLen || zlib.crc32(raw) !== crc) break;
      segs.push({ startSeq, raw });
      off = end;
    }
  }
  return segs.sort((a, b) => a.startSeq - b.startSeq);
}
