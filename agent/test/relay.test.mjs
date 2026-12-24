// Relay client (agent/src/relayClient.js) against the REAL relay server (relay/server.js), with a
// stand-in "agent" WebSocket server so this test needs no PTY/helper. Run: node --test test/relay.test.mjs
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import path from 'node:path';
import fs from 'node:fs';
import os from 'node:os';
import crypto from 'node:crypto';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import WebSocket, { WebSocketServer } from 'ws';
import { loadRelayConfig, MACHINE_RE, parseHelloSync, parseSyncPush, probeRelay, removeRelayConfig, startRelayClient, writeRelayConfig } from '../src/relayClient.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const RELAY_DIR = path.resolve(HERE, '..', '..', 'relay');
const relayAvailable = fs.existsSync(path.join(RELAY_DIR, 'node_modules', 'ws'));
/** The version the real relay reports (1.1.0, or 1.2.0 once it serves Upload/Get): its package.json. */
const RELAY_VERSION = (() => {
  try {
    return JSON.parse(fs.readFileSync(path.join(RELAY_DIR, 'package.json'), 'utf8')).version;
  } catch {
    return null;
  }
})();
const quiet = { info() {}, warn() {}, error() {}, debug() {}, child() { return quiet; } };
const cleanups = [];
after(async () => { for (const c of cleanups.reverse()) await c(); });

const freePort = () => new Promise((resolve) => {
  const s = http.createServer().listen(0, '127.0.0.1', () => { const p = s.address().port; s.close(() => resolve(p)); });
});
const waitFor = async (fn, ms = 8000) => {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error('timeout');
    await new Promise((r) => setTimeout(r, 50));
  }
};

test('loadRelayConfig validates relay.json', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relaycfg-'));
  cleanups.push(() => fs.rmSync(dir, { recursive: true, force: true }));
  assert.equal(loadRelayConfig(dir), null);
  fs.writeFileSync(path.join(dir, 'relay.json'), '{"url":"https://x","key":"k"}');
  assert.throws(() => loadRelayConfig(dir), /wss:\/\//);
  fs.writeFileSync(path.join(dir, 'relay.json'), '{"url":"wss://pc.example.com/","key":"short"}');
  assert.throws(() => loadRelayConfig(dir), /key/);
  fs.writeFileSync(path.join(dir, 'relay.json'), `﻿{"url":"wss://pc.example.com/","key":"${'k'.repeat(40)}"}`);
  const cfg = loadRelayConfig(dir);
  assert.equal(cfg.url, 'wss://pc.example.com');
  // Hand-written files: may become the default, not written by the app.
  assert.equal(cfg.mayDefault, true);
  assert.equal(cfg.app, false);
  assert.equal(cfg.file, path.join(dir, 'relay.json'));
  fs.writeFileSync(path.join(dir, 'relay.json'), JSON.stringify({ url: 'wss://pc.example.com', key: 'k'.repeat(40), default: false, app: true }));
  assert.deepEqual({ ...loadRelayConfig(dir), file: null }, { url: 'wss://pc.example.com', key: 'k'.repeat(40), mayDefault: false, app: true, file: null });
  fs.writeFileSync(path.join(dir, 'relay.json'), JSON.stringify({ url: 'wss://pc.example.com', key: 'k'.repeat(40), default: 'no', app: 1 }));
  assert.deepEqual([loadRelayConfig(dir).mayDefault, loadRelayConfig(dir).app], [true, false], 'only the exact values count');
});

