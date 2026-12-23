#!/usr/bin/env node
// Black-box smoke test of the staged engine (apps/desktop/resources/engine/, see
// stage-resources.mjs), run in CI on each OS before the app is built:
//
//   node apps/desktop/scripts/smoke-engine.mjs [--engine <dir>] [--pty-gate auto|strict|warn]
//
//   1. layout: node(.exe), agent/, web/, VERSION, and every file matches MANIFEST.sha256;
//   2. PTY gate, direct: the bundled Node loads @lydell/node-pty from the staged node_modules and
//      runs a shell in a pseudo-terminal (on macOS: the darwin prebuild and its spawn-helper);
//   3. engine run 1: `node agent/src/index.js --managed` with a temporary TERMPOCKET_HOME and a free
//      TERMPOCKET_PORT. It must print {"t":"ready"} (JSON lines only on stdout), answer /healthz,
//      accept the token from config.json on /ws (auth result carries the same machineId) and list
//      terminals; PTY gate, engine: a terminal created with pty.create prints a marker. Then stdin
//      is closed and the engine must exit with code 0;
//   4. engine run 2, same home: same machineId, the terminal from run 1 is still listed (terminals
//      outlive the engine), then SIGTERM (macOS) / stdin close (Windows) must exit with code 0;
//   5. cleanup: the terminals host of the temporary home is shut down, the home deleted.
//
// The PTY checks are the macOS PTY gate: with --pty-gate auto (default) a failure on macOS is a
// warning, not a failed build (the Mac app then ships as editor and client only until M5, and the UI
// says so); elsewhere it fails the run. Results go to stdout and, in GitHub Actions, to the job
// summary. Exit code 1 when a required check failed.
//
// Node built-ins only (ws is loaded from the staged engine's node_modules).

import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import net from 'node:net';
import os from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { verifyManifest } from './engine-manifest.mjs';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const IS_WIN = process.platform === 'win32';
const GHA = !!process.env.GITHUB_ACTIONS;

const args = process.argv.slice(2);
const optValue = (name, def) => {
  const i = args.indexOf(name);
  return i >= 0 && i + 1 < args.length ? args[i + 1] : def;
};
const ENGINE = resolve(optValue('--engine', join(DESKTOP, 'resources', 'engine')));
const PTY_GATE = optValue('--pty-gate', 'auto');
if (!['auto', 'strict', 'warn'].includes(PTY_GATE)) {
  console.error(`smoke-engine: --pty-gate must be auto, strict or warn (got ${PTY_GATE})`);
  process.exit(2);
}
/** PTY failures fail the run unless this is macOS under "auto", or "warn". */
const PTY_SOFT = PTY_GATE === 'warn' || (PTY_GATE === 'auto' && process.platform === 'darwin');

const NODE = join(ENGINE, IS_WIN ? 'node.exe' : 'node');
const AGENT = join(ENGINE, 'agent');
const READY_TIMEOUT_MS = 60_000;
const EXIT_TIMEOUT_MS = 15_000;

// ------------------------------------------------------------------------------------------------
// Results
// ------------------------------------------------------------------------------------------------

/** {name, ok, soft, detail} */
const results = [];
/**
 * Set when the direct PTY gate failed and PTY failures are warnings (macOS): the engine imports
 * node-pty at start, so its own checks cannot pass either and are reported as warnings too.
 */
let softAll = false;
function record(name, ok, detail = '', { soft = false } = {}) {
  soft = soft || softAll;
  results.push({ name, ok, soft, detail: String(detail) });
  const mark = ok ? 'PASS' : soft ? 'WARN' : 'FAIL';
  console.log(`[${mark}] ${name}${detail ? ` - ${detail}` : ''}`);
  if (!ok && GHA) console.log(`::${soft ? 'warning' : 'error'}::smoke-engine: ${name}: ${String(detail).replace(/\r?\n/g, ' ')}`);
  return ok;
}
const recordPty = (name, ok, detail) => record(name, ok, detail, { soft: PTY_SOFT });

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

function freePort() {
  return new Promise((resolvePort, reject) => {
    const srv = net.createServer();
    srv.once('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolvePort(port));
    });
  });
}

function httpGet(port, path) {
  return new Promise((resolveGet, reject) => {
    const req = http.get({ host: '127.0.0.1', port, path, timeout: 10_000 }, (res) => {
      const chunks = [];
      res.on('data', (c) => chunks.push(c));
      res.on('end', () => resolveGet({ status: res.statusCode, body: Buffer.concat(chunks).toString('utf8') }));
    });
    req.on('timeout', () => req.destroy(new Error('timeout')));
    req.on('error', reject);
  });
}

