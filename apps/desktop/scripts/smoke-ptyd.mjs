#!/usr/bin/env node
// Black-box smoke test of the staged terminal host (apps/desktop/resources/ptyd/, see
// stage-ptyd.mjs), run in CI on each OS that can execute it:
//
//   node apps/desktop/scripts/smoke-ptyd.mjs [--bin <termpocket-ptyd(.exe)>]
//
//   1. layout: the binary, VERSION, MANIFEST.sha256 intact;
//   2. start: a launcher Node process starts ptyd detached with a temporary --home and --data (never
//      the user's folders; --no-adopt --no-legacy, so it cannot touch any other terminal host) and
//      exits; ptyd writes its info file and must still be running after its launcher is gone;
//   3. v1 (pipe protocol of agent/test/legacy/ptyhost.js): handshake, spawn a shell, a marker echoes, Ctrl+C
//      interrupts a running `ping` (Windows) / `sleep` (macOS) so the next command runs at once,
//      kill (`exit` follows, the session leaves the list);
//   4. v2: handshake with want 2 (ready.host.kind "ptyd"), spawn, `snapshot` (mode snapshot or raw),
//      kill;
//   4b. Windows: the bundled ConPTY (conpty.dll + OpenConsole.exe staged next to the binary): a program's
//      SGR 2 (faint) and `CSI ? 25 l` reach the client unchanged (the ConPTY of Windows 10 drops the first
//      and writes the second as `CSI 25 l`), the session says `conpty: "bundled"`, and its first output
//      comes at once (ptyd answers the ConPTY's start-up DA1 query, which is not in the output);
//   5. `shutdown` on this test's own pipe: replies true, the process exits; temp folders removed.
//
// Node built-ins only. Exit code 1 when a check failed. Results also go to the job summary.

import { spawn } from 'node:child_process';
import { createHmac, randomBytes } from 'node:crypto';
import { appendFileSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { verifyManifest } from './engine-manifest.mjs';

const DESKTOP = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const IS_WIN = process.platform === 'win32';
const GHA = !!process.env.GITHUB_ACTIONS;
const args = process.argv.slice(2);
const optValue = (name, def) => {
  const i = args.indexOf(name);
  return i >= 0 && i + 1 < args.length ? args[i + 1] : def;
};
const STAGED = join(DESKTOP, 'resources', 'ptyd');
const BIN = resolve(optValue('--bin', join(STAGED, IS_WIN ? 'termpocket-ptyd.exe' : 'termpocket-ptyd')));
const START_TIMEOUT_MS = 30_000;
const STEP_TIMEOUT_MS = 20_000;

// ------------------------------------------------------------------------------------------------
// Results
// ------------------------------------------------------------------------------------------------

const results = [];
function record(name, ok, detail = '') {
  results.push({ name, ok, detail: String(detail) });
  console.log(`[${ok ? 'PASS' : 'FAIL'}] ${name}${detail ? ` - ${detail}` : ''}`);
  if (!ok && GHA) console.log(`::error::smoke-ptyd: ${name}: ${String(detail).replace(/\r?\n/g, ' ')}`);
  return ok;
}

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

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err.code === 'EPERM';
  }
}

async function removeDir(dir) {
  for (let i = 0; i < 10; i++) {
    try {
      rmSync(dir, { recursive: true, force: true });
      return;
    } catch {
      await delay(500);
    }
  }
  console.log(`smoke-ptyd: could not delete ${dir}`);
}

// ------------------------------------------------------------------------------------------------
// Pipe client (agent/test/legacy/ptyhost.js handshake: HMAC-SHA256, base64url, labels below)
// ------------------------------------------------------------------------------------------------

const proof = (secret, label, a, b) => createHmac('sha256', secret).update(`${label}\n${a}\n${b}`).digest('base64url');

class Client {
  static async open(pipe, secret, want) {
    const c = new Client();
    await c.connect(pipe, secret, want);
    return c;
  }

  constructor() {
    this.sock = null;
    this.buf = '';
    this.inbox = [];
    this.waiters = new Set();
    this.pending = new Map();
    this.nextId = 1;
    this.events = [];
    this.closed = false;
  }

