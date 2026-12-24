// Conformance 05 (M7, m67-spec §11.4): the managed front door as the desktop host sees it — stdout carries JSON
// lines only (ready, pair, relay, tailscale, pair.request / pair.done, device.connected, fatal), stdin carries
// control lines (pair.decide), a failed start says why (`fatal` EADDRINUSE / ECONFIG, exit != 0), stdin EOF ends
// it with exit 0 (SIGTERM too, macOS), and terminals outlive it (they live in termpocket-ptyd).
// Black-box on both targets (target.mjs): node = Node + the services binary, rust = the one process.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import net from 'node:net';
import path from 'node:path';

import {
  closeAll,
  httpReq,
  IS_WIN,
  launchFrontDoor,
  localPeer,
  MACHINE_ID,
  pairDevice,
  pidAlive,
  rpc,
  SKIP,
  SKIP_PTYD,
  startStack,
  tempHome,
  viaRelay,
  waitFor,
  wsPeer,
} from './lib.mjs';

const SHELL = IS_WIN ? 'cmd.exe' : '/bin/sh';
const REQ_RE = /^r_[A-Za-z0-9_-]{8,40}$/;

describe('05 managed front door', { skip: SKIP }, () => {
  let stack;
  let local;
  before(async () => {
    stack = await startStack();
    local = await localPeer(stack);
  });
  after(closeAll);

  test('stdout: JSON lines only; ready, then pair; relay and tailscale lines', async () => {
    const own = () => stack.lines.filter((l) => l.src === 'engine');
    const ready = own().find((l) => l.t === 'ready');
    assert.ok(ready, 'a ready line');
    assert.deepEqual(Object.keys(ready).sort(), ['host', 'machineId', 'port', 't', 'version']);
    assert.equal(ready.machineId, MACHINE_ID);
    assert.equal(ready.host, '127.0.0.1');
    assert.equal(ready.port, stack.port);
    assert.ok(Number.isInteger(ready.port) && ready.port > 0);
    assert.match(ready.version, /^\d+\.\d+\.\d+/);
    const pair = own().find((l) => l.t === 'pair');
    assert.deepEqual({ ...pair }, { t: 'pair', url: `http://127.0.0.1:${stack.port}/pair` });
    assert.ok(own().indexOf(ready) < own().indexOf(pair), 'ready comes before pair');
    // No relay.json: one `relay` line says off (from whichever process runs the relay on this stack).
    const relay = await waitFor(() => stack.allLines.find((l) => l.t === 'relay'), 20_000, 'a relay line');
    assert.equal(relay.state, 'off', JSON.stringify(relay));
    // Tailscale is looked for once: off on a runner without it, else on with its https URL.
    const ts = await waitFor(() => stack.lines.find((l) => l.t === 'tailscale'), 30_000, 'a tailscale line');
    if (ts.state === 'on') assert.match(ts.url, /^https:\/\//);
    else assert.deepEqual({ ...ts }, { t: 'tailscale', state: 'off' });
    // Nothing but JSON objects ever reached stdout; no fatal after ready.
    assert.deepEqual(stack.notJson, []);
    assert.ok(!stack.lines.some((l) => l.t === 'fatal'));
    // /healthz answers with the same version.
    const h = await httpReq(stack.port, '/healthz');
    assert.deepEqual(JSON.parse(h.body), { ok: true, version: ready.version });
  });

  test('pair.request / pair.decide / pair.done; device.connected; bad control lines are ignored', async () => {
    // Allowed from the host's dialog (the stdin control line).
    const allowed = await pairDevice(stack, local, { name: 'Host Allowed', decide: 'host' });
    const reqLine = stack.lines.find((l) => l.t === 'pair.request' && l.req === allowed.req);
    assert.ok(reqLine, 'a pair.request line');
    assert.deepEqual({ ...reqLine }, { t: 'pair.request', ...allowed.pending });
    assert.match(reqLine.req, REQ_RE);
    assert.equal(reqLine.name, 'Host Allowed');
    assert.equal(reqLine.kind, 'phone');
    assert.equal(reqLine.via, 'relay');
    assert.equal(reqLine.ip, '203.0.113.9');
    assert.ok(Number.isInteger(reqLine.expires) && reqLine.expires > Date.now());
    assert.equal(allowed.result.ok, true);
    assert.deepEqual(await allowed.phone.closed, { code: 1000, reason: 'paired' });
    const done = await stack.nextLine((l) => l.t === 'pair.done' && l.req === allowed.req, 'pair.done (allowed)');
    assert.deepEqual({ ...done }, { t: 'pair.done', req: allowed.req, result: 'allowed', deviceId: allowed.deviceId });

    // The new device connects: one device.connected line.
    const before = Date.now();
    const peer = await wsPeer(stack.port, { headers: viaRelay() });
    const res = await peer.req('auth', { token: allowed.token, client: 'conformance' });
    assert.equal(res.ok, true, JSON.stringify(res));
    const conn = await stack.nextLine((l) => l.t === 'device.connected' && l.id === allowed.deviceId, 'device.connected');
    assert.deepEqual(Object.keys(conn).sort(), ['at', 'id', 'kind', 'name', 't', 'via']);
    assert.equal(conn.name, 'Host Allowed');
    assert.equal(conn.kind, 'phone');
    assert.equal(conn.via, 'relay');
    assert.ok(Number.isInteger(conn.at) && conn.at >= before - 5_000 && conn.at <= Date.now() + 5_000, `at ${conn.at}`);
    await peer.close();

    // Denied from the host's dialog: 4403 "denied", pair.done denied.
    const denied = await pairDevice(stack, local, { name: 'Host Denied', decide: 'host', allow: false });
    assert.equal(denied.result.ok, false);
    assert.equal(denied.result.code, 'E_DENIED');
    assert.deepEqual(await denied.phone.closed, { code: 4403, reason: 'denied' });
    const done2 = await stack.nextLine((l) => l.t === 'pair.done' && l.req === denied.req, 'pair.done (denied)');
    assert.deepEqual({ ...done2 }, { t: 'pair.done', req: denied.req, result: 'denied' });

    // Malformed control lines, an unknown request and an already decided one change nothing.
    stack.engine.child.stdin.write('not json\n{"t":"pair.decide"}\n{"t":"pair.decide","req":"x","allow":true}\n');
    stack.control({ t: 'pair.decide', req: 'r_unknownrequest00', allow: true });
    stack.control({ t: 'pair.decide', req: allowed.req, allow: false });
    stack.control({ t: 'nope' });
    const h = await httpReq(stack.port, '/healthz');
    assert.equal(h.status, 200, 'still serving');
    const list = await local.ok('devices.list', {});
    assert.deepEqual(
      list.devices.map((d) => d.name),
      ['Host Allowed'],
    );
    assert.deepEqual(list.pending, []);
    assert.deepEqual(stack.notJson, []);
  });

  test('a port in use: one fatal line EADDRINUSE, exit != 0, no ready', async () => {
    const blocker = net.createServer();
    await new Promise((resolve, reject) => {
      blocker.once('error', reject);
      blocker.listen(0, '127.0.0.1', resolve);
    });
    const port = blocker.address().port;
    try {
      const { home, data } = tempHome();
      const fd = launchFrontDoor({ home, data, env: { TERMPOCKET_PORT: String(port) } });
      const { code } = await fd.exited;
      await fd.outEnded;
      assert.notEqual(code, 0);
      const fatal = fd.lines.find((l) => l.t === 'fatal');
      assert.ok(fatal, `a fatal line (stdout: ${JSON.stringify(fd.lines)})\n${fd.stderr().slice(-2000)}`);
      assert.deepEqual({ ...fatal }, { t: 'fatal', message: `port ${port} on 127.0.0.1 is already in use`, code: 'EADDRINUSE', port });
      assert.ok(!fd.lines.some((l) => l.t === 'ready'), 'no ready line');
      assert.equal(fd.lines.filter((l) => l.t === 'fatal').length, 1);
      assert.deepEqual(fd.notJson, []);
    } finally {
      await new Promise((r) => blocker.close(() => r()));
    }
  });

  test('a config.json that cannot be read: fatal ECONFIG with the reason, exit != 0', async () => {
    for (const [raw, tail] of [
      ['{ "port": 0, ', 'is not valid JSON: '],
      ['[1, 2]\n', 'must contain a JSON object'],
    ]) {
      const { home, data } = tempHome({ raw });
      const fd = launchFrontDoor({ home, data });
      const { code } = await fd.exited;
      await fd.outEnded;
      assert.notEqual(code, 0);
      const fatal = fd.lines.find((l) => l.t === 'fatal');
      assert.ok(fatal, `a fatal line for ${JSON.stringify(raw)}\n${fd.stderr().slice(-2000)}`);
      assert.deepEqual(Object.keys(fatal).sort(), ['code', 'message', 't']);
      assert.equal(fatal.code, 'ECONFIG');
      const prefix = `cannot load config: config file ${path.join(home, 'config.json')} ${tail}`;
      assert.ok(fatal.message.startsWith(prefix), `${JSON.stringify(fatal.message)} starts with ${JSON.stringify(prefix)}`);
      assert.ok(!fd.lines.some((l) => l.t === 'ready'));
      assert.deepEqual(fd.notJson, []);
    }
  });

  test('SIGTERM: a clean stop with exit 0', { skip: IS_WIN ? 'Windows has no SIGTERM for a child (TerminateProcess)' : false }, async () => {
    const s = await startStack();
    s.engine.child.kill('SIGTERM');
    const r = await s.engine.exited;
    assert.deepEqual(r, { code: 0, signal: null });
    await s.close();
  });
});

describe('05 managed front door: terminals outlive it', { skip: SKIP_PTYD }, () => {
  after(closeAll);

  test('stdin EOF → exit 0; the terminal keeps running in ptyd and is listed again after the restart', { timeout: 120_000 }, async () => {
    const stack = await startStack({ ptyd: true });
    const c = await rpc(stack.port, stack.token, { device: 'Managed 05' });
    const s = await c.call('pty.create', { shell: SHELL, cols: 80, rows: 24, title: 'outlives' });
    const infos = stack.ptydInfos();
    assert.ok(infos.length >= 1, 'a ptyd info file');
    const ptydPids = infos.map((x) => x.info.pid);
    await c.close();
    const r = await stack.stopEngine();
    assert.equal(r.code, 0, `exit code on stdin EOF (${JSON.stringify(r)})`);
    for (const pid of ptydPids) assert.ok(pidAlive(pid), `ptyd ${pid} still runs`);
    await stack.startEngine();
    const c2 = await rpc(stack.port, stack.token, { device: 'Managed 05 again' });
    const list = await waitFor(async () => {
      const l = await c2.call('pty.list', {});
      return l.some((x) => x.id === s.id) ? l : null;
    }, 30_000, 'the terminal listed after the restart');
    const again = list.find((x) => x.id === s.id);
    assert.equal(again.uid, s.uid);
    assert.notEqual(again.exited, true);
    await c2.call('pty.kill', { id: s.id });
  });
});
