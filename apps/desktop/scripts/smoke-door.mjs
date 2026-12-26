#!/usr/bin/env node
// Smoke test of the built app's front door (desktop app M7, m67-spec §9.2 and §12.2), run in CI on Windows x64
// and macOS x64 after `tauri build` (not on the arm64 cross job: nothing arm64 runs there):
//
//   node scripts/smoke-door.mjs [--exe <TermPocket(.exe)>] [--web <dir>] [--helper <dir>]      (from apps/desktop)
//
//   --exe     the built app; default: the first that exists of ../../target/release/TermPocket.exe,
//             termpocket-desktop.exe, TermPocket, termpocket-desktop
//   --web     the staged web app (stage-resources.mjs); default resources/web
//   --helper  the staged windows helper folder (README.txt only on macOS); default resources/helper
//
// It runs the shipping binary's hidden `engine` subcommand in its Serve form (no Node anywhere since M7):
//
//   TermPocket engine --managed --home <tmp>/home --data <tmp>/data --web-root <web> --helper-dir <helper>
//
// with TERMPOCKET_PORT=0 (any free port), TERMPOCKET_HOST=127.0.0.1 and temporary folders only: never the user's
// config, data or keychain, no --ptyd (no terminal host starts), no relay. Checks:
//   0. the M6 form is gone: `engine --managed ... --engine-dir <dir>` is a usage error (exit 2);
//   1. the first stdout line is {"t":"ready",machineId,version,port,host} within 60 s, then a loopback `pair` line;
//      the door wrote <home>/config.json with a token and the same machineId;
//   2. GET /healthz: 200 {"ok":true,"version"} with ready's version;
//   3. /ws `auth` with the config.json token: ok, machineId = ready's;
//   4. /vscode `hello.challenge`: the door proves it knows the token first,
//      proof = HMAC-SHA256(token, "termpocket-agent\n" + cn + "\n" + sn), base64url (PROTOCOL.md §5.1); then the
//      extension's `hello` proof is accepted;
//   5. GET /pair: 404 with a Host that is allowed but not loopback (100.101.102.103:<port>), 200 with 127.0.0.1;
//   6. statics: / is the PWA's index.html; /manifest.webmanifest has an ETag and answers 304 to If-None-Match;
//   7. `pty.list` answers with an array (no terminal host here);
//   8. `sys.info` through the helper folder (Windows: the helper-backed battery and at least one monitor; macOS:
//      battery null, no monitors);
//   9. stdout carries only the managed JSON lines of PROTOCOL.md §10.3 (no M6 {"t":"engine"} lines), and the
//      token is on neither stdout nor stderr;
//  10. stdin EOF: exit 0 within 5 s. A second run on the same home, without --web-root but with
//      TERMPOCKET_WEB_DIR=<web> (the subcommand's default), keeps the machineId, serves the PWA and stops on
//      SIGTERM (macOS) or stdin EOF (Windows) with exit 0.
//
// Results go to stdout and, in GitHub Actions, to the job summary. Exit code 1 when a check failed.
// Node built-ins plus `ws` from agent/node_modules (npm ci in agent/).