  connect(pipe, secret, want) {
    return withTimeout(
      new Promise((resolveConn, reject) => {
        const cn = randomBytes(32).toString('base64url');
        let stage = 'hello';
        this.sock = net.connect(pipe);
        this.sock.setEncoding('utf8');
        this.sock.once('error', reject);
        this.sock.on('close', () => {
          this.closed = true;
          for (const { reject: r } of this.pending.values()) r(new Error('connection closed'));
          this.pending.clear();
          for (const w of [...this.waiters]) w();
          if (stage !== 'ready') reject(new Error(`connection closed during the handshake (${stage})`));
        });
        this.sock.on('connect', () => {
          const hello = { op: 'hello', nonce: cn };
          if (want) hello.want = want;
          this.write(hello);
        });
        this.onMessage = (msg) => {
          if (stage === 'hello') {
            if (msg.t !== 'hello' || msg.proof !== proof(secret, 'termpocket-ptyhost', cn, msg.nonce)) {
              reject(new Error(`bad host hello: ${JSON.stringify(msg)}`));
              this.sock.destroy();
              return;
            }
            stage = 'auth';
            this.hello = msg;
            this.write({ op: 'auth', proof: proof(secret, 'termpocket-ptyclient', msg.nonce, cn) });
            return;
          }
          if (stage === 'auth') {
            if (msg.t !== 'ready') {
              reject(new Error(`expected ready, got ${JSON.stringify(msg)}`));
              return;
            }
            stage = 'ready';
            this.ready = msg;
            resolveConn();
            return;
          }
          if (msg.t === 'res' && this.pending.has(msg.id)) {
            const p = this.pending.get(msg.id);
            this.pending.delete(msg.id);
            if (msg.ok) p.resolve(msg.r);
            else p.reject(new Error(msg.e));
          } else if (msg.t === 'evt') {
            this.events.push(msg);
            for (const w of [...this.waiters]) w();
          }
        };
        this.sock.on('data', (chunk) => {
          this.buf += chunk;
          let i;
          while ((i = this.buf.indexOf('\n')) >= 0) {
            const line = this.buf.slice(0, i);
            this.buf = this.buf.slice(i + 1);
            if (!line.trim()) continue;
            this.onMessage(JSON.parse(line));
          }
        });
      }),
      STEP_TIMEOUT_MS,
      'handshake',
    );
  }

  write(obj) {
    this.sock.write(`${JSON.stringify(obj)}\n`);
  }

  request(op, params = {}) {
    const id = this.nextId++;
    return withTimeout(
      new Promise((resolveReq, reject) => {
        if (this.closed) return reject(new Error('connection closed'));
        this.pending.set(id, { resolve: resolveReq, reject });
        this.write({ id, op, ...params });
      }),
      STEP_TIMEOUT_MS,
      op,
    );
  }

  /** Output of `sid` so far (data events). */
  output(sid) {
    return this.events.filter((e) => e.ev === 'data' && e.sid === sid).map((e) => e.d).join('');
  }

  /** Resolves when `pred()` holds (checked on every event). */
  until(pred, ms, what) {
    return withTimeout(
      new Promise((resolveWait, reject) => {
        const check = () => {
          if (pred()) {
            this.waiters.delete(check);
            resolveWait();
          } else if (this.closed) {
            this.waiters.delete(check);
            reject(new Error(`connection closed before ${what}`));
          }
        };
        this.waiters.add(check);
        check();
      }),
      ms,
      what,
    ).catch((err) => {
      this.waiters.clear();
      throw err;
    });
  }

  close() {
    this.sock?.destroy();
  }
}

// ------------------------------------------------------------------------------------------------
// Shell commands whose output differs from the typed text (the echo of the input must not count).
// ------------------------------------------------------------------------------------------------

const SHELL = IS_WIN ? { shell: process.env.ComSpec || 'cmd.exe', args: ['/d', '/q'] } : { shell: '/bin/sh', args: [] };
const say = (word) => (IS_WIN ? `echo TP^_${word}\r` : `echo TP_''${word}\r`);
const shown = (word) => `TP_${word}`;
const LONG_RUNNING = IS_WIN ? 'ping -n 60 127.0.0.1\r' : 'sleep 60\r';

// ------------------------------------------------------------------------------------------------

function checkLayout() {
  const conpty = IS_WIN ? [join(STAGED, 'conpty.dll'), join(STAGED, 'OpenConsole.exe')] : [];
  const missing = [BIN, join(STAGED, 'VERSION'), join(STAGED, 'MANIFEST.sha256'), ...conpty].filter((f) => !existsSync(f));
  if (!record('layout', missing.length === 0, missing.length ? `missing: ${missing.join(', ')}` : STAGED)) return null;
  const problems = verifyManifest(STAGED);
  if (!record('manifest', problems.length === 0, problems.join('; ') || 'intact')) return null;
  return readFileSync(join(STAGED, 'VERSION'), 'utf8').trim();
}