// ------------------------------------------------------------------------------------------------
// Shell commands that print a marker without the marker appearing in the command itself (a
// terminal title or echo of the command line must not count as output).
// ------------------------------------------------------------------------------------------------

function markerCommand(tag, holdSeconds) {
  if (IS_WIN) {
    const hold = holdSeconds ? ` & ping -n ${holdSeconds + 1} 127.0.0.1 >nul` : '';
    return { shell: process.env.ComSpec || 'cmd.exe', args: ['/d', '/c', `echo TP_${tag}_%OS%${hold}`], marker: `TP_${tag}_Windows_NT` };
  }
  const hold = holdSeconds ? `; sleep ${holdSeconds}` : '';
  return { shell: '/bin/sh', args: ['-c', `printf 'TP_${tag}_%s\\n' OK${hold}`], marker: `TP_${tag}_OK` };
}

// ------------------------------------------------------------------------------------------------
// 1. Layout and manifest
// ------------------------------------------------------------------------------------------------

function checkLayout() {
  const want = [NODE, join(AGENT, 'src', 'index.js'), join(AGENT, 'package.json'), join(AGENT, 'node_modules', 'ws'), join(AGENT, 'node_modules', '@lydell', 'node-pty'), join(ENGINE, 'web', 'index.html'), join(ENGINE, 'web', 'vendor', 'xterm.js'), join(ENGINE, 'VERSION')];
  const missing = want.filter((f) => !existsSync(f));
  if (!record('layout', missing.length === 0, missing.length ? `missing: ${missing.join(', ')}` : ENGINE)) return false;
  const problems = verifyManifest(ENGINE);
  record('MANIFEST.sha256', problems.length === 0, problems.length ? problems.slice(0, 5).join('; ') : 'every file matches');
  const version = readFileSync(join(ENGINE, 'VERSION'), 'utf8').trim();
  record('VERSION', /^\d+\.\d+\.\d+/.test(version), version);
  const node = spawnSync(NODE, ['-p', 'process.version + " " + process.platform + "-" + process.arch'], { encoding: 'utf8' });
  return record('bundled node runs', node.status === 0, (node.stdout || node.stderr || node.error?.message || '').trim());
}

// ------------------------------------------------------------------------------------------------
// 2. PTY gate, direct (bundled Node + staged node-pty, no engine)
// ------------------------------------------------------------------------------------------------

function ptyDirect() {
  const { shell, args: shellArgs, marker } = markerCommand('PTY', 0);
  const script = `
    const pty = require('@lydell/node-pty');
    const p = pty.spawn(${JSON.stringify(shell)}, ${JSON.stringify(shellArgs)}, { cols: 80, rows: 24, cwd: process.cwd(), env: process.env });
    let out = '';
    p.onData((d) => { out += d; });
    const done = (code, why) => { (code ? console.error : console.log)(why + ' output=' + JSON.stringify(out.slice(-300))); process.exit(code); };
    p.onExit((e) => setTimeout(() => out.includes(${JSON.stringify(marker)}) ? done(0, 'exit ' + e.exitCode) : done(1, 'no marker, exit ' + e.exitCode), 300));
    setTimeout(() => out.includes(${JSON.stringify(marker)}) ? done(0, 'marker seen (no exit event)') : done(2, 'timeout'), 20000);
  `;
  const r = spawnSync(NODE, ['-e', script], { cwd: AGENT, encoding: 'utf8', timeout: 30_000 });
  const detail = `${(r.stdout || '').trim()} ${(r.stderr || '').trim().split('\n').slice(-3).join(' | ')} ${r.error?.message || ''}`.trim();
  return recordPty('PTY gate: node-pty spawn (bundled node)', r.status === 0, detail);
}

// ------------------------------------------------------------------------------------------------
// 3./4. The engine in --managed mode
// ------------------------------------------------------------------------------------------------