import { spawn } from 'node:child_process';
import { createHmac, randomBytes, randomUUID, timingSafeEqual } from 'node:crypto';
import { appendFileSync, existsSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import os from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = resolve(DESKTOP, '..', '..');
const IS_WIN = process.platform === 'win32';
const GHA = !!process.env.GITHUB_ACTIONS;

const READY_TIMEOUT_MS = 60_000;
/** §9.2: stdin EOF → exit 0 within 5 s. */
const EXIT_LIMIT_MS = 5_000;
/** How long the script waits for an exit before it kills the process (so a slow exit is reported with its time). */
const EXIT_WAIT_MS = 15_000;
const CALL_TIMEOUT_MS = 20_000;
/** Windows: the helper's first start compiles winhelper.cs (Add-Type), up to ~45 s on a cold runner. */
const SYSINFO_TIMEOUT_MS = 90_000;
/** The managed lines of PROTOCOL.md §10.3 (Serve mode). The M6 {"t":"engine"} lines left with Node. */
const LINE_TYPES = new Set(['ready', 'pair', 'devices.warning', 'relay', 'tailscale', 'pair.request', 'pair.done', 'device.connected', 'update', 'fatal']);
/** Allowed by the Host policy (an IP literal) but not loopback: /pair must not exist for it. */
const REMOTE_HOST = '100.101.102.103';

const USAGE = 'usage: node scripts/smoke-door.mjs [--exe <TermPocket(.exe)>] [--web <dir>] [--helper <dir>]';

// ------------------------------------------------------------------------------------------------
// Options
// ------------------------------------------------------------------------------------------------

function parseArgs(argv) {
  const opts = { exe: null, web: join(DESKTOP, 'resources', 'web'), helper: join(DESKTOP, 'resources', 'helper') };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const value = () => {
      if (i + 1 >= argv.length) usageError(`${a} needs a value`);
      return argv[++i];
    };
    if (a === '--exe') opts.exe = resolve(value());
    else if (a === '--web') opts.web = resolve(value());
    else if (a === '--helper') opts.helper = resolve(value());
    else if (a === '-h' || a === '--help') {
      console.log(USAGE);
      process.exit(0);
    } else usageError(`unknown option ${a}`);
  }
  if (!opts.exe) {
    const release = join(ROOT, 'target', 'release');
    opts.exe = ['TermPocket.exe', 'termpocket-desktop.exe', 'TermPocket', 'termpocket-desktop'].map((n) => join(release, n)).find((f) => existsSync(f)) ?? null;
    if (!opts.exe) usageError(`no TermPocket binary in ${release} (build the app first, or pass --exe)`);
  }
  return opts;
}

function usageError(message) {
  console.error(`smoke-door: ${message}\n${USAGE}`);
  process.exit(1);
}

/** `ws` from agent/node_modules (the build job runs npm ci in agent/). */
function loadWs() {
  try {
    return createRequire(join(ROOT, 'agent', 'package.json'))('ws');
  } catch (err) {
    console.error(`smoke-door: cannot load ws from agent/node_modules (run npm ci in agent/): ${err.message}`);
    process.exit(1);
  }
}

// ------------------------------------------------------------------------------------------------
// Results
// ------------------------------------------------------------------------------------------------

/** {name, ok, soft, detail} */
const results = [];
function record(name, ok, detail = '', { soft = false } = {}) {
  results.push({ name, ok: !!ok, soft, detail: String(detail) });
  const mark = ok ? 'PASS' : soft ? 'WARN' : 'FAIL';
  console.log(`[${mark}] ${name}${detail ? ` - ${detail}` : ''}`);
  if (!ok && GHA) console.log(`::${soft ? 'warning' : 'error'}::smoke-door: ${name}: ${String(detail).replace(/\r?\n/g, ' ')}`);
  return !!ok;
}

function summary() {
  const hard = results.filter((r) => !r.ok && !r.soft);
  const soft = results.filter((r) => !r.ok && r.soft);
  const where = `${process.platform}-${process.arch}`;
  console.log(`\nsmoke-door: ${results.length - hard.length - soft.length}/${results.length} passed, ${hard.length} failed, ${soft.length} warning(s)`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    const esc = (s) => s.replace(/\|/g, '\\|').replace(/\r?\n/g, '<br>').slice(0, 600);
    const rows = results.map((r) => `| ${r.ok ? 'pass' : r.soft ? 'warn' : '**FAIL**'} | ${esc(r.name)} | ${esc(r.detail)} |`);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [`### Door smoke test (${where})`, '', '| Result | Check | Detail |', '|---|---|---|', ...rows, '', ''].join('\n'));
  }
  return hard.length === 0;
}

// ------------------------------------------------------------------------------------------------
// Helpers
// ------------------------------------------------------------------------------------------------

const delay = (ms) => new Promise((r) => setTimeout(r, ms));