test('phone ⇄ relay ⇄ relay client ⇄ local agent splice', { skip: !relayAvailable && 'run npm install in relay/' }, async () => {
  const key = crypto.randomBytes(32).toString('base64url');
  const relayPort = await freePort();
  const webRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relayweb-'));
  fs.writeFileSync(path.join(webRoot, 'index.html'), '<!doctype html><title>t</title>');
  // Its own state folder: never relay/data/ in the checkout.
  const relayData = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relaydata-'));
  const relay = spawn(process.execPath, [path.join(RELAY_DIR, 'server.js')], {
    env: { ...process.env, RELAY_KEY: key, PORT: String(relayPort), HOST: '127.0.0.1', WEB_ROOT: webRoot, RELAY_DATA: relayData, RELAY_DEFAULT_MACHINE: '', RELAY_MAX_MACHINES: '' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let relayOut = '';
  relay.stdout.on('data', (d) => { relayOut += d; });
  relay.stderr.on('data', (d) => { relayOut += d; });
  cleanups.push(async () => { relay.kill(); fs.rmSync(webRoot, { recursive: true, force: true }); fs.rmSync(relayData, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 }); });
  await waitFor(() => relayOut.includes('TermPocket relay'));

  // Stand-in agent: echoes frames and records the upgrade headers the relay client sends.
  const seen = [];
  const agentHttp = http.createServer();
  const wss = new WebSocketServer({ server: agentHttp, path: '/ws' });
  wss.on('connection', (ws, req) => {
    seen.push({ host: req.headers.host, xff: req.headers['x-forwarded-for'], origin: req.headers.origin, via: req.headers['x-termpocket-via'] });
    ws.on('message', (d, isBinary) => ws.send(d, { binary: isBinary }));
  });
  await new Promise((r) => agentHttp.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => { wss.close(); agentHttp.close(() => r()); }));

  // Wrong key: relay must refuse the control socket.
  const bad = startRelayClient({ relay: { url: `ws://127.0.0.1:${relayPort}`, key: 'x'.repeat(40) }, port: agentHttp.address().port, log: quiet });
  await waitFor(() => relayOut.includes('bad relay key'));
  bad.dispose();

  const client = startRelayClient({ relay: { url: `ws://127.0.0.1:${relayPort}`, key }, port: agentHttp.address().port, log: quiet });
  cleanups.push(() => client.dispose());
  await waitFor(async () => {
    const r = await fetch(`http://127.0.0.1:${relayPort}/healthz`).then((x) => x.json());
    return r.pcOnline;
  });

  // Static files come from the relay itself.
  assert.equal((await fetch(`http://127.0.0.1:${relayPort}/`)).status, 200);

  const phone = new WebSocket(`ws://127.0.0.1:${relayPort}/ws`, { headers: { Origin: 'https://pc.example.com', 'X-Forwarded-For': '203.0.113.9' } });
  const got = [];
  phone.on('message', (d, isBinary) => got.push({ d: Buffer.from(d), isBinary }));
  await new Promise((r, j) => { phone.on('open', r); phone.on('error', j); });
  // Sent immediately — before the bridge has opened its sockets — so this exercises queueing.
  phone.send(JSON.stringify({ t: 'req', id: 1, m: 'auth' }));
  phone.send(Buffer.from([1, 2, 3, 4]), { binary: true });
  await waitFor(() => got.length >= 2);
  assert.equal(got[0].isBinary, false);
  assert.deepEqual(JSON.parse(got[0].d), { t: 'req', id: 1, m: 'auth' });
  assert.equal(got[1].isBinary, true);
  assert.deepEqual([...got[1].d], [1, 2, 3, 4]);

  // Headers the agent relies on: public Host (relay.json host), the browser Origin, a non-empty XFF.
  assert.equal(seen.length, 1);
  assert.equal(seen[0].host, `127.0.0.1:${relayPort}`);
  assert.equal(seen[0].origin, 'https://pc.example.com');
  assert.ok(seen[0].xff && seen[0].xff !== '', 'X-Forwarded-For must be non-empty');
  assert.equal(seen[0].via, 'relay', 'relayed sockets are marked for the local monitor');

  // The desktop app (Tauri webview) through the relay: its Origin reaches the agent unchanged, so the
  // agent's exact-match rule for /ws (server.js DESKTOP_APP_ORIGINS) decides; the relay checks nothing.
  const app = new WebSocket(`ws://127.0.0.1:${relayPort}/ws`, { headers: { Origin: 'tauri://localhost' } });
  await new Promise((r, j) => { app.on('open', r); app.on('error', j); });
  await waitFor(() => seen.length >= 2);
  assert.equal(seen[1].origin, 'tauri://localhost');
  assert.equal(seen[1].host, `127.0.0.1:${relayPort}`);
  app.close(1000);

  // Closing the phone tears the local socket down too.
  phone.close(1000);
  await waitFor(() => client.status().sessions === 0);
  const st = client.status();
  assert.equal(st.connected, true);
  // Local monitor fields: since/url set while connected, and the relay key never appears.
  assert.equal(st.configured, true);
  assert.equal(st.url, `ws://127.0.0.1:${relayPort}`);
  assert.ok(Number.isFinite(st.since) && st.since <= Date.now());
  assert.equal(st.lastError, null);
  assert.ok(!JSON.stringify(st).includes(key), 'relay key must not appear in status()');
});

test('relay client keeps retrying after an HTTP error on the control socket (relay restarting)', async () => {
  // The first upgrades get "503" (like a proxy in front of a restarting relay), later ones succeed.
  const port = await freePort();
  const srv = http.createServer();
  const wss = new WebSocketServer({ noServer: true });
  let attempts = 0;
  srv.on('upgrade', (req, sock, head) => {
    attempts += 1;
    if (attempts <= 1) {
      sock.end('HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndown');
      return;
    }
    wss.handleUpgrade(req, sock, head, (ws) => ws.on('message', () => {}));
  });
  await new Promise((r) => srv.listen(port, '127.0.0.1', r));
  const client = startRelayClient({ relay: { url: `ws://127.0.0.1:${port}`, key: 'k'.repeat(40) }, port: 1, log: quiet });
  cleanups.push(async () => { client.dispose(); for (const c of wss.clients) c.terminate(); await new Promise((r) => srv.close(r)); });
  await waitFor(() => client.status().lastError?.includes('HTTP 503'), 4000);
  assert.equal(client.status().connected, false);
  // Before the fix ws left the refused socket CONNECTING forever and never reconnected.
  await waitFor(() => client.status().connected, 6000);
  assert.ok(attempts >= 2);
  assert.equal(client.status().lastError, null);
});

test('relay client status: an open but silent control socket is reported as not connected', async () => {
  const port = await freePort();
  const srv = http.createServer();
  // autoPong off and no {t:"pong"} answers: a half-open connection as seen from the PC.
  const wss = new WebSocketServer({ server: srv, autoPong: false });
  wss.on('connection', (ws) => ws.on('message', () => {}));
  await new Promise((r) => srv.listen(port, '127.0.0.1', r));
  const client = startRelayClient({ relay: { url: `ws://127.0.0.1:${port}`, key: 'k'.repeat(40) }, port: 1, log: quiet, pingMs: 100, silenceMs: 60_000, staleMs: 400 });
  cleanups.push(async () => { client.dispose(); for (const c of wss.clients) c.terminate(); await new Promise((r) => srv.close(r)); });
  await waitFor(() => client.status().connected, 4000);
  const st = await waitFor(() => { const s = client.status(); return s.connected ? null : s; }, 4000);
  assert.match(st.lastError, /not answering/);
  assert.equal(st.since, null);
});

// ------------------------------------------------------------------------------------------------
// Relay 1.1 client side (machine id, default=0, hello/state, pair tags, make-default, replaced backoff)
// ------------------------------------------------------------------------------------------------

const MACHINE = '01RELAYCLIENT0000000000000';
const TAGS = ['0123456789abcdef0123456789abcdef', 'fedcba9876543210fedcba9876543210', '00000000000000000000000000000001', '00000000000000000000000000000002'];

/**
 * A stand-in relay: records every upgrade ({url, at}) and every control message, sends `hello()` on each
 * control connection (null = no hello, like a relay 1.0 that sends no `multi`), accepts data sockets.
 */
async function standInRelay({ hello = () => ({ t: 'hello', relay: '1.1.0', multi: true, machine: MACHINE, isDefault: true }) } = {}) {
  const srv = http.createServer((req, res) => { res.writeHead(404).end(); });
  const wss = new WebSocketServer({ noServer: true });
  const r = { upgrades: [], ctl: [], data: [], msgs: [] };
  srv.on('upgrade', (req, sock, head) => {
    r.upgrades.push({ url: req.url, at: Date.now() });
    wss.handleUpgrade(req, sock, head, (ws) => {
      ws.on('error', () => {});
      if (req.url.startsWith('/agent/data')) { r.data.push(ws); return; }
      r.ctl.push(ws);
      ws.on('message', (d) => { try { r.msgs.push(JSON.parse(String(d))); } catch { /* ignore */ } });
      const h = hello && hello();
      if (h) ws.send(JSON.stringify(h));
    });
  });
  await new Promise((res) => srv.listen(0, '127.0.0.1', res));
  r.port = srv.address().port;
  r.url = `ws://127.0.0.1:${r.port}`;
  r.close = () => new Promise((res) => { for (const c of wss.clients) c.terminate(); srv.close(() => res()); });
  cleanups.push(r.close);
  return r;
}

test('relay client: ?m= and default=0 on the control socket, &m= on data sockets', async () => {
  const key = 'k'.repeat(40);
  const relay = await standInRelay();
  // A local agent that accepts the spliced socket (a refused local socket would abort the data socket).
  const local = http.createServer();
  const localWss = new WebSocketServer({ server: local, path: '/ws' });
  localWss.on('connection', (ws) => ws.on('error', () => {}));
  await new Promise((r) => local.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => { for (const c of localWss.clients) c.terminate(); localWss.close(); local.close(() => r()); }));
  const port = local.address().port;
  const c1 = startRelayClient({ relay: { url: relay.url, key, mayDefault: false }, port, log: quiet, machineId: MACHINE });
  cleanups.push(() => c1.dispose());
  await waitFor(() => relay.ctl.length === 1);
  assert.equal(relay.upgrades[0].url, `/agent?m=${MACHINE}&default=0`);
  relay.ctl[0].send(JSON.stringify({ t: 'open', id: 'abc123', ip: '203.0.113.9', origin: '' }));
  await waitFor(() => relay.upgrades.some((u) => u.url.startsWith('/agent/data')));
  assert.equal(relay.upgrades.find((u) => u.url.startsWith('/agent/data')).url, `/agent/data?id=abc123&m=${MACHINE}`);
  c1.dispose();

  // No (valid) machine id: the 1.0 URLs; default=0 alone still goes out.
  const before = relay.upgrades.length;
  const c2 = startRelayClient({ relay: { url: relay.url, key }, port, log: quiet, machineId: 'bad id!' });
  cleanups.push(() => c2.dispose());
  await waitFor(() => relay.ctl.length === 2);
  assert.equal(relay.upgrades[before].url, '/agent');
  relay.ctl[1].send(JSON.stringify({ t: 'open', id: 'xyz789' }));
  await waitFor(() => relay.upgrades.some((u) => u.url.startsWith('/agent/data?id=xyz789')));
  assert.equal(relay.upgrades.find((u) => u.url.startsWith('/agent/data?id=xyz789')).url, '/agent/data?id=xyz789');
  c2.dispose();
  const c3 = startRelayClient({ relay: { url: relay.url, key, mayDefault: false }, port: 1, log: quiet });
  cleanups.push(() => c3.dispose());
  await waitFor(() => relay.ctl.length === 3);
  assert.equal(relay.upgrades.at(-1).url, '/agent?default=0');
  c3.dispose();
  assert.ok(MACHINE_RE.test(MACHINE) && !MACHINE_RE.test('bad id!'));
});