class Engine {
  constructor(home, port) {
    this.lines = []; // parsed {"t":...} objects from stdout
    this.junk = []; // stdout lines that are not JSON objects with "t"
    this.stderr = [];
    this.waiters = new Set();
    const env = { ...process.env };
    for (const k of Object.keys(env)) if (/^(TERMPOCKET|VSCONTROL)_/i.test(k)) delete env[k];
    env.TERMPOCKET_HOME = home;
    env.TERMPOCKET_PORT = String(port);
    this.child = spawn(NODE, [join(AGENT, 'src', 'index.js'), '--managed'], { cwd: AGENT, env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
    this.exited = new Promise((r) => this.child.once('exit', (code, signal) => r({ code, signal })));
    this.child.once('error', (err) => this.stderr.push(`spawn error: ${err.message}`));
    let buf = '';
    this.child.stdout.setEncoding('utf8');
    this.child.stdout.on('data', (chunk) => {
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
        if (msg && typeof msg === 'object' && typeof msg.t === 'string') {
          this.lines.push(msg);
          for (const w of [...this.waiters]) w();
        } else this.junk.push(line);
      }
    });
    let ebuf = '';
    this.child.stderr.setEncoding('utf8');
    this.child.stderr.on('data', (chunk) => {
      ebuf += chunk;
      const parts = ebuf.split('\n');
      ebuf = parts.pop();
      this.stderr.push(...parts);
      if (this.stderr.length > 400) this.stderr.splice(0, this.stderr.length - 400);
    });
    this.exited.then(() => {
      for (const w of [...this.waiters]) w();
    });
  }

  /** First stdout status line matching `pred` (waits up to `ms`); rejects if the engine exits. */
  waitLine(pred, ms, what) {
    return withTimeout(
      new Promise((resolveLine, reject) => {
        const check = () => {
          const hit = this.lines.find(pred);
          if (hit) {
            this.waiters.delete(check);
            resolveLine(hit);
          } else if (this.child.exitCode !== null || this.child.signalCode !== null) {
            this.waiters.delete(check);
            reject(new Error(`engine exited (code ${this.child.exitCode}, signal ${this.child.signalCode}) before ${what}`));
          }
        };
        this.waiters.add(check);
        check();
      }),
      ms,
      what,
    );
  }

  async waitExit(ms) {
    try {
      return await withTimeout(this.exited, ms, 'engine exit');
    } catch {
      return null;
    }
  }

  kill() {
    if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill('SIGKILL');
  }

  tail(n = 40) {
    return this.stderr.slice(-n).join('\n');
  }
}

/** Minimal /ws client: {t:'req', id, m, p} -> {t:'res', id, ok, r|e}; events {t:'evt', ev, p}. */
async function openWs(port) {
  const { WebSocket } = createRequire(join(AGENT, 'package.json'))('ws');
  const ws = new WebSocket(`ws://127.0.0.1:${port}/ws`);
  await withTimeout(new Promise((r, j) => (ws.once('open', r), ws.once('error', j))), 10_000, '/ws open');
  let nextId = 1;
  const pending = new Map();
  const events = [];
  const listeners = new Set();
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let msg;
    try {
      msg = JSON.parse(String(data));
    } catch {
      return;
    }
    if (msg.t === 'res' && pending.has(msg.id)) {
      const p = pending.get(msg.id);
      pending.delete(msg.id);
      msg.ok ? p.resolve(msg.r) : p.reject(new Error(msg.e || 'error'));
    } else if (msg.t === 'evt') {
      events.push(msg);
      for (const l of [...listeners]) l(msg);
    }
  });
  ws.on('close', () => {
    for (const p of pending.values()) p.reject(new Error('socket closed'));
    pending.clear();
  });
  return {
    events,
    listeners,
    request(m, p = {}, ms = 20_000) {
      const id = nextId++;
      return withTimeout(
        new Promise((resolveReq, reject) => {
          pending.set(id, { resolve: resolveReq, reject });
          ws.send(JSON.stringify({ t: 'req', id, m, p }));
        }),
        ms,
        m,
      );
    },
    close() {
      return new Promise((r) => {
        if (ws.readyState === ws.CLOSED) return r();
        ws.once('close', r);
        ws.close();
        setTimeout(r, 2000);
      });
    },
  };
}

function readToken(home) {
  return JSON.parse(readFileSync(join(home, 'config.json'), 'utf8').replace(/^\uFEFF/, '')).token;
}

/** Start the engine, wait for ready and check the status protocol; returns {engine, ready} or null. */
async function startEngine(home, port, run) {
  const engine = new Engine(home, port);
  let ready;
  try {
    ready = await engine.waitLine((l) => l.t === 'ready' || l.t === 'fatal', READY_TIMEOUT_MS, '{"t":"ready"}');
  } catch (err) {
    record(`run ${run}: ready line`, false, `${err.message}\n${engine.tail()}`);
    engine.kill();
    return null;
  }
  if (ready.t === 'fatal') {
    record(`run ${run}: ready line`, false, `fatal: ${ready.message}\n${engine.tail()}`);
    await engine.waitExit(EXIT_TIMEOUT_MS);
    engine.kill();
    return null;
  }
  const okShape = typeof ready.machineId === 'string' && ready.machineId.length >= 10 && ready.port === port && typeof ready.version === 'string';
  record(`run ${run}: ready line`, okShape, JSON.stringify(ready));
  return { engine, ready };
}