/** Starts ptyd from a short-lived launcher process (as the host does); returns its pid. */
async function start(home, data, info) {
  const ptydArgs = ['serve', '--home', home, '--data', data, '--info', info, '--no-adopt', '--no-legacy', '--idle-ms', '120000'];
  const launcher = `const {spawn}=require('node:child_process');const [bin,a]=JSON.parse(process.argv[1]);const c=spawn(bin,a,{detached:true,stdio:'ignore',windowsHide:true,cwd:require('node:os').tmpdir()});c.unref();process.stdout.write(String(c.pid));`;
  const l = spawn(process.execPath, ['-e', launcher, JSON.stringify([BIN, ptydArgs])], { stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true });
  let out = '';
  let err = '';
  l.stdout.on('data', (c) => (out += c));
  l.stderr.on('data', (c) => (err += c));
  const code = await withTimeout(new Promise((r) => l.once('exit', r)), STEP_TIMEOUT_MS, 'launcher');
  const pid = Number(out.trim());
  if (code !== 0 || !Number.isInteger(pid) || pid <= 0) throw new Error(`launcher failed (${code}): ${err.trim()}`);
  const t0 = Date.now();
  while (!existsSync(info)) {
    if (!alive(pid)) throw new Error(`ptyd (pid ${pid}) exited before writing its info file`);
    if (Date.now() - t0 > START_TIMEOUT_MS) throw new Error('no info file after 30 s');
    await delay(100);
  }
  await delay(100);
  return pid;
}

async function v1(info) {
  const c = await Client.open(info.pipe, info.secret, 0);
  try {
    record('v1 handshake', c.hello.protocol === 1 && c.ready.protocol === 1 && Array.isArray(c.ready.sessions), `pid ${c.ready.pid}, version ${c.ready.version}`);
    const meta = await c.request('spawn', { ...SHELL, cols: 100, rows: 30, title: 'smoke' });
    const sid = meta.id;
    record('v1 spawn', typeof sid === 'string' && meta.exited === false && meta.cols === 100, `${sid} pid ${meta.pid}`);

    await c.request('input', { sid, d: say('ECHO') });
    await c.until(() => c.output(sid).includes(shown('ECHO')), STEP_TIMEOUT_MS, 'echo marker');
    record('v1 echo', true, shown('ECHO'));

    await c.request('input', { sid, d: LONG_RUNNING });
    await delay(1500);
    const t0 = Date.now();
    await c.request('input', { sid, d: '\x03' });
    await delay(300);
    await c.request('input', { sid, d: say('AFTER') });
    await c.until(() => c.output(sid).includes(shown('AFTER')), 10_000, 'prompt after Ctrl+C');
    record('v1 Ctrl+C interrupts a running program', true, `${Date.now() - t0} ms`);

    const buf = await c.request('buffer', { sid });
    record('v1 buffer', typeof buf.buffer === 'string' && buf.buffer.includes(shown('AFTER')) && buf.session.id === sid, `${buf.buffer.length} chars`);

    await c.request('kill', { sid });
    await c.until(() => c.events.some((e) => e.ev === 'exit' && e.sid === sid), STEP_TIMEOUT_MS, 'exit after kill');
    const list = await c.request('list');
    record('v1 kill', !list.sessions.some((s) => s.id === sid), `exit event, ${list.sessions.length} session(s) left`);
  } finally {
    c.close();
  }
}

async function v2(info) {
  const c = await Client.open(info.pipe, info.secret, 2);
  try {
    const host = c.ready.host || {};
    record('v2 handshake', c.hello.protocol === 2 && c.ready.protocol === 2 && host.kind === 'ptyd' && Array.isArray(host.features), JSON.stringify(host.features));
    const meta = await c.request('spawn', { ...SHELL, cols: 90, rows: 25 });
    const sid = meta.id;
    record('v2 spawn', typeof sid === 'string' && typeof meta.uid === 'string' && typeof meta.seq === 'number', `${sid} uid ${meta.uid}`);
    const sub = await c.request('sub', { sid });
    await c.request('input', { sid, d: say('SNAP') });
    await c.until(() => c.output(sid).includes(shown('SNAP')), STEP_TIMEOUT_MS, 'v2 marker');
    const seqOk = c.events.filter((e) => e.ev === 'data' && e.sid === sid).every((e) => typeof e.seq === 'number' && e.seq > sub.seq);
    record('v2 sub and data seq', seqOk, `sub mode ${sub.mode}, seq ${sub.seq}`);
    const snap = await c.request('snapshot', { sid });
    const okSnap =
      (snap.mode === 'snapshot' && typeof snap.snapshot?.vt === 'string' && snap.snapshot.cols === 90) || (snap.mode === 'raw' && typeof snap.d === 'string');
    record('v2 snapshot', okSnap && snap.session?.id === sid && typeof snap.seq === 'number', `mode ${snap.mode}, seq ${snap.seq}`);
    await c.request('kill', { sid });
    const status = await c.request('status');
    record('v2 status', status.protocol === 2 && typeof status.clients === 'number', `sessions ${status.sessions}, live ${status.live}`);
  } finally {
    c.close();
  }
}