function withTimeout(promise, ms, what) {
  let timer;
  return Promise.race([
    promise.finally(() => clearTimeout(timer)),
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`timeout after ${ms} ms: ${what}`)), ms);
    }),
  ]);
}

/** One HTTP request to 127.0.0.1:port on a fresh connection; `headers.Host` overrides the Host header. */
function httpRequest(port, path, headers = {}) {
  return new Promise((resolveReq, reject) => {
    const req = http.request({ host: '127.0.0.1', port, path, method: 'GET', headers, agent: false, timeout: 10_000 }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolveReq({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks).toString('utf8') }));
      res.on('error', reject);
    });
    req.on('timeout', () => req.destroy(new Error('timeout')));
    req.on('error', reject);
    req.end();
  });
}

const b64url = (buf) => Buffer.from(buf).toString('base64url');
/** PROTOCOL.md §5.1: HMAC-SHA256 keyed with the UTF-8 token over "<label>\n<a>\n<b>", base64url. */
const proof = (token, label, a, b) => createHmac('sha256', Buffer.from(token, 'utf8')).update(`${label}\n${a}\n${b}`).digest('base64url');
function sameText(a, b) {
  const x = Buffer.from(String(a ?? ''), 'utf8');
  const y = Buffer.from(String(b ?? ''), 'utf8');
  return x.length === y.length && timingSafeEqual(x, y);
}

function readConfig(home) {
  return JSON.parse(readFileSync(join(home, 'config.json'), 'utf8').replace(/^\uFEFF/, ''));
}

/** Delete a temporary folder (Windows may hold a handle for a moment after the process ended). */
async function removeDir(dir) {
  for (let i = 0; i < 10; i++) {
    try {
      rmSync(dir, { recursive: true, force: true });
      return;
    } catch {
      await delay(500);
    }
  }
  console.log(`smoke-door: could not delete ${dir}`);
}

/** The child's environment: no TERMPOCKET_* / VSCONTROL_* of the runner, the test home, any free port, loopback. */
function childEnv(home) {
  const env = { ...process.env };
  for (const k of Object.keys(env)) if (/^(TERMPOCKET|VSCONTROL)_/i.test(k)) delete env[k];
  env.TERMPOCKET_HOME = home;
  env.TERMPOCKET_PORT = '0';
  env.TERMPOCKET_HOST = '127.0.0.1';
  return env;
}

// ------------------------------------------------------------------------------------------------
// The `engine` process
// ------------------------------------------------------------------------------------------------

