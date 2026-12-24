// Conformance 84 (M7, m67-spec §11.4): the local monitor of the front door, black-box — /status (shape, no-store,
// no secret), the loopback-only rules (no proxy header at all, a loopback Host, a same-origin Origin), 405s,
// /monitor (CSP and CORP), the self-test (one shared run, the public steps through a recording stand-in for the
// public endpoint with ?m=), and the byte equality of the dashboard files in agent/monitor with
// crates/tp-door/assets/monitor while both exist.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import net from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { authPeer, closeAll, delay, httpReq, localPeer, MACHINE_ID, pairDevice, SKIP, startStack, viaRelay, waitFor, wsPeer } from './lib.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO = path.resolve(HERE, '..', '..', '..');
const NODE_MONITOR = path.join(REPO, 'agent', 'monitor');
const DOOR_MONITOR = path.join(REPO, 'crates', 'tp-door', 'assets', 'monitor');
const MONITOR_CSP =
  "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; " +
  "font-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const STATUS_KEYS = ['ok', 'version', 'pid', 'startedAt', 'uptimeSec', 'now', 'listen', 'publicUrl', 'relay', 'phones', 'vscode', 'terminals', 'screen', 'helper', 'ptyHost', 'security', 'devices', 'log'];
const ASSETS = [
  ['/monitor', 'index.html', 'text/html; charset=utf-8'],
  ['/monitor/', 'index.html', 'text/html; charset=utf-8'],
  ['/monitor/monitor.css', 'monitor.css', 'text/css; charset=utf-8'],
  ['/monitor/monitor.js', 'monitor.js', 'text/javascript; charset=utf-8'],
  ['/monitor/icon.svg', 'icon.svg', 'image/svg+xml'],
];
const lf = (buf) => Buffer.from(buf.toString('utf8').replace(/\r\n/g, '\n'), 'utf8');

function assertBase(h, what) {
  assert.equal(h['x-content-type-options'], 'nosniff', `${what}: X-Content-Type-Options`);
  assert.equal(h['referrer-policy'], 'no-referrer', `${what}: Referrer-Policy`);
  assert.equal(h['x-frame-options'], 'DENY', `${what}: X-Frame-Options`);
}

function assertText(r, status, body, what) {
  assert.equal(r.status, status, `${what}: status`);
  assert.equal(r.body, body, `${what}: body`);
  assert.equal(r.headers['content-type'], 'text/plain; charset=utf-8', `${what}: Content-Type`);
  assert.equal(r.headers['cache-control'], 'no-store', `${what}: Cache-Control`);
  assertBase(r.headers, what);
}

/**
 * A stand-in for the public endpoint (a relay or tailscale serve in front of this PC): a raw TCP pipe to the front
 * door (`target`, set once it listens) that records the request line of each connection it forwards.
 */
async function startPublicPipe() {
  const lines = [];
  const sockets = new Set();
  let target = 0;
  /** While set, new connections are recorded but held (not forwarded) until release(). */
  let held = null;
  const srv = net.createServer((client) => {
    sockets.add(client);
    if (!target) {
      client.destroy();
      return;
    }
    const up = net.connect(target, '127.0.0.1');
    sockets.add(up);
    const gate = held ? held.promise : Promise.resolve();
    let head = '';
    client.on('data', (d) => {
      if (head !== null) {
        head += d.toString('latin1');
        const i = head.indexOf('\r\n');
        if (i >= 0) {
          lines.push(head.slice(0, i));
          head = null;
        }
      }
      gate.then(() => up.write(d));
    });
    up.on('data', (d) => client.write(d));
    const end = () => {
      client.destroy();
      up.destroy();
    };
    for (const s of [client, up]) {
      s.on('error', end);
      s.on('close', end);
    }
  });
  await new Promise((r) => srv.listen(0, '127.0.0.1', r));
  return {
    url: `http://127.0.0.1:${srv.address().port}`,
    lines,
    setTarget(port) {
      target = port;
    },
    hold() {
      let release;
      const promise = new Promise((r) => (release = r));
      held = { promise, release };
    },
    release() {
      held?.release();
      held = null;
    },
    close: () =>
      new Promise((r) => {
        for (const s of sockets) s.destroy();
        srv.close(() => r());
      }),
  };
}