/** Windows: a program's faint text and hidden cursor, through the bundled ConPTY. */
async function conpty(info) {
  const c = await Client.open(info.pipe, info.secret, 2);
  const v1c = await Client.open(info.pipe, info.secret, 0);
  try {
    const child = "process.stdout.write('A\\x1b[2mTP_DIM\\x1b[22mB \\x1b[?25lTP_HID\\x1b[?25h\\r\\n');setTimeout(()=>{},5000)";
    const t0 = Date.now();
    const meta = await c.request('spawn', { shell: process.execPath, args: ['-e', child], cols: 80, rows: 10 });
    const sid = meta.id;
    record('conpty: the session runs on the bundled ConPTY', meta.conpty === 'bundled', `conpty ${JSON.stringify(meta.conpty)}`);
    // A v1 connection gets every data event (no sub needed).
    await v1c.until(() => v1c.output(sid).includes('TP_HID'), STEP_TIMEOUT_MS, 'conpty child output');
    const ms = Date.now() - t0;
    const out = v1c.output(sid);
    const show = JSON.stringify(out.slice(0, 200));
    record('conpty: SGR 2 (faint) survives', out.includes('\x1b[2mTP_DIM'), show);
    record('conpty: the cursor hides with CSI ? 25 l', out.includes('\x1b[?25lTP_HID') && !out.includes('\x1b[25l'), show);
    record('conpty: the start-up query is answered by ptyd', ms < 2500 && !out.includes('\x1b[c'), `first output after ${ms} ms`);
    await c.request('kill', { sid });
  } finally {
    c.close();
    v1c.close();
  }
}

async function shutdown(info, pid) {
  const c = await Client.open(info.pipe, info.secret, 0);
  try {
    const r = await c.request('shutdown');
    record('shutdown replies true', r === true);
  } finally {
    c.close();
  }
  const t0 = Date.now();
  while (alive(pid) && Date.now() - t0 < 15_000) await delay(200);
  record('ptyd exits after shutdown', !alive(pid), `${Date.now() - t0} ms`);
}

function logTail(data) {
  try {
    const dir = join(data, 'logs');
    for (const f of readdirSync(dir)) {
      console.log(`--- ${f} ---`);
      console.log(readFileSync(join(dir, f), 'utf8').split('\n').slice(-60).join('\n'));
    }
  } catch {
    /* no log */
  }
}

function summary() {
  const failed = results.filter((r) => !r.ok);
  console.log(`\nsmoke-ptyd: ${results.length - failed.length}/${results.length} passed`);
  if (process.env.GITHUB_STEP_SUMMARY) {
    const esc = (s) => s.replace(/\|/g, '\\|').replace(/\r?\n/g, '<br>').slice(0, 600);
    const rows = results.map((r) => `| ${r.ok ? 'pass' : '**FAIL**'} | ${esc(r.name)} | ${esc(r.detail)} |`);
    appendFileSync(process.env.GITHUB_STEP_SUMMARY, [`### ptyd smoke test (${process.platform}-${process.arch})`, '', '| Result | Check | Detail |', '|---|---|---|', ...rows, '', ''].join('\n'));
  }
  return failed.length === 0;
}

async function main() {
  console.log(`smoke-ptyd: ${BIN}`);
  const version = checkLayout();
  if (!version) return;
  const root = mkdtempSync(join(os.tmpdir(), 'tp-smoke-ptyd-'));
  const home = join(root, 'home');
  const data = join(root, 'data');
  const infoFile = join(root, 'ptyd-info.json');
  mkdirSync(home, { recursive: true });
  let pid = null;
  try {
    pid = await start(home, data, infoFile);
    const info = JSON.parse(readFileSync(infoFile, 'utf8'));
    record('start', info.version === version && info.pid === pid && info.protocol === 2, `pid ${pid}, version ${info.version}, pipe ${info.pipe}`);
    record('outlives its launcher', alive(pid), 'the launcher process has exited');
    await v1(info);
    await v2(info);
    if (IS_WIN) await conpty(info);
    await shutdown(info, pid);
  } catch (err) {
    record('smoke-ptyd', false, err.stack || err.message);
    logTail(data);
  } finally {
    // Only the ptyd this test started, and only if it is still running.
    if (pid && alive(pid)) {
      try {
        process.kill(pid);
      } catch {
        /* gone */
      }
    }
    await removeDir(root);
  }
}

main()
  .catch((err) => record('smoke-ptyd', false, err.stack || String(err)))
  .finally(() => process.exit(summary() ? 0 : 1));
