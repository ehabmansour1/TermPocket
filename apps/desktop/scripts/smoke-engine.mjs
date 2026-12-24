#!/usr/bin/env node
// Black-box smoke test of the staged engine (apps/desktop/resources/engine/, see
// stage-resources.mjs), run in CI on each OS before the app is built:
//
//   node apps/desktop/scripts/smoke-engine.mjs [--engine <dir>] [--pty-gate auto|strict|warn]
//   node apps/desktop/scripts/smoke-engine.mjs --host <target/release/TermPocket(.exe)> [--engine <dir>]
//
//   1. layout: node(.exe), agent/, web/, VERSION, and every file matches MANIFEST.sha256;
//   2. PTY gate, direct: the bundled Node loads @lydell/node-pty from the staged node_modules and
//      runs a shell in a pseudo-terminal (on macOS: the darwin prebuild and its spawn-helper);
//   3. PTY gate, Node terminal host: the bundled Node runs agent/src/ptyhost.js (the cold fallback the
//      app launches when termpocket-ptyd cannot start, D3) on a test pipe with a temporary home; a v1
//      client spawns a shell, sees its marker, kills it, and shuts the host down;
//   4. engine run 1: `node agent/src/index.js --managed` with a temporary TERMPOCKET_HOME and a free
//      TERMPOCKET_PORT. It must print {"t":"ready"} (JSON lines only on stdout), answer /healthz,
//      accept the token from config.json on /ws (auth result carries the same machineId). Since M5 the
//      engine has no terminals of its own (they live in the app's termpocket-ptyd, reached through the
//      services pipe, which this test does not start): pty.list is [] and pty.create fails with E_NOSVC.
//      Then stdin is closed and the engine must exit with code 0, without having started any terminal host;
//   5. engine run 2, same home: same machineId, then SIGTERM (macOS) / stdin close (Windows) must exit 0;
//   6. cleanup: the temporary homes are deleted (the gate's host was shut down in step 3).
//
// The node-pty checks (2, 3) are the PTY gate of the fallback host: with --pty-gate auto (default) a
// failure on macOS is a warning, not a failed build (terminals there then depend on termpocket-ptyd
// alone); elsewhere it fails the run. Results go to stdout and, in GitHub Actions, to the job summary.
// Exit code 1 when a required check failed.
//
// --host (desktop app M6, m67-spec §12.2, review RC7): instead of the steps above, run the built app's hidden
// `engine` subcommand (`TermPocket engine --managed --home <tmp> --data <tmp> --engine-dir <engine>`: tp-services,
// the door in its Proxy mode, then the staged Node engine behind it) with a relay.json that points at a stand-in
// relay this script starts on 127.0.0.1, and check: a `ready` line; /healthz; /ws auth; exactly one
// `/agent?m=<machineId>` connection at the stand-in, WITHOUT Sec-WebSocket-Extensions (the door's Rust client,
// not Node's `ws`); a `relay` line `connected`; a phone socket opened through the stand-in reaches `auth`;
// stdin EOF → exit 0 within 10 s and the Node engine gone. Nothing else in CI runs that host glue.
//
// Node built-ins only (ws is loaded from the staged engine's node_modules).