describe('84 local monitor', { skip: SKIP }, () => {
  let stack;
  let pub;
  let port;
  before(async () => {
    // config.json's publicUrl is a recording pipe to this front door (it forwards once the door listens).
    pub = await startPublicPipe();
    stack = await startStack({ config: { publicUrl: pub.url } });
    port = stack.port;
    pub.setTarget(port);
  });
  after(async () => {
    await pub?.close();
    await closeAll();
  });

  test('/status: the shape, JSON, no-store; HEAD', async () => {
    const local = await localPeer(stack, { device: 'Monitor 84' });
    const r = await httpReq(port, '/status');
    assert.equal(r.status, 200);
    assert.equal(r.headers['content-type'], 'application/json; charset=utf-8');
    assert.equal(r.headers['cache-control'], 'no-store');
    assertBase(r.headers, '/status');
    const st = JSON.parse(r.body);
    assert.deepEqual(Object.keys(st), STATUS_KEYS);
    assert.equal(st.ok, true);
    assert.equal(st.version, local.info.version);
    assert.equal(st.pid, stack.engine.child.pid, 'the front door process');
    assert.ok(Number.isInteger(st.startedAt) && st.startedAt <= st.now);
    assert.ok(Number.isInteger(st.uptimeSec) && st.uptimeSec >= 0 && st.uptimeSec === Math.max(0, Math.floor((st.now - st.startedAt) / 1000)));
    assert.ok(Math.abs(st.now - Date.now()) < 60_000);
    assert.deepEqual(st.listen, { host: '127.0.0.1', port });
    assert.equal(st.publicUrl, pub.url);
    assert.deepEqual(Object.keys(st.relay), ['configured', 'url', 'connected', 'since', 'sessions', 'lastError', 'reconnects']);
    assert.deepEqual(st.relay, { configured: false, url: null, connected: false, since: null, sessions: 0, lastError: null, reconnects: 0 });
    const me = st.phones.find((p) => p.device === 'Monitor 84');
    assert.ok(me, JSON.stringify(st.phones));
    assert.deepEqual(Object.keys(me), ['id', 'ip', 'client', 'device', 'deviceId', 'via', 'connectedAt', 'attached', 'streaming']);
    assert.equal(me.id, Number(local.info.clientId.slice(1)));
    assert.equal(me.ip, '127.0.0.1');
    assert.equal(me.client, 'conformance');
    assert.equal(me.deviceId, 'local');
    assert.equal(me.via, 'direct');
    assert.deepEqual(me.attached, []);
    assert.equal(me.streaming, false);
    assert.ok(Array.isArray(st.vscode));
    assert.ok(Array.isArray(st.terminals));
    assert.deepEqual(st.screen, { streams: 0 });
    assert.deepEqual(Object.keys(st.helper), ['running', 'pid', 'restarts', 'lastError']);
    assert.deepEqual(Object.keys(st.ptyHost), ['mode', 'running', 'pid', 'sessions', 'live', 'dormant', 'startedAt', 'version', 'lastError']);
    assert.ok(['ptyd', 'node', 'none'].includes(st.ptyHost.mode));
    assert.deepEqual(Object.keys(st.security), ['authFailures', 'rateLimitedIps', 'lastAuthFailure']);
    assert.deepEqual(Object.keys(st.devices), ['count', 'legacyEnabled', 'pending']);
    assert.deepEqual(st.devices, { count: 0, legacyEnabled: true, pending: 0 });
    assert.ok(Array.isArray(st.log) && st.log.length <= 200 && st.log.length > 0);
    for (const e of st.log) {
      assert.deepEqual(Object.keys(e), ['at', 'level', 'scope', 'msg']);
      assert.ok(['INFO', 'WARN', 'ERROR'].includes(e.level), JSON.stringify(e));
    }
    const head = await httpReq(port, '/status', { method: 'HEAD' });
    assert.equal(head.status, 200);
    assert.equal(head.body, '');
    await local.close();
  });

  test('/status counts what happens: auth failures, the blocked address, devices, a device phone', async () => {
    const st0 = JSON.parse((await httpReq(port, '/status')).body);
    const before = st0.security.authFailures;
    const t0 = Date.now();
    for (let i = 0; i < 10; i++) {
      const { peer } = await authPeer(port, 'wrong', { headers: { 'X-Forwarded-For': '198.51.100.84' } });
      await peer.closed;
    }
    const local = await localPeer(stack);
    const dev = await pairDevice(stack, local, { name: 'Status 84' });
    const p = await wsPeer(port, { headers: viaRelay('203.0.113.84') });
    assert.equal((await p.req('auth', { token: dev.token, client: 'phone-84' })).ok, true);
    const st = JSON.parse((await httpReq(port, '/status')).body);
    assert.equal(st.security.authFailures, before + 10);
    assert.equal(st.security.rateLimitedIps, st0.security.rateLimitedIps + 1);
    assert.equal(st.security.lastAuthFailure.ip, '198.51.100.84');
    assert.ok(st.security.lastAuthFailure.at >= t0 - 5_000);
    assert.deepEqual(Object.keys(st.security.lastAuthFailure), ['ip', 'at']);
    assert.deepEqual(st.devices, { count: 1, legacyEnabled: true, pending: 0 });
    const row = st.phones.find((x) => x.deviceId === dev.deviceId);
    assert.deepEqual({ ip: row.ip, client: row.client, device: row.device, via: row.via }, { ip: '203.0.113.84', client: 'phone-84', device: 'Status 84', via: 'relay' });
    // No secret anywhere in the answer.
    const text = (await httpReq(port, '/status')).body;
    for (const s of [stack.token, dev.token, dev.token.split('.')[1], dev.code, dev.code.replace('-', '')]) assert.ok(!text.includes(s), `a secret in /status: ${s.slice(0, 4)}…`);
    assert.ok(!/#pair=|#token=/.test(text));
    await p.close();
    await local.close();
  });

  test('this PC only: any proxy header or a non-loopback Host → 404; a foreign Origin or site → 403', async () => {
    for (const pathname of ['/status', '/monitor', '/monitor/monitor.js']) {
      for (const headers of [
        { 'X-Forwarded-For': '203.0.113.1' },
        { Forwarded: 'for=203.0.113.1' },
        { 'X-Real-IP': '203.0.113.1' },
        { 'Tailscale-User-Login': 'someone@example.com' },
        { 'X-Forwarded-Host': 'pc.tailnet.ts.net' },
        { 'X-TermPocket-Via': 'relay' },
        { Host: 'pc.tailnet.ts.net' },
        { Host: `10.0.0.5:${port}` },
      ]) {
        assertText(await httpReq(port, pathname, { headers }), 404, 'Not Found', `${pathname} ${JSON.stringify(headers)}`);
      }
      for (const headers of [
        { Origin: 'http://evil.example' },
        { Origin: `https://127.0.0.1:${port}` },
        { Origin: `http://localhost:${port}` },
        { Origin: 'null' },
        { 'Sec-Fetch-Site': 'cross-site' },
        { 'Sec-Fetch-Site': 'same-site' },
      ]) {
        assertText(await httpReq(port, pathname, { headers }), 403, 'Forbidden', `${pathname} ${JSON.stringify(headers)}`);
      }
      for (const headers of [{}, { Origin: `http://127.0.0.1:${port}` }, { 'Sec-Fetch-Site': 'same-origin' }, { 'Sec-Fetch-Site': 'none' }, { Host: `localhost:${port}`, Origin: `http://localhost:${port}` }, { Host: `[::1]:${port}` }]) {
        assert.equal((await httpReq(port, pathname, { headers })).status, 200, `${pathname} ${JSON.stringify(headers)}`);
      }
      assertText(await httpReq(port, pathname, { headers: { Host: 'attacker.example' } }), 421, 'Misdirected Request: unknown Host. If this is a name you use for this PC, add it to "allowedHosts" in config.json.', `${pathname} bad Host`);
    }
    assertText(await httpReq(port, '/status/selftest', { method: 'POST', headers: { 'X-TermPocket-Monitor': '1', 'X-Forwarded-For': '203.0.113.1' } }), 404, 'Not Found', 'selftest via a proxy');
  });

  test('405s and the self-test header', async () => {
    for (const method of ['POST', 'PUT', 'DELETE']) {
      const r = await httpReq(port, '/status', { method });
      assertText(r, 405, 'Method Not Allowed', `${method} /status`);
      assert.equal(r.headers.allow, 'GET, HEAD');
      const m = await httpReq(port, '/monitor/', { method });
      assertText(m, 405, 'Method Not Allowed', `${method} /monitor/`);
      assert.equal(m.headers.allow, 'GET, HEAD');
    }
    for (const method of ['GET', 'HEAD', 'PUT']) {
      const r = await httpReq(port, '/status/selftest', { method });
      assert.equal(r.status, 405, `${method} /status/selftest`);
      assert.equal(r.headers.allow, 'POST');
      assert.equal(r.body, method === 'HEAD' ? '' : 'Method Not Allowed');
    }
    for (const headers of [{}, { 'X-TermPocket-Monitor': 'yes' }, { 'X-TermPocket-Monitor': '0' }]) {
      assertText(await httpReq(port, '/status/selftest', { method: 'POST', headers }), 403, 'Forbidden: X-TermPocket-Monitor: 1 header required', `selftest ${JSON.stringify(headers)}`);
    }
  });

  test('/monitor: the four dashboard files with CSP, CORP and no-store; anything else 404', async () => {
    for (const [url, file, type] of ASSETS) {
      const r = await httpReq(port, url);
      assert.equal(r.status, 200, url);
      assert.equal(r.headers['content-type'], type, `${url}: Content-Type`);
      assert.equal(r.headers['cache-control'], 'no-store', `${url}: Cache-Control`);
      assert.equal(r.headers['content-security-policy'], MONITOR_CSP, `${url}: CSP`);
      assert.equal(r.headers['cross-origin-resource-policy'], 'same-origin', `${url}: CORP`);
      assert.equal(Number(r.headers['content-length']), r.buf.length, `${url}: Content-Length`);
      assertBase(r.headers, url);
      assert.ok(lf(r.buf).equals(lf(fs.readFileSync(path.join(NODE_MONITOR, file)))), `${url}: the dashboard file ${file}`);
      const head = await httpReq(port, url, { method: 'HEAD' });
      assert.equal(head.status, 200);
      assert.equal(head.body, '');
    }
    for (const url of ['/monitor/index.htm', '/monitor/x.js', '/monitor/monitor.js/', '/monitor//monitor.js', '/monitorx']) {
      const r = await httpReq(port, url);
      assert.equal(r.status, 404, `${url} → ${r.status}`);
    }
  });

  test('the self-test: one shared run; local and public steps (?m= on the public endpoint)', { timeout: 60_000 }, async () => {
    const post = () => httpReq(port, '/status/selftest', { method: 'POST', headers: { 'X-TermPocket-Monitor': '1' }, body: 'ignored', timeoutMs: 45_000 });
    // Hold the run at its public /healthz step (the stand-in holds it) while a second caller comes in.
    pub.hold();
    const marks = pub.lines.length;
    const first = post();
    await waitFor(() => pub.lines.slice(marks).some((l) => l.startsWith('GET /healthz')), 15_000, 'the run at its public step');
    const second = post();
    await delay(1500); // well inside the step's 5 s budget
    pub.release();
    const [a, b] = await Promise.all([first, second]);
    assert.equal(a.status, 200);
    assert.equal(a.headers['content-type'], 'application/json; charset=utf-8');
    assert.equal(a.headers['cache-control'], 'no-store');
    assert.equal(a.body, b.body, 'concurrent callers share one run');
    const r = JSON.parse(a.body);
    assert.deepEqual(Object.keys(r), ['ok', 'steps']);
    for (const s of r.steps) assert.deepEqual(Object.keys(s), ['name', 'ok', 'ms', 'detail']);
    assert.equal(r.steps[0].name, 'Local agent responds (/healthz)');
    assert.equal(r.steps[0].ok, true, JSON.stringify(r.steps[0]));
    assert.match(r.steps[1].name, /^Local WebSocket: auth \+ (sys\.info|pty\.list)$/);
    assert.equal(r.steps[1].ok, true, JSON.stringify(r.steps[1]));
    assert.ok(!a.body.includes(stack.token));
    {
      assert.equal(r.steps.length, 4, JSON.stringify(r.steps));
      assert.equal(r.steps[2].name, `Public endpoint reachable (${pub.url}/healthz)`);
      assert.equal(r.steps[2].ok, true, JSON.stringify(r.steps[2]));
      assert.match(r.steps[3].name, /^Public round trip \(phone path\): auth \+ /);
      assert.equal(r.steps[3].ok, true, JSON.stringify(r.steps[3]));
      assert.equal(r.ok, true);
      assert.ok(pub.lines.includes(`GET /healthz?m=${MACHINE_ID} HTTP/1.1`), JSON.stringify(pub.lines));
      assert.ok(pub.lines.includes(`GET /ws?m=${MACHINE_ID} HTTP/1.1`), JSON.stringify(pub.lines));
    }
    // The self-test's sockets never show as phones.
    const st = JSON.parse((await httpReq(port, '/status')).body);
    assert.ok(!st.phones.some((p) => p.client === 'selftest' || /^selftest/.test(p.client)), JSON.stringify(st.phones));
  });
});

describe('84 local monitor: no public URL', { skip: SKIP }, () => {
  after(closeAll);

  test('the self-test without a public URL: the public step says skipped', { timeout: 60_000 }, async () => {
    const stack = await startStack();
    const ts = await stack.nextLine((l) => l.t === 'tailscale', 'the tailscale line');
    const r = JSON.parse((await httpReq(stack.port, '/status/selftest', { method: 'POST', headers: { 'X-TermPocket-Monitor': '1' }, timeoutMs: 45_000 })).body);
    if (ts.state === 'off') {
      assert.equal(r.steps.length, 3);
      assert.deepEqual(r.steps[2], { name: 'Public access', ok: true, ms: 0, detail: 'skipped: no relay or public URL configured (local network only)' });
      assert.equal(JSON.parse((await httpReq(stack.port, '/status')).body).publicUrl, null);
    }
    await stack.close();
  });
});

describe('84 dashboard files: agent/monitor and crates/tp-door/assets/monitor', () => {
  test('byte-equal (line endings aside) while both exist', (t) => {
    const names = fs.readdirSync(NODE_MONITOR).sort();
    assert.deepEqual(names, ['icon.svg', 'index.html', 'monitor.css', 'monitor.js']);
    if (!fs.existsSync(DOOR_MONITOR)) {
      t.diagnostic('crates/tp-door/assets/monitor does not exist yet');
      return;
    }
    assert.deepEqual(fs.readdirSync(DOOR_MONITOR).sort(), names);
    for (const f of names) {
      assert.ok(lf(fs.readFileSync(path.join(NODE_MONITOR, f))).equals(lf(fs.readFileSync(path.join(DOOR_MONITOR, f)))), `${f} differs`);
    }
  });
});