test('relay client: hello and state reach status() and onState; makeDefault; the key never appears', async () => {
  const key = crypto.randomBytes(32).toString('base64url');
  const relay = await standInRelay({ hello: () => ({ t: 'hello', relay: '1.1.0', multi: true, machine: MACHINE, isDefault: false }) });
  const states = [];
  const client = startRelayClient({ relay: { url: relay.url, key }, port: 1, log: quiet, machineId: MACHINE, onState: (s, d, info) => states.push([s, d, info]) });
  cleanups.push(() => client.dispose());
  assert.equal(client.makeDefault(), false, 'not connected yet');
  await waitFor(() => client.status().relayVersion === '1.1.0');
  let st = client.status();
  assert.equal(st.multi, true);
  assert.equal(st.isDefault, false);
  assert.equal(st.connected, true);
  await waitFor(() => states.some(([, , i]) => i.version === '1.1.0'));
  assert.deepEqual(states[0][2], { url: `http://127.0.0.1:${relay.port}`, version: null, multi: null, isDefault: null }, 'info is always passed');
  assert.deepEqual(states.at(-1), ['connected', null, { url: `http://127.0.0.1:${relay.port}`, version: '1.1.0', multi: true, isDefault: false }]);

  assert.equal(client.makeDefault(), true);
  await waitFor(() => relay.msgs.some((m) => m.t === 'make-default'));
  relay.ctl[0].send(JSON.stringify({ t: 'state', isDefault: true }));
  await waitFor(() => client.status().isDefault === true);
  await waitFor(() => states.at(-1)[2].isDefault === true);
  const n = states.length;
  relay.ctl[0].send(JSON.stringify({ t: 'state', isDefault: true }));
  await new Promise((r) => setTimeout(r, 150));
  assert.equal(states.length, n, 'no duplicate report');
  st = client.status();
  assert.ok(!JSON.stringify(st).includes(key), 'the key never appears in status()');
  assert.ok(!JSON.stringify(states).includes(key), 'nor in onState');
});