class EngineProcess {
  constructor(exe, args, env, cwd) {
    this.lines = []; // parsed {"t":...} objects from stdout, in order
    this.junk = []; // stdout lines that are not JSON objects with a string "t"
    this.stdoutText = '';
    this.stderrText = '';
    this.waiters = new Set();
    this.spawnError = null;
    this.child = spawn(exe, args, { cwd, env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    this.child.stdin.on('error', () => {}); // EPIPE after the process ended
    this.exited = new Promise((r) => {
      this.child.once('exit', (code, signal) => r({ code, signal }));
      this.child.once('error', (err) => {
        this.spawnError = err;
        r({ code: null, signal: null, error: err });
      });
    });
    this.closed = new Promise((r) => this.child.once('close', r));
    let buf = '';
    this.child.stdout.setEncoding('utf8');
    this.child.stdout.on('data', (chunk) => {
      if (this.stdoutText.length < 4 << 20) this.stdoutText += chunk;
      buf += chunk;
      let i;
      while ((i = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, i).replace(/\r$/, '');
        buf = buf.slice(i + 1);
        if (!line.trim()) continue;
        let msg = null;
        try {
          msg = JSON.parse(line);
        } catch {
          /* not JSON */
        }
        if (msg && typeof msg === 'object' && !Array.isArray(msg) && typeof msg.t === 'string') this.lines.push(msg);
        else this.junk.push(line);
        for (const w of [...this.waiters]) w();
      }
    });
    this.child.stdout.on('end', () => {
      if (buf.trim()) this.junk.push(buf);
      buf = '';
    });
    this.child.stderr.setEncoding('utf8');
    this.child.stderr.on('data', (chunk) => {
      if (this.stderrText.length < 8 << 20) this.stderrText += chunk;
    });
    this.exited.then(() => {
      for (const w of [...this.waiters]) w();
    });
  }

  get running() {
    return !this.spawnError && this.child.exitCode === null && this.child.signalCode === null;
  }

  /** The first stdout line matching `pred` (waits up to `ms`); rejects when the process ends first. */
  waitLine(pred, ms, what) {
    return withTimeout(
      new Promise((resolveLine, reject) => {
        const check = () => {
          const hit = this.lines.find(pred);
          if (hit) {
            this.waiters.delete(check);
            resolveLine(hit);
          } else if (!this.running) {
            this.waiters.delete(check);
            reject(new Error(this.spawnError ? `spawn failed: ${this.spawnError.message}` : `exited (code ${this.child.exitCode}, signal ${this.child.signalCode}) before ${what}`));
          }
        };
        this.waiters.add(check);
        check();
      }),
      ms,
      what,
    );
  }

  /** {code, signal, ms} once it exited, or null after `ms`. */
  async waitExit(ms) {
    const t0 = Date.now();
    try {
      const r = await withTimeout(this.exited, ms, 'exit');
      // The exit time, before waiting for stdio to close (a child of the app may hold a pipe a moment longer).
      const took = Date.now() - t0;
      await withTimeout(this.closed, 2000, 'stdio closed').catch(() => {});
      return { ...r, ms: took };
    } catch {
      return null;
    }
  }

  kill() {
    if (this.running) this.child.kill('SIGKILL');
  }

  tail(n = 30) {
    return this.stderrText.split(/\r?\n/).filter(Boolean).slice(-n).join('\n');
  }
}

// ------------------------------------------------------------------------------------------------
// WebSocket clients (/ws and /vscode share the frame shapes: {t:"req",id,m,p} → {t:"res",id,ok,r|e})
// ------------------------------------------------------------------------------------------------

async function openSocket(WebSocket, port, path) {
  const ws = new WebSocket(`ws://127.0.0.1:${port}${path}`);
  await withTimeout(
    new Promise((r, j) => {
      ws.once('open', r);
      ws.once('error', j);
    }),
    10_000,
    `${path} open`,
  );
  let nextId = 1;
  const pending = new Map();
  let closeInfo = null;
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let msg;
    try {
      msg = JSON.parse(String(data));
    } catch {
      return;
    }
    if (msg && msg.t === 'res' && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      p.resolve(msg);
    }
  });
  ws.on('error', () => {});
  ws.on('close', (code, reason) => {
    closeInfo = { code, reason: String(reason) };
    for (const p of pending.values()) p.reject(new Error(`socket closed (${code} ${String(reason)})`));
    pending.clear();
  });
  return {
    /** The whole response frame {t:"res",id,ok,r|e,code?}. */
    call(m, p = {}, ms = CALL_TIMEOUT_MS) {
      const id = nextId++;
      return withTimeout(
        new Promise((resolveCall, reject) => {
          if (closeInfo) return reject(new Error(`socket closed (${closeInfo.code} ${closeInfo.reason})`));
          pending.set(id, { resolve: resolveCall, reject });
          ws.send(JSON.stringify({ t: 'req', id, m, p }));
        }),
        ms,
        m,
      );
    },
    close() {
      return new Promise((r) => {
        if (ws.readyState === ws.CLOSED) return r();
        ws.once('close', () => r());
        ws.close(1000);
        setTimeout(r, 2000);
      });
    },
  };
}

// ------------------------------------------------------------------------------------------------
// Checks
// ------------------------------------------------------------------------------------------------

