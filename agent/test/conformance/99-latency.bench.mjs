// Terminal speed bench (not part of the suite: *.bench.mjs). Measures, through the whole stack:
//   client ──/ws (direct, or through a local relay)──► front door ──► services ──pipe──► termpocket-ptyd
// 1. keystroke echo: one character per pty.input, the time until it comes back in pty.data;
// 2. a burst: 40 characters sent at once, the time until the last one is back;
// 3. output: a command that prints many lines, the time until its end marker and the frames it took.
// The same file runs on the Node front door (201e573, target "node") and the Rust one (target "rust"), so the
// numbers compare. Prints one JSON line per measure ("BENCH {...}") and writes them to $BENCH_OUT if set.
// Needs the conformance environment (TERMPOCKET_TEST_ENGINE_BIN / _PTYD_BIN, relay/node_modules for the relay).

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import { WebSocket } from 'ws';

import { closeAll, delay, IS_WIN, RELAY_AVAILABLE, startRelay, startStack, waitFor } from './lib.mjs';
import * as target from './target.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
const SAMPLES = Number(process.env.BENCH_SAMPLES || 60);
const FLOOD = IS_WIN ? 20_000 : 200_000;
const floodCmd = (n) => (IS_WIN ? `for /L %i in (1,1,${n}) do @echo flood-line %i\r` : `i=0; while [ $i -lt ${n} ]; do echo flood-line $i; i=$((i+1)); done\r`);
const endCmd = (tag) => (IS_WIN ? `echo end^-${tag}\r` : `echo end''-${tag}\r`);
const kind = target.ENGINE_KIND ?? 'unknown';
const results = [];

function report(name, extra) {
  const line = { engine: kind, os: process.platform, name, ...extra };
  results.push(line);
  console.log(`BENCH ${JSON.stringify(line)}`);
}

function stats(ms) {
  const s = [...ms].sort((a, b) => a - b);
  const at = (q) => s[Math.min(s.length - 1, Math.floor(q * s.length))];
  const r = (x) => Math.round(x * 10) / 10;
  return { n: s.length, p50: r(at(0.5)), p90: r(at(0.9)), p99: r(at(0.99)), max: r(s.at(-1)), mean: r(s.reduce((a, b) => a + b, 0) / s.length) };
}

/** CPU milliseconds per process (Windows: Get-Process; elsewhere ps), keyed "name:pid". */
function cpuSnapshot() {
  try {
    if (IS_WIN) {
      const out = execFileSync('powershell.exe', ['-NoProfile', '-NonInteractive', '-Command',
        "Get-Process | ForEach-Object { '{0}:{1}={2}' -f $_.ProcessName, $_.Id, [math]::Round($_.TotalProcessorTime.TotalMilliseconds) }"], { encoding: 'utf8', windowsHide: true });
      return Object.fromEntries(out.split(/\r?\n/).filter(Boolean).map((l) => { const i = l.lastIndexOf('='); return [l.slice(0, i), Number(l.slice(i + 1))]; }));
    }
    const out = execFileSync('ps', ['-A', '-o', 'pid=,time=,comm='], { encoding: 'utf8' });
    const ms = (t) => t.split(/[:-]/).map(Number).reduce((a, b) => a * 60 + b, 0) * 1000;
    return Object.fromEntries(out.split('\n').filter(Boolean).map((l) => { const [pid, time, ...c] = l.trim().split(/\s+/); return [`${c.join(' ').split('/').pop()}:${pid}`, ms(time)]; }));
  } catch (e) {
    return { error: String(e.message) };
  }
}

/** The processes that used at least 50 ms of CPU between two snapshots, busiest first. */
function cpuDelta(a, b) {
  const d = Object.entries(b).map(([k, v]) => [k, v - (a[k] ?? 0)]).filter(([, v]) => v >= 50).sort((x, y) => y[1] - x[1]);
  return Object.fromEntries(d.slice(0, 10).map(([k, v]) => [k.replace(/:(\d+)$/, (m, p) => (Number(p) === process.pid ? ':bench' : m)), v]));
}

/** A /ws client (optionally without permessage-deflate): call(m, p), and the socket for taps. */
async function miniClient(url, { deflate = true, headers = {} } = {}) {
  const ws = new WebSocket(url, { headers, perMessageDeflate: deflate });
  await new Promise((resolve, reject) => {
    ws.once('open', resolve);
    ws.once('error', reject);
  });
  ws.on('error', () => {});
  let next = 1;
  const pending = new Map();
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let f;
    try {
      f = JSON.parse(String(data));
    } catch {
      return;
    }
    if (f.t === 'res' && pending.has(f.id)) {
      const p = pending.get(f.id);
      pending.delete(f.id);
      if (f.ok) p.resolve(f.r);
      else p.reject(Object.assign(new Error(f.e?.message || f.e || 'error'), { code: f.e?.code }));
    }
  });
  return {
    ws,
    deflate: () => ws.extensions || '',
    call(m, p = {}) {
      const id = next++;
      return new Promise((resolve, reject) => {
        pending.set(id, { resolve, reject });
        ws.send(JSON.stringify({ t: 'req', id, m, p }));
      });
    },
  };
}