test('relay client: a relay 1.0 hello means multi:false, isDefault:false', async () => {
  const relay = await standInRelay({ hello: () => ({ t: 'hello', relay: '1.0.0' }) });
  const client = startRelayClient({ relay: { url: relay.url, key: 'k'.repeat(40) }, port: 1, log: quiet, machineId: MACHINE });
  cleanups.push(() => client.dispose());
  await waitFor(() => client.status().relayVersion === '1.0.0');
  assert.equal(client.status().multi, false);
  assert.equal(client.status().isDefault, false);
});

test('relay client: setPairTags keeps ≤3 valid tags and resends them after a reconnect', async () => {
  const relay = await standInRelay();
  const client = startRelayClient({ relay: { url: relay.url, key: 'k'.repeat(40) }, port: 1, log: quiet, machineId: MACHINE, backoffMs: 50 });
  cleanups.push(() => client.dispose());
  await waitFor(() => client.status().connected && client.status().multi === true);
  client.setPairTags([TAGS[0], 'not-a-tag', TAGS[1], 42, TAGS[0], TAGS[2], TAGS[3]]);
  await waitFor(() => relay.msgs.some((m) => m.t === 'pair'));
  assert.deepEqual(relay.msgs.filter((m) => m.t === 'pair'), [{ t: 'pair', tags: TAGS.slice(0, 3) }]);

  relay.ctl[0].terminate();
  await waitFor(() => relay.ctl.length === 2, 5000);
  await waitFor(() => relay.msgs.filter((m) => m.t === 'pair').length === 2, 5000);
  assert.deepEqual(relay.msgs.filter((m) => m.t === 'pair')[1], { t: 'pair', tags: TAGS.slice(0, 3) }, 'resent after hello');

  client.setPairTags([]);
  await waitFor(() => relay.msgs.filter((m) => m.t === 'pair').length === 3);
  assert.deepEqual(relay.msgs.at(-1), { t: 'pair', tags: [] }, 'an empty set clears the relay\'s');
  relay.ctl[1].terminate();
  await waitFor(() => relay.ctl.length === 3, 5000);
  await waitFor(() => client.status().connected);
  await new Promise((r) => setTimeout(r, 150));
  assert.equal(relay.msgs.filter((m) => m.t === 'pair').length, 3, 'nothing to resend');
});