/** 0. The M6 `--engine-dir` form is a usage error now (RC11: the Serve flags only). */
async function checkUsage(exe, base) {
  const home = join(base, 'usage-home');
  const args = ['engine', '--managed', '--home', home, '--data', join(base, 'usage-data'), '--engine-dir', join(base, 'engine')];
  const p = new EngineProcess(exe, args, childEnv(home), base);
  p.child.stdin.end();
  const exit = await p.waitExit(EXIT_WAIT_MS);
  p.kill();
  record('usage: the M6 flag --engine-dir is refused (exit 2, usage on stderr)', !!exit && exit.code === 2 && /usage/i.test(p.stderrText), exit ? `code ${exit.code}; stderr: ${p.tail(3)}` : 'still running');
  record('usage: nothing on stdout and no home created', p.lines.length === 0 && p.junk.length === 0 && !existsSync(join(home, 'config.json')), `${p.lines.length + p.junk.length} stdout line(s)`);
}

/**
 * Start `engine --managed` on home/data; returns {proc, ready} or null (failure recorded). `webFromEnv`: no
 * --web-root, the web folder comes from TERMPOCKET_WEB_DIR instead (the subcommand's default, §2.7).
 */
async function startDoor(exe, run, base, home, data, opts, { webFromEnv = false } = {}) {
  // On Windows the helper folder goes in the \\?\ form the window app gets from Tauri's resource_dir (PowerShell's
  // Join-Path refused it: no helper in the window app up to 0.9.0); the sys.info battery/monitors check below covers it.
  const helperArg = process.platform === 'win32' ? `\\\\?\\${opts.helper}` : opts.helper;
  const args = ['engine', '--managed', '--home', home, '--data', data, ...(webFromEnv ? [] : ['--web-root', opts.web]), '--helper-dir', helperArg];
  const env = childEnv(home);
  if (webFromEnv) env.TERMPOCKET_WEB_DIR = opts.web;
  console.log(`smoke-door: run ${run}: ${webFromEnv ? `TERMPOCKET_WEB_DIR=${opts.web} ` : ''}${exe} ${args.join(' ')}`);
  const proc = new EngineProcess(exe, args, env, base);
  const first = await proc.waitLine(() => true, READY_TIMEOUT_MS, 'the first stdout line').catch((err) => err);
  if (first instanceof Error) {
    record(`run ${run}: ready line`, false, `${first.message}\n${proc.tail()}`);
    proc.kill();
    return null;
  }
  const ready = first;
  const shapeOk = ready.t === 'ready' && typeof ready.machineId === 'string' && ready.machineId.length >= 10 && typeof ready.version === 'string' && /^\d+\.\d+\.\d+/.test(ready.version) && Number.isInteger(ready.port) && ready.port > 0 && typeof ready.host === 'string';
  if (!record(`run ${run}: the first stdout line is ready {machineId, version, port, host}`, shapeOk, `${JSON.stringify(ready)}${shapeOk ? '' : `\n${proc.tail()}`}`)) {
    proc.child.stdin.end();
    await proc.waitExit(EXIT_WAIT_MS);
    proc.kill();
    return null;
  }
  return { proc, ready };
}

/** Close stdin (or SIGTERM) and check the exit: code 0 within EXIT_LIMIT_MS. */
async function stopDoor(proc, run, how) {
  if (how === 'sigterm') proc.child.kill('SIGTERM');
  else proc.child.stdin.end();
  const exit = await proc.waitExit(EXIT_WAIT_MS);
  const label = `run ${run}: exits 0 within ${EXIT_LIMIT_MS / 1000} s on ${how === 'sigterm' ? 'SIGTERM' : 'stdin EOF'}`;
  if (!exit) {
    record(label, false, `still running after ${EXIT_WAIT_MS} ms\n${proc.tail()}`);
    proc.kill();
    await proc.waitExit(5000);
    return false;
  }
  return record(label, exit.code === 0 && exit.ms <= EXIT_LIMIT_MS, `code ${exit.code}, signal ${exit.signal}, ${exit.ms} ms${exit.code === 0 ? '' : `\n${proc.tail()}`}`);
}