/** Listens to one terminal's pty.data on a client socket: the text so far, frames, bytes, and waiters. */
function tap(ws, id) {
  const st = { text: '', frames: 0, bytes: 0, waiters: [] };
  ws.on('message', (data, isBinary) => {
    if (isBinary) return;
    let f;
    try {
      f = JSON.parse(String(data));
    } catch {
      return;
    }
    if (f.t !== 'evt' || f.ev !== 'pty.data' || f.p?.id !== id) return;
    st.frames += 1;
    st.bytes += Buffer.byteLength(f.p.d ?? '', 'utf8');
    st.text += f.p.d ?? '';
    if (st.text.length > 200_000) st.text = st.text.slice(-100_000);
    const now = performance.now();
    st.waiters = st.waiters.filter((w) => {
      if (!w.test(st.text)) return true;
      w.done(now);
      return false;
    });
  });
  return {
    st,
    /** Resolves with the time the text first satisfies `test` (checked on every frame from now). */
    until(test, ms = 20_000) {
      return new Promise((resolve, reject) => {
        const timer = setTimeout(() => reject(new Error(`timeout waiting in ${id}`)), ms);
        st.waiters.push({ test, done: (t) => (clearTimeout(timer), resolve(t)) });
      });
    },
    mark() {
      st.text = '';
    },
  };
}

async function measure(label, client, ws) {
  const term = await client.call('pty.create', { shell: SHELL, cols: 120, rows: 30, title: `bench-${label}` });
  const t = tap(ws, term.id);
  await client.call('pty.attach', { id: term.id, viewer: { cols: 120, rows: 30, role: 'owner' } }).catch(() => client.call('pty.attach', { id: term.id }));
  await client.call('pty.input', { id: term.id, d: endCmd('ready') });
  await t.until((s) => s.includes('end-ready'));
  await delay(500);
  // 1. keystroke echo. `rem ` keeps cmd quiet when the line is run; sh gets a `: ` comment.
  await client.call('pty.input', { id: term.id, d: IS_WIN ? 'rem ' : ': ' });
  await delay(300);
  const letters = 'abcdefghijklmnopqrstuvwxyz';
  const echo = [];
  const reply = [];
  for (let i = 0; i < SAMPLES; i++) {
    const ch = letters[i % letters.length];
    t.mark();
    const t0 = performance.now();
    const got = t.until((s) => s.includes(ch), 10_000);
    await client.call('pty.input', { id: term.id, d: ch });
    reply.push(performance.now() - t0);
    echo.push((await got) - t0);
    if (i % letters.length === letters.length - 1) {
      await client.call('pty.input', { id: term.id, d: '\r' });
      await delay(200);
      await client.call('pty.input', { id: term.id, d: IS_WIN ? 'rem ' : ': ' });
      await delay(200);
    } else {
      await delay(30);
    }
  }
  report(`${label}:echo`, stats(echo));
  report(`${label}:input-reply`, stats(reply));
  await client.call('pty.input', { id: term.id, d: '\r' });
  await delay(300);
  // 2. a burst of 40 characters, sent without waiting for replies.
  const burst = [];
  for (let k = 0; k < 10; k++) {
    await client.call('pty.input', { id: term.id, d: IS_WIN ? 'rem ' : ': ' });
    await delay(200);
    t.mark();
    const t0 = performance.now();
    const word = `zq${k}`;
    const chars = `${'x'.repeat(37)}${word}`.split('');
    const got = t.until((s) => s.includes(word), 10_000);
    await Promise.all(chars.map((c) => client.call('pty.input', { id: term.id, d: c })));
    burst.push((await got) - t0);
    await client.call('pty.input', { id: term.id, d: '\r' });
    await delay(300);
  }
  report(`${label}:burst40`, stats(burst));
  // 3. output: many lines as fast as the shell can, then the end marker.
  t.st.frames = 0;
  t.st.bytes = 0;
  t.mark();
  const before = cpuSnapshot();
  const t0 = performance.now();
  const done = t.until((s) => s.includes('end-flood'), 180_000);
  await client.call('pty.input', { id: term.id, d: floodCmd(FLOOD) });
  await client.call('pty.input', { id: term.id, d: endCmd('flood') });
  const t1 = await done;
  const ms = t1 - t0;
  const cpu = cpuDelta(before, cpuSnapshot());
  report(`${label}:flood`, { lines: FLOOD, ms: Math.round(ms), frames: t.st.frames, kb: Math.round(t.st.bytes / 1024), kbPerSec: Math.round(t.st.bytes / 1024 / (ms / 1000)), ext: client.deflate?.() ?? '', cpu });
  await client.call('pty.kill', { id: term.id }).catch(() => {});
}

try {
  const relay = RELAY_AVAILABLE ? await startRelay() : null;
  const stack = await startStack({ ptyd: true, ...(relay ? { relay: { url: relay.url, key: relay.key } } : {}) });
  const authed = async (url, opts) => {
    const c = await miniClient(url, opts);
    await c.call('auth', { token: stack.token, client: 'pwa', device: `Bench ${opts?.deflate === false ? 'plain' : 'deflate'}` });
    return c;
  };
  const local = await authed(`ws://127.0.0.1:${stack.port}/ws`, { deflate: true });
  await measure('local', local, local.ws);
  const plain = await authed(`ws://127.0.0.1:${stack.port}/ws`, { deflate: false });
  await measure('local-nodeflate', plain, plain.ws);
  if (relay) {
    await waitFor(async () => (await (await fetch(`${relay.http}/healthz`)).json()).pcOnline === true, 30_000, 'the PC on the relay');
    const phone = await authed(`${relay.url}/ws`, { deflate: true, headers: { 'X-Forwarded-For': '203.0.113.7' } });
    await measure('relay', phone, phone.ws);
  } else {
    report('relay:skipped', { reason: 'relay/node_modules missing' });
  }
} catch (e) {
  report('error', { message: String(e?.stack || e) });
  process.exitCode = 1;
} finally {
  if (process.env.BENCH_OUT) fs.appendFileSync(process.env.BENCH_OUT, `${results.map((r) => JSON.stringify(r)).join('\n')}\n`);
  await closeAll().catch(() => {});
  setTimeout(() => process.exit(), 2000).unref();
}