test('relay client: close 4000 (replaced) waits replacedRetryMs before the next attempt', async () => {
  const relay = await standInRelay();
  const warned = [];
  const log = { ...quiet, warn: (m) => warned.push(m) };
  const client = startRelayClient({ relay: { url: relay.url, key: 'k'.repeat(40) }, port: 1, log, machineId: MACHINE, backoffMs: 50, replacedRetryMs: 1000 });
  cleanups.push(() => client.dispose());
  await waitFor(() => client.status().connected);

  const replacedAt = Date.now();
  relay.ctl[0].close(4000, 'replaced');
  await waitFor(() => /took this PC's place/.test(client.status().lastError ?? ''), 3000);
  assert.ok(warned.some((m) => /took this PC's place/.test(m)), 'logged as a warning');
  await waitFor(() => relay.upgrades.length === 2, 5000);
  const gap = relay.upgrades[1].at - replacedAt;
  assert.ok(gap >= 900, `waited ${gap} ms after "replaced"`);
  await waitFor(() => client.status().connected);
  assert.equal(client.status().lastError, null);

  // Any other close: the normal (short) backoff.
  const closedAt = Date.now();
  relay.ctl[1].close(1001, 'going away');
  await waitFor(() => relay.upgrades.length === 3, 5000);
  const quick = relay.upgrades[2].at - closedAt;
  assert.ok(quick < 800, `reconnected after ${quick} ms`);
});

test('writeRelayConfig / removeRelayConfig', () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relaywrite-'));
  cleanups.push(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, 'relay.json');
  const key = 'k'.repeat(40);
  assert.throws(() => writeRelayConfig(dir, { url: 'https://pc.example.com', key }), /wss:\/\//);
  assert.throws(() => writeRelayConfig(dir, { url: 'wss://pc.example.com', key: 'short' }), /key/);
  assert.equal(fs.existsSync(file), false, 'nothing written for invalid input');

  const r = writeRelayConfig(dir, { url: ' wss://pc.example.com/ ', key });
  assert.deepEqual(r, { url: 'wss://pc.example.com', key, mayDefault: true, app: true, file });
  assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')), { url: 'wss://pc.example.com', key, app: true });
  assert.equal(fs.existsSync(`${file}.bak`), false, 'no backup without an earlier file');
  if (process.platform !== 'win32') assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.deepEqual({ ...loadRelayConfig(dir) }, r);

  const key2 = 'q'.repeat(40);
  writeRelayConfig(dir, { url: 'wss://relay.example.com', key: key2, mayDefault: false });
  assert.deepEqual(JSON.parse(fs.readFileSync(file, 'utf8')), { url: 'wss://relay.example.com', key: key2, default: false, app: true });
  assert.deepEqual(JSON.parse(fs.readFileSync(`${file}.bak`, 'utf8')), { url: 'wss://pc.example.com', key, app: true }, 'the earlier file is kept as .bak');
  assert.equal(loadRelayConfig(dir).mayDefault, false);
  assert.deepEqual(fs.readdirSync(dir).sort(), ['relay.json', 'relay.json.bak'], 'no temp file left');

  assert.equal(removeRelayConfig(dir), true);
  assert.equal(fs.existsSync(file), false);
  assert.equal(loadRelayConfig(dir), null);
  assert.equal(JSON.parse(fs.readFileSync(`${file}.removed`, 'utf8')).key, key2);
  assert.equal(removeRelayConfig(dir), false, 'absent is fine');
  // A second removal replaces the older .removed.
  writeRelayConfig(dir, { url: 'wss://pc.example.com', key });
  assert.equal(removeRelayConfig(dir), true);
  assert.equal(JSON.parse(fs.readFileSync(`${file}.removed`, 'utf8')).key, key);

  // A hand-made relay.json stays in relay.json.bak however often the app writes its own afterwards.
  const handKey = 'h'.repeat(40);
  fs.writeFileSync(file, JSON.stringify({ url: 'wss://hand.example.com', key: handKey }));
  writeRelayConfig(dir, { url: 'wss://pc.example.com', key });
  assert.equal(JSON.parse(fs.readFileSync(`${file}.bak`, 'utf8')).key, handKey);
  writeRelayConfig(dir, { url: 'wss://pc.example.com', key: key2, mayDefault: false });
  assert.equal(JSON.parse(fs.readFileSync(`${file}.bak`, 'utf8')).key, handKey, 'an app-written file does not replace the backup');
  assert.equal(loadRelayConfig(dir).key, key2);
});

test('probeRelay: a relay 1.0 answer, errors and timeouts', async () => {
  const srv = http.createServer((req, res) => {
    if (req.url === '/healthz' || req.url.startsWith('/healthz?')) {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, relay: '1.0.0', pcOnline: true }));
    } else {
      res.writeHead(404).end();
    }
  });
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => srv.close(() => r())));
  const port = srv.address().port;
  assert.deepEqual(await probeRelay(`ws://127.0.0.1:${port}`, { machineId: MACHINE }), { ok: true, version: '1.0.0', multi: false, online: true, lastSeen: null });

  const err500 = http.createServer((req, res) => res.writeHead(500).end());
  await new Promise((r) => err500.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => err500.close(() => r())));
  await assert.rejects(probeRelay(`ws://127.0.0.1:${err500.address().port}`), /HTTP 500/);

  const html = http.createServer((req, res) => res.writeHead(200, { 'Content-Type': 'text/html' }).end('<html>'));
  await new Promise((r) => html.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => html.close(() => r())));
  await assert.rejects(probeRelay(`ws://127.0.0.1:${html.address().port}`), /not a TermPocket relay/);

  const hang = http.createServer(() => { /* never answers */ });
  await new Promise((r) => hang.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => { hang.closeAllConnections(); hang.close(() => r()); }));
  await assert.rejects(probeRelay(`ws://127.0.0.1:${hang.address().port}`, { timeoutMs: 300 }), /no answer within/);

  await assert.rejects(probeRelay(`ws://127.0.0.1:${await freePort()}`, { timeoutMs: 2000 }), (e) => e instanceof Error && e.message.length > 0);
  await assert.rejects(probeRelay('not a url'), /not a valid relay address/);
});