/** 9. stdout: only §10.3 lines; the token on neither stream. */
function checkStreams(proc, run, token) {
  const types = [...new Set(proc.lines.map((l) => l.t))];
  const unknown = types.filter((t) => !LINE_TYPES.has(t));
  record(`run ${run}: stdout carries JSON lines only`, proc.junk.length === 0, proc.junk.length ? `${proc.junk.length} other line(s), first: ${proc.junk[0].slice(0, 200)}` : `${proc.lines.length} line(s)`);
  record(`run ${run}: only the managed line types of PROTOCOL.md §10.3 (no M6 engine lines)`, unknown.length === 0, unknown.length ? `unexpected: ${unknown.join(', ')}` : types.join(', '));
  if (token) {
    const leaked = [proc.stdoutText.includes(token) && 'stdout', proc.stderrText.includes(token) && 'stderr'].filter(Boolean);
    record(`run ${run}: the token is on neither stdout nor stderr`, leaked.length === 0, leaked.length ? `found on ${leaked.join(' and ')}` : `${proc.stderrText.length} bytes of log checked`);
  }
}

async function runOne(WebSocket, exe, base, home, data, opts) {
  const started = await startDoor(exe, 1, base, home, data, opts);
  if (!started) return null;
  const { proc, ready } = started;
  const port = ready.port;
  let token = null;
  try {
    // 1. pair line, config.json
    const pair = await proc.waitLine((l) => l.t === 'pair', 10_000, '{"t":"pair"}').catch((err) => err);
    const pairOk = !(pair instanceof Error) && new RegExp(`^http://(127\\.0\\.0\\.1|localhost|\\[::1\\]):${port}/pair$`).test(pair.url || '');
    record('run 1: pair line with a loopback URL', pairOk, pair instanceof Error ? pair.message : pair.url);
    const relay = await proc.waitLine((l) => l.t === 'relay', 10_000, '{"t":"relay"}').catch(() => null);
    record('run 1: relay line (no relay.json: off)', !!relay && relay.state === 'off', relay ? JSON.stringify(relay) : 'none within 10 s', { soft: true });
    let config = null;
    try {
      config = readConfig(home);
    } catch (err) {
      record('run 1: the door wrote config.json', false, err.message);
    }
    if (config) {
      token = typeof config.token === 'string' && config.token.length >= 16 ? config.token : null;
      record('run 1: the door wrote config.json with a token and the ready machineId', !!token && config.machineId === ready.machineId, `token ${token ? 'present' : 'missing'}, machineId ${config.machineId}`);
    }
    try {
      const conf = JSON.parse(readFileSync(join(DESKTOP, 'src-tauri', 'tauri.conf.json'), 'utf8'));
      record('run 1: ready version = the app version (tauri.conf.json)', ready.version === conf.version, `ready ${ready.version}, tauri.conf.json ${conf.version}`, { soft: true });
    } catch {
      /* informational only */
    }

    // 2. /healthz
    const health = await httpRequest(port, '/healthz').catch((err) => err);
    if (health instanceof Error) record('run 1: GET /healthz', false, health.message);
    else {
      let body = null;
      try {
        body = JSON.parse(health.body);
      } catch {
        /* not JSON */
      }
      record('run 1: GET /healthz is 200 {"ok":true,"version"} with the ready version', health.status === 200 && body?.ok === true && body?.version === ready.version, `${health.status} ${health.body.slice(0, 120)}`);
    }

    // 5. /pair: loopback only
    const remote = await httpRequest(port, '/pair', { Host: `${REMOTE_HOST}:${port}` }).catch((err) => err);
    record(`run 1: GET /pair with Host ${REMOTE_HOST}:<port> is 404`, !(remote instanceof Error) && remote.status === 404, remote instanceof Error ? remote.message : `${remote.status}`);
    const local = await httpRequest(port, '/pair', { Host: `127.0.0.1:${port}` }).catch((err) => err);
    record('run 1: GET /pair with Host 127.0.0.1:<port> is 200 (the pairing page)', !(local instanceof Error) && local.status === 200 && /text\/html/i.test(local.headers['content-type'] || ''), local instanceof Error ? local.message : `${local.status} ${local.headers['content-type'] || ''}`);

    // 6. statics
    const index = await httpRequest(port, '/').catch((err) => err);
    record('run 1: GET / is the PWA (index.html)', !(index instanceof Error) && index.status === 200 && /text\/html/i.test(index.headers['content-type'] || '') && /<html/i.test(index.body), index instanceof Error ? index.message : `${index.status} ${index.headers['content-type'] || ''}, ${index.body.length} bytes`);
    const manifest = await httpRequest(port, '/manifest.webmanifest').catch((err) => err);
    const etag = manifest instanceof Error ? null : manifest.headers.etag;
    record('run 1: GET /manifest.webmanifest is 200 with an ETag', !(manifest instanceof Error) && manifest.status === 200 && !!etag, manifest instanceof Error ? manifest.message : `${manifest.status}, ETag ${etag ?? 'none'}`);
    if (etag) {
      const again = await httpRequest(port, '/manifest.webmanifest', { 'If-None-Match': etag }).catch((err) => err);
      record('run 1: If-None-Match with that ETag is 304', !(again instanceof Error) && again.status === 304 && again.body.length === 0, again instanceof Error ? again.message : `${again.status}, ${again.body.length} bytes`);
    }

    if (!token) return { proc, ready, token };

    // 3./7./8. /ws
    const ws = await openSocket(WebSocket, port, '/ws').catch((err) => err);
    if (ws instanceof Error) record('run 1: /ws auth with the config.json token', false, ws.message);
    else {
      try {
        const auth = await ws.call('auth', { token, client: 'pwa' }).catch((err) => ({ ok: false, e: err.message }));
        record('run 1: /ws auth with the config.json token: ok, machineId = ready', auth.ok === true && auth.r?.machineId === ready.machineId, auth.ok ? `machineId ${auth.r?.machineId}, protocol ${auth.r?.protocol ?? '?'}` : `${auth.e}`);
        if (auth.ok) {
          const list = await ws.call('pty.list').catch((err) => ({ ok: false, e: err.message }));
          record('run 1: pty.list answers with an array', list.ok === true && Array.isArray(list.r), list.ok ? `${list.r?.length} terminal(s)` : `${list.code ?? ''} ${list.e}`);
          const info = await ws.call('sys.info', {}, SYSINFO_TIMEOUT_MS).catch((err) => ({ ok: false, e: err.message }));
          if (!info.ok || !info.r) record('run 1: sys.info answers', false, `${info.code ?? ''} ${info.e ?? 'no result'}`);
          else {
            const r = info.r;
            record('run 1: sys.info answers', typeof r.hostname === 'string' && r.hostname.length > 0, `${r.hostname}, ${r.os}, ${r.cpuCount} CPU(s)`);
            if (IS_WIN) {
              const batteryOk = 'battery' in r && (r.battery === null || typeof r.battery?.percent === 'number');
              record('run 1: sys.info has the helper-backed battery and monitors (Windows, resources/helper)', batteryOk && Array.isArray(r.monitors) && r.monitors.length >= 1, `battery ${JSON.stringify(r.battery)}, ${r.monitors?.length ?? 0} monitor(s)`);
            } else {
              record('run 1: sys.info without a helper (macOS: battery null, no monitors)', r.battery === null && Array.isArray(r.monitors) && r.monitors.length === 0, `battery ${JSON.stringify(r.battery)}, monitors ${JSON.stringify(r.monitors)}`);
            }
          }
        }
      } finally {
        await ws.close();
      }
    }

    // 4. /vscode: the door proves first
    const vs = await openSocket(WebSocket, port, '/vscode').catch((err) => err);
    if (vs instanceof Error) record('run 1: /vscode hello.challenge', false, vs.message);
    else {
      try {
        const cn = b64url(randomBytes(32));
        const ch = await vs.call('hello.challenge', { nonce: cn }).catch((err) => ({ ok: false, e: err.message }));
        const sn = ch.r?.nonce;
        const snOk = typeof sn === 'string' && /^[A-Za-z0-9_-]{22,128}$/.test(sn);
        const agentOk = ch.ok === true && snOk && sameText(ch.r?.proof, proof(token, 'termpocket-agent', cn, sn));
        record('run 1: /vscode hello.challenge: proof = HMAC(token, "termpocket-agent\\n"+cn+"\\n"+sn)', agentOk, ch.ok ? `nonce ${snOk ? 'ok' : JSON.stringify(sn)}, proof ${agentOk ? 'matches' : 'does not match'}` : `${ch.e}`);
        if (agentOk) {
          const hello = await vs
            .call('hello', { proof: proof(token, 'termpocket-ext', sn, cn), windowId: randomUUID(), name: 'smoke-door', folders: [], vscodeVersion: '0.0.0', pid: process.pid })
            .catch((err) => ({ ok: false, e: err.message }));
          record('run 1: /vscode hello with the extension proof: ok', hello.ok === true && hello.r?.version === ready.version, hello.ok ? `version ${hello.r?.version}` : `${hello.e}`);
        }
      } finally {
        await vs.close();
      }
    }
  } catch (err) {
    record('run 1', false, `${err.stack || err.message}\n${proc.tail()}`);
  }
  return { proc, ready, token };
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const { WebSocket } = loadWs();
  console.log(`smoke-door: ${opts.exe} (web ${opts.web}, helper ${opts.helper})`);
  const webOk = existsSync(join(opts.web, 'index.html')) && statSync(join(opts.web, 'index.html')).isFile();
  if (!record('the staged web app has index.html', webOk, webOk ? opts.web : `${opts.web}: run npm run stage:resources first`)) return;
  if (!record('the staged helper folder exists', existsSync(opts.helper) && statSync(opts.helper).isDirectory(), opts.helper)) return;

  const base = mkdtempSync(join(os.tmpdir(), 'tp-smoke-door-'));
  const home = join(base, 'home');
  const data = join(base, 'data');
  let proc = null;
  try {
    await checkUsage(opts.exe, base);

    // ---- run 1 ----
    const one = await runOne(WebSocket, opts.exe, base, home, data, opts);
    if (!one) return;
    proc = one.proc;
    const tailscale = await proc.waitLine((l) => l.t === 'tailscale', 15_000, '{"t":"tailscale"}').catch(() => null);
    record('run 1: tailscale line', !!tailscale, tailscale ? JSON.stringify(tailscale) : 'none within 15 s', { soft: true });
    await stopDoor(proc, 1, 'stdin');
    checkStreams(proc, 1, one.token);
    record('run 1: no terminal host was started (no --ptyd)', !existsSync(join(home, 'ptyhost.json')), existsSync(join(home, 'ptyhost.json')) ? 'ptyhost.json in the test home' : 'none');
    proc = null;

    // ---- run 2: same home, the web folder from TERMPOCKET_WEB_DIR, the other way to stop ----
    const two = await startDoor(opts.exe, 2, base, home, data, opts, { webFromEnv: true });
    if (!two) return;
    proc = two.proc;
    record('run 2: the machineId is stable across restarts', two.ready.machineId === one.ready.machineId, `${two.ready.machineId} (run 1: ${one.ready.machineId})`);
    const health = await httpRequest(two.ready.port, '/healthz').catch((err) => err);
    record('run 2: GET /healthz', !(health instanceof Error) && health.status === 200, health instanceof Error ? health.message : `${health.status}`);
    const index = await httpRequest(two.ready.port, '/').catch((err) => err);
    record('run 2: without --web-root, TERMPOCKET_WEB_DIR serves the PWA (GET / is index.html)', !(index instanceof Error) && index.status === 200 && /<html/i.test(index.body), index instanceof Error ? index.message : `${index.status}, ${index.body.length} bytes`);
    await stopDoor(proc, 2, IS_WIN ? 'stdin' : 'sigterm');
    checkStreams(proc, 2, one.token);
    proc = null;
  } finally {
    proc?.kill();
    await removeDir(base);
  }
}

main()
  .then(() => process.exit(summary() ? 0 : 1))
  .catch((err) => {
    record('smoke-door', false, err.stack || String(err));
    summary();
    process.exit(1);
  });