import { spawn, spawnSync } from 'node:child_process';
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import { createRequire } from 'node:module';
import net from 'node:net';
import os from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { randomBytes } from 'node:crypto';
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
/** --host: the built app (TermPocket.exe / TermPocket), whose `engine` subcommand is checked instead. */
const HOST = optValue('--host', null) ? resolve(optValue('--host', null)) : null;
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
function record(name, ok, detail = '', { soft = false } = {}) {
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
  const want = [NODE, join(AGENT, 'src', 'index.js'), join(AGENT, 'src', 'ptyFacade.js'), join(AGENT, 'src', 'ptyhost.js'), join(AGENT, 'package.json'), join(AGENT, 'node_modules', 'ws'), join(AGENT, 'node_modules', '@lydell', 'node-pty'), join(ENGINE, 'web', 'index.html'), join(ENGINE, 'web', 'vendor', 'xterm.js'), join(ENGINE, 'VERSION')];
  const missing = want.filter((f) => !existsSync(f));
  if (!record('layout', missing.length === 0, missing.length ? `missing: ${missing.join(', ')}` : ENGINE)) return false;
  // M5: the engine never loads node-pty; its old PTY manager is gone from the bundle.
  record('layout: no agent/src/pty.js (M5)', !existsSync(join(AGENT, 'src', 'pty.js')), existsSync(join(AGENT, 'src', 'pty.js')) ? 'the pre-M5 PTY manager is still staged' : 'absent');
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
// 3. PTY gate, Node terminal host (the D3 fallback: bundled Node + agent/src/ptyhost.js + node-pty)
// ------------------------------------------------------------------------------------------------

/** A terminal-host pipe of this test only (never the app's or the old agent's). */
function testHostPipe() {
  const tag = `termpocket-ptyhost-smoke-${process.pid}-${randomBytes(4).toString('hex')}`;
  return IS_WIN ? `\\\\.\\pipe\\${tag}` : join(os.tmpdir(), `${tag}.sock`);
}

async function ptyHostGate() {
  const home = mkdtempSync(join(os.tmpdir(), 'tp-smoke-host-'));
  const pipe = testHostPipe();
  const client = await import(pathToFileURL(join(AGENT, 'src', 'ptyhostClient.js')).href);
  const host = spawn(NODE, [join(AGENT, 'src', 'ptyhost.js'), '--pipe', pipe, '--home', home, '--idle-ms', '60000'], { cwd: home, stdio: 'ignore', windowsHide: true });
  const hostExit = new Promise((r) => host.once('exit', (code) => r(code)));
  host.once('error', () => {});
  let t = null;
  try {
    // The host writes ptyhost.json after it listens; connect as soon as it does.
    const start = Date.now();
    for (;;) {
      try {
        t = await client.connectPtyHost({ pipe, configDir: home, timeoutMs: 3000 });
        break;
      } catch (err) {
        if (host.exitCode !== null) throw new Error(`the host exited with code ${host.exitCode}`);
        if (Date.now() - start > 20_000) throw err;
        await delay(200);
      }
    }
    recordPty('PTY gate: Node terminal host starts (bundled node + agent/src/ptyhost.js)', t.hello?.protocol === 1, `pid ${t.hello?.pid}, version ${t.hello?.version}`);
    const { shell, args: shellArgs, marker } = markerCommand('HOST', 30);
    let out = '';
    let sid = null;
    const seen = new Promise((resolveSeen) => {
      t.onEvent((e) => {
        if (e.ev === 'data' && e.sid === sid) out += e.d;
        if (out.includes(marker)) resolveSeen(true);
      });
    });
    const meta = await t.request('spawn', { shell, args: shellArgs, cwd: home, cols: 80, rows: 24, title: 'smoke' });
    sid = meta.id;
    const buf = await t.request('buffer', { sid });
    out += buf?.buffer || '';
    const ok = out.includes(marker) || (await withTimeout(seen, 20_000, 'terminal output').catch(() => false));
    recordPty('PTY gate: spawn and output through the Node terminal host', !!ok, `${sid} ${JSON.stringify(out.slice(-160))}`);
    await t.request('kill', { sid });
    const left = (await t.request('list')).sessions.filter((x) => x.id === sid);
    recordPty('PTY gate: kill through the Node terminal host', left.length === 0, left.length ? 'still listed' : 'removed');
  } catch (err) {
    recordPty('PTY gate: Node terminal host', false, err.message);
  } finally {
    t?.close();
    try {
      await withTimeout(client.shutdownPtyHost({ pipe, configDir: home, timeoutMs: 5000 }), 10_000, 'host shutdown');
    } catch {
      /* not running, or hung: killed below */
    }
    if ((await withTimeout(hostExit, 10_000, 'host exit').catch(() => null)) === null && host.exitCode === null) host.kill('SIGKILL');
    await removeDir(home);
  }
}

// ------------------------------------------------------------------------------------------------
// 4./5. The engine in --managed mode
// ------------------------------------------------------------------------------------------------

class Engine {
  /** `spawnSpec`: {file, args, cwd} (the host's engine subcommand); default: the staged Node engine. */
  constructor(home, port, spawnSpec = null) {
    this.lines = []; // parsed {"t":...} objects from stdout
    this.junk = []; // stdout lines that are not JSON objects with "t"
    this.stderr = [];
    this.waiters = new Set();
    const env = { ...process.env };
    for (const k of Object.keys(env)) if (/^(TERMPOCKET|VSCONTROL)_/i.test(k)) delete env[k];
    env.TERMPOCKET_HOME = home;
    env.TERMPOCKET_PORT = String(port);
    const sp = spawnSpec ?? { file: NODE, args: [join(AGENT, 'src', 'index.js'), '--managed'], cwd: AGENT };
    this.child = spawn(sp.file, sp.args, { cwd: sp.cwd, env, stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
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
      msg.ok ? p.resolve(msg.r) : p.reject(Object.assign(new Error(msg.e || 'error'), msg.code ? { code: msg.code } : {}));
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
        // M5 (D23): no terminals in the engine itself until the app's services connect.
        const list = await ws.request('pty.list').catch((err) => err);
        record('run 1: pty.list is [] (no services pipe)', Array.isArray(list) && list.length === 0, Array.isArray(list) ? `${list.length} terminal(s)` : String(list?.message ?? list));
        const created = await ws.request('pty.create', { cols: 80, rows: 24, cwd: home }, 30_000).then(
          (r) => ({ ok: true, r }),
          (err) => ({ ok: false, err }),
        );
        const noSvc = !created.ok && created.err.code === 'E_NOSVC' && /terminal host is reconnecting|terminals need the TermPocket app/.test(created.err.message);
        record('run 1: pty.create fails with E_NOSVC (no services pipe)', noSvc, created.ok ? `created ${created.r?.id}` : `${created.err.code ?? 'no code'}: ${created.err.message}`);
      } finally {
        await ws.close();
      }
    } catch (err) {
      record('run 1', false, `${err.message}\n${engine.tail()}`);
    }
    await stopEngine(engine, 1, 'stdin');
    record('run 1: the engine started no terminal host', !existsSync(join(home, 'ptyhost.json')), existsSync(join(home, 'ptyhost.json')) ? 'ptyhost.json in the test home' : 'no ptyhost.json');

    // ---- run 2: same home ----
    const two = await startEngine(home, port, 2);
    if (!two) return;
    record('run 2: machineId is stable across restarts', two.ready.machineId === machineId, `${two.ready.machineId} (run 1: ${machineId})`);
    try {
      const ws = await openWs(port);
      try {
        await ws.request('auth', { token: readToken(home), client: 'smoke' });
        const list = await ws.request('pty.list');
        record('run 2: pty.list is []', Array.isArray(list) && list.length === 0, JSON.stringify(list).slice(0, 120));
      } finally {
        await ws.close();
      }
    } catch (err) {
      record('run 2', false, `${err.message}\n${two.engine.tail()}`);
    }
    await stopEngine(two.engine, 2, IS_WIN ? 'stdin' : 'sigterm');
  } finally {
    await removeDir(home);
  }
}

/** Delete a temporary folder (Windows may hold a handle for a moment). */
async function removeDir(dir) {
  for (let i = 0; i < 10; i++) {
    try {
      rmSync(dir, { recursive: true, force: true });
      return;
    } catch {
      await delay(500);
    }
  }
  console.log(`smoke-engine: could not delete ${dir}`);
}

// ------------------------------------------------------------------------------------------------
// --host: the app's engine subcommand with the door (M6)
// ------------------------------------------------------------------------------------------------

/**
 * A stand-in relay on 127.0.0.1 (PROTOCOL.md §10.14): records the /agent upgrades (path, headers), says hello
 * (relay 1.2, multi), answers pings, and opens one phone session on request. {url, port, key, agents, phone(id)}.
 */
async function startStandInRelay() {
  const { WebSocketServer } = createRequire(join(AGENT, 'package.json'))('ws');
  const key = randomBytes(32).toString('base64url');
  const agents = [];
  const datas = new Map();
  const wss = new WebSocketServer({ noServer: true, perMessageDeflate: true });
  const server = http.createServer((req, res) => {
    res.writeHead(404, { 'Content-Type': 'application/json' });
    res.end('{"ok":false}');
  });
  server.on('upgrade', (req, sock, head) => {
    const u = new URL(req.url, 'http://x');
    if (req.headers.authorization !== `Bearer ${key}` || (u.pathname !== '/agent' && u.pathname !== '/agent/data')) {
      sock.end('HTTP/1.1 401 Unauthorized\r\nConnection: close\r\nContent-Length: 0\r\n\r\n');
      return;
    }
    wss.handleUpgrade(req, sock, head, (ws) => {
      if (u.pathname === '/agent/data') {
        datas.set(u.searchParams.get('id'), ws);
        return;
      }
      const a = { ws, path: req.url, headers: req.headers, machine: u.searchParams.get('m') };
      agents.push(a);
      ws.on('message', (d) => {
        try {
          const m = JSON.parse(String(d));
          if (m.t === 'ping') ws.send(JSON.stringify({ t: 'pong', at: m.at }));
        } catch {
          /* ignore */
        }
      });
      ws.on('error', () => {});
      ws.send(JSON.stringify({ t: 'hello', relay: '1.2.0', multi: true, machine: a.machine, isDefault: true }));
    });
  });
  await new Promise((r) => server.listen(0, '127.0.0.1', r));
  const { port } = server.address();
  return {
    url: `ws://127.0.0.1:${port}`,
    http: `http://127.0.0.1:${port}`,
    key,
    agents,
    /** Open a phone session through agent `a`; resolves the data socket once the relay client opened it. */
    async phone(a) {
      const id = randomBytes(9).toString('base64url');
      a.ws.send(JSON.stringify({ t: 'open', id, ip: '203.0.113.7', ua: 'smoke' }));
      const end = Date.now() + 15_000;
      while (!datas.has(id)) {
        if (Date.now() > end) throw new Error('the relay client did not open the data socket');
        await delay(50);
      }
      return datas.get(id);
    },
    close() {
      for (const a of agents) a.ws.terminate();
      for (const d of datas.values()) d.terminate();
      return new Promise((r) => server.close(() => r()));
    },
  };
}

const pidAlive = (pid) => {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
};

async function runHost() {
  const base = mkdtempSync(join(os.tmpdir(), 'tp-smoke-host-'));
  const home = join(base, 'home');
  const data = join(base, 'data');
  const port = await freePort();
  const relay = await startStandInRelay();
  const machineId = `01SMOKEHOST${randomBytes(8).toString('hex').toUpperCase().slice(0, 15)}`;
  const token = randomBytes(32).toString('base64url');
  let engine = null;
  try {
    for (const d of [home, data]) mkdirSync(d, { recursive: true });
    writeFileSync(join(home, 'config.json'), `${JSON.stringify({ port, host: '127.0.0.1', token, machineId }, null, 2)}\n`);
    writeFileSync(join(home, 'relay.json'), `${JSON.stringify({ url: relay.url, key: relay.key }, null, 2)}\n`);
    const args = ['engine', '--managed', '--home', home, '--data', data, '--engine-dir', ENGINE];
    console.log(`smoke-engine --host: ${HOST} ${args.join(' ')}`);
    engine = new Engine(home, port, { file: HOST, args, cwd: base });
    const ready = await engine.waitLine((l) => l.t === 'ready' || l.t === 'fatal', READY_TIMEOUT_MS, '{"t":"ready"}').catch((err) => err);
    if (!record('host: ready line', ready && ready.t === 'ready' && ready.port === port, ready instanceof Error ? `${ready.message}\n${engine.tail()}` : JSON.stringify(ready))) return;
    record('host: ready machineId = config.json', ready.machineId === machineId, `${ready.machineId}`);
    const health = await httpGet(port, '/healthz');
    record('host: GET /healthz', health.status === 200, `${health.status} ${health.body.slice(0, 120)}`);
    const ws = await openWs(port);
    try {
      const auth = await ws.request('auth', { token, client: 'smoke' });
      record('host: /ws auth', auth?.machineId === machineId, `machineId ${auth?.machineId}`);
    } finally {
      await ws.close();
    }
    const line = await engine.waitLine((l) => l.t === 'relay' && l.state === 'connected', 30_000, '{"t":"relay","state":"connected"}').catch((err) => err);
    record('host: relay line connected', !(line instanceof Error), line instanceof Error ? `${line.message}\n${engine.tail()}` : JSON.stringify(line));
    await delay(3000);
    const mine = relay.agents.filter((a) => a.machine === machineId);
    record('host: exactly one /agent?m=<machineId> connection at the relay', mine.length === 1 && relay.agents.length === 1, `${relay.agents.length} connection(s): ${relay.agents.map((a) => a.path).join(', ')}`);
    const ext = mine.map((a) => a.headers['sec-websocket-extensions']).filter(Boolean);
    record('host: the control socket is the door\'s Rust client (no Sec-WebSocket-Extensions)', mine.length > 0 && ext.length === 0, ext.length ? `offered: ${ext.join('; ')} (Node ran the relay)` : 'none offered');
    if (mine.length) {
      const phone = await relay.phone(mine[0]).catch((err) => err);
      if (phone instanceof Error) record('host: a phone through the relay reaches auth', false, phone.message);
      else {
        const res = await withTimeout(
          new Promise((r) => {
            phone.on('message', (d, isBinary) => {
              if (isBinary) return;
              try {
                const m = JSON.parse(String(d));
                if (m.t === 'res' && m.id === 1) r(m);
              } catch {
                /* not JSON */
              }
            });
            const send = () => phone.send(JSON.stringify({ t: 'req', id: 1, m: 'auth', p: { token, client: 'smoke-phone' } }));
            if (phone.readyState === 1) send();
            else phone.once('open', send);
          }),
          15_000,
          'phone auth',
        ).catch((err) => ({ ok: false, e: err.message }));
        record('host: a phone through the relay reaches auth', res.ok === true && res.r?.machineId === machineId, JSON.stringify(res).slice(0, 200));
        phone.close();
      }
    }
    const st = await httpGet(port, '/status').catch(() => null);
    let nodePid = null;
    try {
      nodePid = JSON.parse(st?.body ?? '{}').pid ?? null;
    } catch {
      /* no status */
    }
    engine.child.stdin.end();
    const exit = await engine.waitExit(10_000);
    record('host: exits 0 on stdin EOF within 10 s', !!exit && exit.code === 0, exit ? `code ${exit.code}, signal ${exit.signal}` : `still running\n${engine.tail()}`);
    if (Number.isInteger(nodePid)) {
      const end = Date.now() + 5000;
      while (pidAlive(nodePid) && Date.now() < end) await delay(100);
      record('host: no Node engine left', !pidAlive(nodePid), `node pid ${nodePid}`);
    } else {
      record('host: no Node engine left', false, 'the engine pid was not in /status');
    }
    record('host: stdout carries JSON status lines only', engine.junk.length === 0, engine.junk.length ? `first: ${engine.junk[0].slice(0, 200)}` : `${engine.lines.length} line(s)`);
    record('host: the relay key is not on stdout', !JSON.stringify(engine.lines).includes(relay.key), '');
  } finally {
    engine?.kill();
    await relay.close();
    await removeDir(base);
  }
}

// ------------------------------------------------------------------------------------------------

function summary() {
  const hard = results.filter((r) => !r.ok && !r.soft);
  const soft = results.filter((r) => !r.ok && r.soft);
  const ptyResults = results.filter((r) => r.name.startsWith('PTY gate'));
  const ptyOk = ptyResults.length > 0 && ptyResults.every((r) => r.ok);
  const where = `${process.platform}-${process.arch}`;
  const ptyLine = ptyOk
    ? `PTY gate: **pass** on ${where}: the bundled node-pty and the Node fallback terminal host work.`
    : `PTY gate: **FAIL** on ${where}${PTY_SOFT ? ' (not fatal here)' : ''}: the Node fallback terminal host (D3) cannot run terminals on this build${process.platform === 'darwin' ? '; terminals depend on termpocket-ptyd alone' : ''}.`;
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
  if (HOST) {
    console.log(`smoke-engine --host: ${HOST} (engine ${ENGINE})`);
    await runHost();
    process.exit(summary() ? 0 : 1);
  }
  console.log(`smoke-engine: ${ENGINE} (pty gate: ${PTY_GATE}${PTY_SOFT ? ', failures are warnings' : ''})`);
  if (checkLayout()) {
    ptyDirect();
    await ptyHostGate();
    await runEngine();
  }
  process.exit(summary() ? 0 : 1);
}

main().catch((err) => {
  record('smoke-engine', false, err.stack || String(err));
  summary();
  process.exit(1);
});