test('relay client ⇄ real relay (1.1+): registers by machine id, data sockets carry &m=, probeRelay', { skip: !relayAvailable && 'run npm install in relay/' }, async () => {
  const key = crypto.randomBytes(32).toString('base64url');
  const relayPort = await freePort();
  const webRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relayweb-'));
  const relayData = fs.mkdtempSync(path.join(os.tmpdir(), 'vsc-relaydata-'));
  const relay = spawn(process.execPath, [path.join(RELAY_DIR, 'server.js')], {
    env: { ...process.env, RELAY_KEY: key, PORT: String(relayPort), HOST: '127.0.0.1', WEB_ROOT: webRoot, RELAY_DATA: relayData, RELAY_DEFAULT_MACHINE: '', RELAY_MAX_MACHINES: '' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let relayOut = '';
  relay.stdout.on('data', (d) => { relayOut += d; });
  relay.stderr.on('data', (d) => { relayOut += d; });
  cleanups.push(async () => { relay.kill(); fs.rmSync(webRoot, { recursive: true, force: true }); fs.rmSync(relayData, { recursive: true, force: true, maxRetries: 3, retryDelay: 100 }); });
  await waitFor(() => relayOut.includes('TermPocket relay'));

  const agentHttp = http.createServer();
  const wss = new WebSocketServer({ server: agentHttp, path: '/ws' });
  wss.on('connection', (ws) => ws.on('message', (d, isBinary) => ws.send(d, { binary: isBinary })));
  await new Promise((r) => agentHttp.listen(0, '127.0.0.1', r));
  cleanups.push(() => new Promise((r) => { for (const c of wss.clients) c.terminate(); wss.close(); agentHttp.close(() => r()); }));

  const relayUrl = `ws://127.0.0.1:${relayPort}`;
  const before = await probeRelay(relayUrl, { machineId: MACHINE });
  assert.deepEqual(before, { ok: true, version: RELAY_VERSION, multi: true, online: false, lastSeen: null });

  const infos = [];
  const client = startRelayClient({ relay: { url: relayUrl, key }, port: agentHttp.address().port, log: quiet, machineId: MACHINE, onState: (s, d, info) => infos.push(info) });
  cleanups.push(() => client.dispose());
  await waitFor(() => client.status().isDefault === true);
  assert.deepEqual({ v: client.status().relayVersion, multi: client.status().multi }, { v: RELAY_VERSION, multi: true });
  assert.deepEqual(infos.at(-1), { url: `http://127.0.0.1:${relayPort}`, version: RELAY_VERSION, multi: true, isDefault: true });
  const probed = await probeRelay(relayUrl, { machineId: MACHINE });
  assert.equal(probed.online, true);
  assert.ok(Number.isFinite(probed.lastSeen));

  // A phone for this machine: the relay only splices it onto a data socket that names the same machine.
  const phone = new WebSocket(`${relayUrl}/ws?m=${MACHINE}`);
  const got = [];
  phone.on('message', (d) => got.push(String(d)));
  await new Promise((r, j) => { phone.on('open', r); phone.on('error', j); });
  phone.send('hello through m');
  await waitFor(() => got.includes('hello through m'));
  phone.close(1000);

  // Pair tags reach the relay: /ws?pair=<tag> lands on this PC.
  client.setPairTags([TAGS[0]]);
  const viaTag = await waitFor(async () => {
    const ws = new WebSocket(`${relayUrl}/ws?pair=${TAGS[0]}`);
    const r = await new Promise((resolve) => {
      ws.on('error', () => resolve(null));
      ws.on('close', () => resolve(null));
      ws.on('open', () => ws.send('tagged'));
      ws.on('message', (d) => resolve(String(d)));
    });
    ws.terminate();
    return r;
  });
  assert.equal(viaTag, 'tagged');
  assert.ok(!JSON.stringify(client.status()).includes(key));
});

// ------------------------------------------------------------------------------------------------
// Relay 1.2 client side: Upload/Get pushes (hello.sync, {t:"sync"}), PROTOCOL.md §10.16
// ------------------------------------------------------------------------------------------------

const EPOCH = '0123456789abcdef';
const SYNC_TAG = 'd70bb4348da240ef48f3c0c3697b9a99';
const SYNC_DEV = 's_0123456789abcdef01234567';

test('parseSyncPush / parseHelloSync accept exactly the relay 1.2 shapes', () => {
  assert.deepEqual(parseSyncPush({ t: 'sync', seq: 5, tags: [SYNC_TAG, SYNC_TAG, TAGS[0]], dev: SYNC_DEV }), { seq: 5, tags: [SYNC_TAG, TAGS[0]] });
  assert.deepEqual(parseSyncPush({ t: 'sync', seq: 0, tags: null, dev: SYNC_DEV }), { seq: 0, tags: null });
  assert.deepEqual(parseSyncPush({ t: 'sync', seq: 9 }), { seq: 9, tags: null });
  assert.deepEqual(parseSyncPush({ t: 'sync', seq: 9, tags: [], epoch: EPOCH }), { seq: 9, tags: [], epoch: EPOCH });
  assert.deepEqual(parseSyncPush({ t: 'sync', reset: true, epoch: EPOCH }), { reset: true, epoch: EPOCH });
  for (const bad of [
    null,
    'sync',
    { t: 'sync' },
    { t: 'sync', seq: -1 },
    { t: 'sync', seq: 1.5 },
    { t: 'sync', seq: '3' },
    { t: 'sync', seq: 2 ** 53 },
    { t: 'sync', seq: 1, tags: 'x' },
    { t: 'sync', seq: 1, tags: ['NOT-HEX'] },
    { t: 'sync', seq: 1, tags: [SYNC_TAG.toUpperCase()] },
    { t: 'sync', seq: 1, tags: Array(65).fill(SYNC_TAG) },
    { t: 'sync', seq: 1, epoch: 'short' },
    { t: 'sync', seq: 1, epoch: 1234567890123456 },
    { t: 'sync', reset: true },
    { t: 'sync', reset: true, epoch: 1234567890123456 },
    { t: 'sync', reset: 'yes', seq: 1 },
  ]) assert.equal(parseSyncPush(bad), null, JSON.stringify(bad));
  assert.deepEqual(parseHelloSync({ api: 1, epoch: EPOCH, head: 12 }), { epoch: EPOCH, head: 12 });
  assert.deepEqual(parseHelloSync({ api: 1, epoch: EPOCH, head: 0, more: 'ignored' }), { epoch: EPOCH, head: 0 });
  for (const bad of [undefined, null, 0, { api: 2, epoch: EPOCH, head: 1 }, { api: 1, epoch: 'x', head: 1 }, { api: 1, epoch: EPOCH, head: -1 }, { api: 1, epoch: EPOCH }, { api: 1, epoch: 1234567890123456, head: 1 }]) {
    assert.equal(parseHelloSync(bad), null, JSON.stringify(bad));
  }
});

test('relay client: a 1.2 hello with sync → onSync {seq: head, tags: null, epoch, hello} and status().sync', async () => {
  const relay = await standInRelay({ hello: () => ({ t: 'hello', relay: '1.2.0', multi: true, machine: MACHINE, isDefault: true, sync: { api: 1, epoch: EPOCH, head: 41 } }) });
  const got = [];
  const client = startRelayClient({ relay: { url: relay.url, key: 'k'.repeat(40) }, port: 1, log: quiet, machineId: MACHINE, onSync: (m) => got.push(m) });
  cleanups.push(() => client.dispose());
  await waitFor(() => got.length === 1);
  assert.deepEqual(got[0], { seq: 41, tags: null, epoch: EPOCH, hello: true });
  assert.equal(client.status().sync, true);
  assert.equal(client.status().relayVersion, '1.2.0');

  // Pushes: valid ones reach onSync in order, invalid ones are ignored, a reset is passed on.
  const ctl = relay.ctl[0];
  ctl.send(JSON.stringify({ t: 'sync', seq: 42, tags: [SYNC_TAG], dev: SYNC_DEV }));
  ctl.send(JSON.stringify({ t: 'sync', seq: -3, tags: null, dev: SYNC_DEV }));
  ctl.send(JSON.stringify({ t: 'sync', seq: 43, tags: ['../x'], dev: SYNC_DEV }));
  ctl.send(JSON.stringify({ t: 'sync', seq: 44, tags: null, dev: SYNC_DEV }));
  ctl.send(JSON.stringify({ t: 'sync', reset: true, epoch: 'fedcba9876543210' }));
  await waitFor(() => got.length === 4);
  await new Promise((r) => setTimeout(r, 100));
  assert.deepEqual(got.slice(1), [{ seq: 42, tags: [SYNC_TAG] }, { seq: 44, tags: null }, { reset: true, epoch: 'fedcba9876543210' }]);
  assert.ok(client.status().connected, 'a bad push never drops the control socket');
});

test('relay client: onSync throwing does not break the control socket; a hello without sync → sync:false', async () => {
  const relay = await standInRelay({ hello: () => ({ t: 'hello', relay: '1.2.0', multi: true, machine: MACHINE, isDefault: true, sync: { api: 1, epoch: EPOCH, head: 0 } }) });
  let calls = 0;
  const client = startRelayClient({
    relay: { url: relay.url, key: 'k'.repeat(40) },
    port: 1,
    log: quiet,
    machineId: MACHINE,
    onSync: () => {
      calls += 1;
      throw new Error('boom');
    },
  });
  cleanups.push(() => client.dispose());
  await waitFor(() => calls === 1);
  relay.ctl[0].send(JSON.stringify({ t: 'sync', seq: 1, tags: null, dev: SYNC_DEV }));
  await waitFor(() => calls === 2);
  assert.equal(client.status().connected, true);

  // A relay 1.1 (or 1.2 with SYNC=0): no sync in hello; a stray {t:"sync"} still goes to onSync only if valid.
  const old = await standInRelay();
  const seen = [];
  const c2 = startRelayClient({ relay: { url: old.url, key: 'k'.repeat(40) }, port: 1, log: quiet, machineId: MACHINE, onSync: (m) => seen.push(m) });
  cleanups.push(() => c2.dispose());
  await waitFor(() => c2.status().relayVersion === '1.1.0');
  assert.equal(c2.status().sync, false);
  assert.deepEqual(seen, []);
  const off = await standInRelay({ hello: () => ({ t: 'hello', relay: '1.2.0', multi: true, machine: MACHINE, isDefault: true, sync: null }) });
  const c3 = startRelayClient({ relay: { url: off.url, key: 'k'.repeat(40) }, port: 1, log: quiet, machineId: MACHINE, onSync: (m) => seen.push(m) });
  cleanups.push(() => c3.dispose());
  await waitFor(() => c3.status().relayVersion === '1.2.0');
  assert.equal(c3.status().sync, false);
  assert.deepEqual(seen, []);
});

// Shared vectors with the door's relaycfg.rs (m67-spec §11.5): loadRelayConfig, normalizeRelayUrl, validKey.
test('relay config vectors (test/vectors/relay-config.json)', async () => {
  const { normalizeRelayUrl, validKey } = await import('../src/relayAdmin.js');
  const VECTORS = JSON.parse(fs.readFileSync(new URL('./vectors/relay-config.json', import.meta.url), 'utf8'));
  for (const [i, c] of VECTORS.cases.load.entries()) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'tp-relaycfg-'));
    try {
      const file = path.join(dir, 'relay.json');
      if (typeof c.file === 'string') fs.writeFileSync(file, c.file);
      if ('error' in c) {
        const want = c.error.replace('<file>', file);
        assert.throws(() => loadRelayConfig(dir), (err) => err.message.startsWith(want), `load #${i}`);
      } else {
        const got = loadRelayConfig(dir);
        if (c.result === null) assert.equal(got, null, `load #${i}`);
        else {
          const { file: f, ...rest } = got;
          assert.equal(f, file, `load #${i}: file`);
          assert.deepEqual(rest, c.result, `load #${i}`);
        }
      }
    } finally {
      fs.rmSync(dir, { recursive: true, force: true });
    }
  }
  for (const c of VECTORS.cases.normalize) assert.equal(normalizeRelayUrl(c.in), c.out, `normalize ${JSON.stringify(c.in)}`);
  for (const c of VECTORS.cases.key) assert.equal(validKey(c.in), c.ok, `key ${JSON.stringify(c.in)}`);
});