/** Stop and check the exit; `how` is 'stdin' or 'sigterm'. */
async function stopEngine(engine, run, how) {
  if (how === 'sigterm') engine.child.kill('SIGTERM');
  else engine.child.stdin.end();
  const exit = await engine.waitExit(EXIT_TIMEOUT_MS);
  const label = `run ${run}: exits on ${how === 'sigterm' ? 'SIGTERM' : 'stdin EOF'}`;
  if (!exit) {
    record(label, false, `still running after ${EXIT_TIMEOUT_MS} ms\n${engine.tail()}`);
    engine.kill();
    return;
  }
  record(label, exit.code === 0, `code ${exit.code}, signal ${exit.signal}${exit.code === 0 ? '' : `\n${engine.tail()}`}`);
  record(`run ${run}: stdout carries JSON status lines only`, engine.junk.length === 0, engine.junk.length ? `${engine.junk.length} other line(s), first: ${engine.junk[0].slice(0, 200)}` : `${engine.lines.length} line(s)`);
}

async function runEngine() {
  const home = mkdtempSync(join(os.tmpdir(), 'tp-smoke-'));
  const port = await freePort();
  let machineId = null;
  let keptPty = null; // terminal id created in run 1, expected again in run 2
  try {
    // ---- run 1 ----
    const one = await startEngine(home, port, 1);
    if (!one) return;
    const { engine } = one;
    machineId = one.ready.machineId;
    try {
      const health = await httpGet(port, '/healthz');
      record('run 1: GET /healthz', health.status === 200, `${health.status} ${health.body.slice(0, 120)}`);

      const pair = await engine.waitLine((l) => l.t === 'pair', 10_000, '{"t":"pair"}').catch(() => null);
      record('run 1: pair line', !!pair && /^http:\/\/(127\.0\.0\.1|localhost)(:\d+)?\/pair/.test(pair.url || ''), pair ? pair.url : 'none within 10 s', { soft: true });
      const relay = await engine.waitLine((l) => l.t === 'relay', 10_000, '{"t":"relay"}').catch(() => null);
      record('run 1: relay line (no relay.json: off)', !!relay && relay.state === 'off', relay ? JSON.stringify(relay) : 'none within 10 s', { soft: true });

      const ws = await openWs(port);
      try {
        const auth = await ws.request('auth', { token: readToken(home), client: 'smoke' });
        record('run 1: /ws auth with the config.json token', !!auth, `protocol ${auth?.protocol ?? '?'}`);
        record('run 1: auth result machineId = ready machineId', auth?.machineId === machineId, `auth ${auth?.machineId}, ready ${machineId}`);
        const list = await ws.request('pty.list');
        record('run 1: pty.list', Array.isArray(list), Array.isArray(list) ? `${list.length} terminal(s)` : JSON.stringify(list));

        // PTY gate through the engine: create, attach, read the marker; keep it for run 2.
        const { shell, args: shellArgs, marker } = markerCommand('ENGINE', 90);
        try {
          const s = await ws.request('pty.create', { shell, args: shellArgs, cwd: home, cols: 80, rows: 24, title: 'smoke' }, 30_000);
          keptPty = s.id;
          let out = '';
          const seen = new Promise((resolveSeen) => {
            const check = (msg) => {
              if (msg.ev === 'pty.data' && msg.p?.id === s.id) out += msg.p.d;
              if (out.includes(marker)) {
                ws.listeners.delete(check);
                resolveSeen(true);
              }
            };
            ws.listeners.add(check);
          });
          const att = await ws.request('pty.attach', { id: s.id });
          out += att?.buffer || '';
          for (const l of [...ws.listeners]) l({});
          await withTimeout(seen, 20_000, 'terminal output').catch(() => null);
          recordPty('PTY gate: pty.create through the engine', out.includes(marker), `${s.id} ${JSON.stringify(out.slice(-160))}`);
        } catch (err) {
          recordPty('PTY gate: pty.create through the engine', false, err.message);
        }
      } finally {
        await ws.close();
      }
    } catch (err) {
      record('run 1', false, `${err.message}\n${engine.tail()}`);
    }
    await stopEngine(engine, 1, 'stdin');

    // ---- run 2: same home ----
    const two = await startEngine(home, port, 2);
    if (!two) return;
    record('run 2: machineId is stable across restarts', two.ready.machineId === machineId, `${two.ready.machineId} (run 1: ${machineId})`);
    try {
      const ws = await openWs(port);
      try {
        await ws.request('auth', { token: readToken(home), client: 'smoke' });
        const list = await ws.request('pty.list');
        if (keptPty) {
          const alive = Array.isArray(list) && list.some((s) => s.id === keptPty);
          recordPty('terminal from run 1 survives the engine restart', alive, `${keptPty} in [${(list || []).map((s) => s.id).join(', ')}]`);
          await ws.request('pty.kill', { id: keptPty }).catch(() => {});
        }
      } finally {
        await ws.close();
      }
    } catch (err) {
      record('run 2', false, `${err.message}\n${two.engine.tail()}`);
    }
    await stopEngine(two.engine, 2, IS_WIN ? 'stdin' : 'sigterm');
  } finally {
    await cleanup(home);
  }
}

/** End the temporary home's terminals host (it outlives the engine by design), delete the home. */
async function cleanup(home) {
  try {
    const client = await import(pathToFileURL(join(AGENT, 'src', 'ptyhostClient.js')).href);
    const pipe = client.defaultPipeName(home); // the name the engine used (no TERMPOCKET_PTYHOST_PIPE)
    const stopped = await withTimeout(client.shutdownPtyHost({ pipe, configDir: home, timeoutMs: 5000 }), 10_000, 'ptyhost shutdown');
    console.log(`smoke-engine: terminals host of the test home ${stopped ? 'shut down' : 'was not running'}`);
  } catch (err) {
    console.log(`smoke-engine: terminals host shutdown: ${err.message}`);
    // Last resort: the pid the test home's own ptyhost.json names (only this test's host).
    try {
      const info = JSON.parse(readFileSync(join(home, 'ptyhost.json'), 'utf8').replace(/^\uFEFF/, ''));
      if (Number.isInteger(info?.pid) && info.pid > 0) process.kill(info.pid);
    } catch {
      /* gone already */
    }
  }
  for (let i = 0; i < 10; i++) {
    try {
      rmSync(home, { recursive: true, force: true });
      return;
    } catch {
      await delay(500);
    }
  }
  console.log(`smoke-engine: could not delete ${home}`);
}

// ------------------------------------------------------------------------------------------------

function summary() {
  const hard = results.filter((r) => !r.ok && !r.soft);
  const soft = results.filter((r) => !r.ok && r.soft);
  const ptyResults = results.filter((r) => r.name.startsWith('PTY gate') || r.name.startsWith('terminal from run 1'));
  const ptyOk = ptyResults.length > 0 && ptyResults.every((r) => r.ok);
  const where = `${process.platform}-${process.arch}`;
  const ptyLine = ptyOk
    ? `PTY gate: **pass** on ${where}: this build can host terminals.`
    : `PTY gate: **FAIL** on ${where}${PTY_SOFT ? ' (not fatal here)' : ''}: ${process.platform === 'darwin' ? 'the Mac build ships as editor and client only until M5 (termpocket-ptyd), and the app must say so.' : 'the engine cannot host terminals.'}`;
  console.log(`\nsmoke-engine: ${results.length - hard.length - soft.length}/${results.length} passed, ${hard.length} failed, ${soft.length} warning(s)`);
  console.log(ptyLine.replace(/\*\*/g, ''));
  if (process.env.GITHUB_STEP_SUMMARY) {
    const esc = (s) => s.replace(/\|/g, '\\|').replace(/\r?\n/g, '<br>').slice(0, 600);
    const rows = results.map((r) => `| ${r.ok ? 'pass' : r.soft ? 'warn' : '**FAIL**'} | ${esc(r.name)} | ${esc(r.detail)} |`);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [`### Engine smoke test (${where})`, '', ptyLine, '', '| Result | Check | Detail |', '|---|---|---|', ...rows, '', ''].join('\n'));
  }
  return hard.length === 0;
}

async function main() {
  console.log(`smoke-engine: ${ENGINE} (pty gate: ${PTY_GATE}${PTY_SOFT ? ', failures are warnings' : ''})`);
  if (checkLayout()) {
    if (!ptyDirect() && PTY_SOFT) softAll = true;
    await runEngine();
  }
  process.exit(summary() ? 0 : 1);
}

main().catch((err) => {
  record('smoke-engine', false, err.stack || String(err));
  summary();
  process.exit(1);
});
