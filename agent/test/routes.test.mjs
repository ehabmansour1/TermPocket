// The desktop app's routes to other PCs (web/js/routes.js, M3 spec §8.1, §10.6): tryRoute against
// stand-in `ws` servers on 127.0.0.1 (the client is Node's global WebSocket), the pickRoute race,
// filterRoutes (D22), relayHealth, the localStorage cache, mergeContinue and offlineText.
// Nothing here reaches beyond loopback; localStorage is a Map stub.
import test from 'node:test';
import assert from 'node:assert/strict';
import http from 'node:http';
import { WebSocketServer } from 'ws';

const store = new Map();
globalThis.localStorage = {
  getItem: (k) => (store.has(k) ? store.get(k) : null),
  setItem: (k, v) => { store.set(k, String(v)); },
  removeItem: (k) => { store.delete(k); },
};

const {
  tryRoute, pickRoute, filterRoutes, relayHealth, cacheGet, cachePut, cacheDrop, mergeContinue,
  offlineText, httpOrigin, routeWsUrl, isVerifiedRoute, routeVerdict, othersOpenOn, sameRoutes, continueRows,
} = await import('../../web/js/routes.js');

const MID_A = '01JABCDEFGHJKMNPQRSTVWXYZA';
const MID_B = '01JABCDEFGHJKMNPQRSTVWXYZB';
const TOKEN = 'd_0123456789ABCDEFGHJKMNPQRS.abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQ';
const haveWebSocket = typeof globalThis.WebSocket === 'function';

/**
 * A stand-in PC: answers `auth` per `mode`, records the frames and close codes it saw.
 * mode: 'ok' | 'reject' | 'revoked-close' | 'offline' | 'unknown' | 'silent'
 */
async function standIn({ mode = 'ok', machineId = MID_A, hostname = 'DESKTOP-PC', delayMs = 0, recent = null } = {}) {
  const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise((resolve) => wss.once('listening', resolve));
  const seen = { auth: [], calls: [], closes: [], connections: 0 };
  wss.on('connection', (ws) => {
    seen.connections++;
    ws.on('close', (code) => seen.closes.push(code));
    if (mode === 'offline') { ws.close(4503, 'PC offline'); return; }
    if (mode === 'unknown') { ws.close(4503, 'unknown PC'); return; }
    ws.on('message', (data) => {
      let msg;
      try { msg = JSON.parse(String(data)); } catch { return; }
      if (msg.m === 'auth') {
        seen.auth.push(msg.p);
        if (mode === 'silent') return;
        setTimeout(() => {
          if (ws.readyState !== ws.OPEN) return;
          if (mode === 'reject') {
            ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: 'bad token' }));
            ws.close(4401, 'bad token');
          } else if (mode === 'revoked-close') {
            ws.close(4401, 'revoked');
          } else {
            ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: { machineId, hostname, features: ['pty', 'workspace'], deviceId: 'd_X', routes: [] } }));
            if (mode === 'close-after-auth') setTimeout(() => ws.close(1001, 'going away'), 50);
          }
        }, delayMs);
        return;
      }
      seen.calls.push({ m: msg.m, p: msg.p });
      if (msg.m === 'workspace.recent') ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: recent || [] }));
      else ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: `unknown method: ${msg.m}`, code: 'E_NOMETHOD' }));
    });
  });
  const port = wss.address().port;
  return {
    url: `ws://127.0.0.1:${port}/ws`,
    seen,
    close: () => new Promise((resolve) => { for (const c of wss.clients) c.terminate(); wss.close(() => resolve()); }),
  };
}

/** A port nobody listens on. */
async function deadUrl() {
  const s = http.createServer();
  await new Promise((resolve) => s.listen(0, '127.0.0.1', resolve));
  const { port } = s.address();
  await new Promise((resolve) => s.close(resolve));
  return `ws://127.0.0.1:${port}/ws`;
}

const waitFor = async (test, ms = 2000) => {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (test()) return true; await new Promise((r) => setTimeout(r, 10)); }
  return test();
};

test('routes: tryRoute ok sends a probe auth and checks the machine', { skip: !haveWebSocket }, async () => {
  const pc = await standIn();
  try {
    const r = await tryRoute(pc.url, { token: TOKEN, device: 'LAPTOP-B', machineId: MID_A, timeoutMs: 3000 });
    assert.equal(r.ok, true);
    assert.equal(r.url, pc.url);
    assert.equal(r.info.machineId, MID_A);
    assert.deepEqual(pc.seen.auth[0], { token: TOKEN, client: 'desktop', device: 'LAPTOP-B', probe: true });
    assert.ok(await waitFor(() => pc.seen.closes.includes(1000)), 'closed with 1000');
    // probe:false leaves the flag out
    await tryRoute(pc.url, { token: TOKEN, machineId: MID_A, probe: false, timeoutMs: 3000 });
    assert.equal('probe' in pc.seen.auth[1], false);
    assert.equal('device' in pc.seen.auth[1], false);
  } finally { await pc.close(); }
});

test('routes: tryRoute reports a wrong PC, offline, unknown PC, rejected and revoked', { skip: !haveWebSocket }, async () => {
  const other = await standIn({ machineId: MID_B, hostname: 'OTHER-PC' });
  const off = await standIn({ mode: 'offline' });
  const unk = await standIn({ mode: 'unknown' });
  const rej = await standIn({ mode: 'reject' });
  const rev = await standIn({ mode: 'revoked-close' });
  try {
    const w = await tryRoute(other.url, { token: TOKEN, machineId: MID_A, timeoutMs: 3000 });
    assert.equal(w.ok, false);
    assert.equal(w.reason, 'wrong-pc');
    assert.match(w.detail, /OTHER-PC/);
    // no expected id → any PC is fine
    assert.equal((await tryRoute(other.url, { token: TOKEN, timeoutMs: 3000 })).ok, true);
    assert.equal((await tryRoute(off.url, { token: TOKEN, timeoutMs: 3000 })).reason, 'offline');
    assert.equal((await tryRoute(unk.url, { token: TOKEN, timeoutMs: 3000 })).reason, 'unknown-pc');
    const r = await tryRoute(rej.url, { token: TOKEN, timeoutMs: 3000 });
    assert.equal(r.reason, 'rejected');
    assert.equal(r.detail, 'bad token');
    assert.equal((await tryRoute(rev.url, { token: TOKEN, timeoutMs: 3000 })).reason, 'revoked');
  } finally {
    await Promise.all([other.close(), off.close(), unk.close(), rej.close(), rev.close()]);
  }
});

test('routes: tryRoute times out and reports an unreachable address', { skip: !haveWebSocket }, async () => {
  const pc = await standIn({ mode: 'silent' });
  try {
    const t0 = Date.now();
    const r = await tryRoute(pc.url, { token: TOKEN, timeoutMs: 300 });
    assert.equal(r.ok, false);
    assert.equal(r.reason, 'unreachable');
    assert.ok(Date.now() - t0 < 2000);
  } finally { await pc.close(); }
  const dead = await tryRoute(await deadUrl(), { token: TOKEN, timeoutMs: 3000 });
  assert.equal(dead.reason, 'unreachable');
  assert.equal((await tryRoute('https://not-a-socket', { token: TOKEN })).reason, 'unreachable');
});

test('routes: tryRoute runs `after` calls and keeps a failed call as error', { skip: !haveWebSocket }, async () => {
  const pc = await standIn({ recent: [{ ws: 'aaaaaaaaaaaaaaaa', name: 'proj' }] });
  try {
    const r = await tryRoute(pc.url, {
      token: TOKEN, machineId: MID_A, timeoutMs: 3000,
      after: (call, info) => { assert.equal(info.machineId, MID_A); return call('workspace.recent', { max: 20 }, 3000); },
    });
    assert.equal(r.ok, true);
    assert.deepEqual(r.value, [{ ws: 'aaaaaaaaaaaaaaaa', name: 'proj' }]);
    assert.deepEqual(pc.seen.calls[0], { m: 'workspace.recent', p: { max: 20 } });
    const bad = await tryRoute(pc.url, { token: TOKEN, timeoutMs: 3000, after: (call) => call('relay.share', {}, 3000) });
    assert.equal(bad.ok, true);
    assert.equal(bad.value, undefined);
    assert.equal(bad.error.code, 'E_NOMETHOD');
    assert.ok(await waitFor(() => pc.seen.closes.filter((c) => c === 1000).length === 2));
  } finally { await pc.close(); }
});

test('routes: a call after the PC closed the socket fails at once', { skip: !haveWebSocket }, async () => {
  const pc = await standIn({ mode: 'close-after-auth' });
  try {
    const t0 = Date.now();
    const r = await tryRoute(pc.url, {
      token: TOKEN, timeoutMs: 3000,
      after: async (call) => { await new Promise((res) => setTimeout(res, 300)); return call('workspace.recent', {}, 5000); },
    });
    assert.equal(r.ok, true);
    assert.ok(r.error instanceof Error);
    assert.ok(Date.now() - t0 < 2000, 'did not wait for the call timeout');
  } finally { await pc.close(); }
});

test('routes: pickRoute prefers Tailscale when it answers within a second', { skip: !haveWebSocket }, async () => {
  const ts = await standIn();
  const relay = await standIn();
  try {
    const r = await pickRoute([{ kind: 'tailscale', wsUrl: ts.url }, { kind: 'relay', wsUrl: `${relay.url}?m=${MID_A}` }], { token: TOKEN, machineId: MID_A });
    assert.equal(r.route.kind, 'tailscale');
    assert.equal(r.info.machineId, MID_A);
    await new Promise((res) => setTimeout(res, 1200));
    assert.equal(relay.seen.connections, 0, 'the relay was never tried');
    assert.equal(routeVerdict(r), 'ok');
  } finally { await Promise.all([ts.close(), relay.close()]); }
});

test('routes: pickRoute falls back to the relay when Tailscale does not answer', { skip: !haveWebSocket }, async () => {
  const ts = await standIn({ mode: 'silent' });
  const relay = await standIn();
  try {
    const t0 = Date.now();
    const r = await pickRoute([{ kind: 'tailscale', wsUrl: ts.url }, { kind: 'relay', wsUrl: `${relay.url}?m=${MID_A}` }], { token: TOKEN, machineId: MID_A });
    assert.equal(r.route.kind, 'relay');
    assert.ok(Date.now() - t0 >= 900, 'the relay started one second later');
    // A dead Tailscale route lets the relay start at once.
    const t1 = Date.now();
    const r2 = await pickRoute([{ kind: 'tailscale', wsUrl: await deadUrl() }, { kind: 'relay', wsUrl: `${relay.url}?m=${MID_A}` }], { token: TOKEN, machineId: MID_A });
    assert.equal(r2.route.kind, 'relay');
    assert.ok(Date.now() - t1 < 900);
  } finally { await Promise.all([ts.close(), relay.close()]); }
});

test('routes: pickRoute stops on a rejection from the relay, not from a typed address', { skip: !haveWebSocket }, async () => {
  const relayRej = await standIn({ mode: 'reject' });
  const manualOk = await standIn({ delayMs: 600 });
  const manualRej = await standIn({ mode: 'reject' });
  const relayOk = await standIn({ delayMs: 200 });
  try {
    const r = await pickRoute([
      { kind: 'relay', wsUrl: `${relayRej.url}?m=${MID_A}` }, { kind: 'manual', wsUrl: manualOk.url },
    ], { token: TOKEN, machineId: MID_A, delays: { relay: 0, manual: 0 } });
    assert.equal(r.route, undefined);
    assert.equal(r.final, 'rejected');
    assert.equal(routeVerdict(r), 'rejected');
    assert.deepEqual(r.failed.map((f) => [f.kind, f.reason]), [['relay', 'rejected']]);

    const r2 = await pickRoute([
      { kind: 'manual', wsUrl: manualRej.url }, { kind: 'relay', wsUrl: `${relayOk.url}?m=${MID_A}` },
    ], { token: TOKEN, machineId: MID_A, delays: { relay: 0, manual: 0 } });
    assert.equal(r2.route.kind, 'relay');
    // the refusal of the typed address is reported with the win (callers stop using that address)
    assert.deepEqual(r2.failed.map((f) => [f.kind, f.reason, f.manualRejected]), [['manual', 'unreachable', true]]);

    const r3 = await pickRoute([{ kind: 'manual', wsUrl: manualRej.url }], { token: TOKEN, delays: { manual: 0 } });
    assert.equal(r3.final, undefined);
    assert.equal(routeVerdict(r3), 'offline');
    assert.equal(r3.failed[0].reason, 'unreachable');
    assert.equal(r3.failed[0].manualRejected, true);

    // A relay route without ?m= is not verified either.
    const r4 = await pickRoute([{ kind: 'relay', wsUrl: relayRej.url }], { token: TOKEN, delays: { relay: 0 } });
    assert.equal(r4.final, undefined);
    assert.deepEqual(await pickRoute([], {}), { failed: [] });
  } finally { await Promise.all([relayRej.close(), manualOk.close(), manualRej.close(), relayOk.close()]); }
});

test('routes: isVerifiedRoute, httpOrigin, routeWsUrl', () => {
  assert.equal(isVerifiedRoute({ kind: 'tailscale', wsUrl: 'wss://pc.tail1234.ts.net/ws' }), true);
  assert.equal(isVerifiedRoute({ kind: 'relay', wsUrl: `wss://pc.example.com/ws?m=${MID_A}` }), true);
  assert.equal(isVerifiedRoute({ kind: 'relay', wsUrl: 'wss://pc.example.com/ws' }), false);
  assert.equal(isVerifiedRoute({ kind: 'manual', wsUrl: 'ws://192.168.1.20:8765/ws' }), false);
  assert.equal(httpOrigin(`wss://PC.example.com/ws?m=${MID_A}`), 'https://pc.example.com');
  assert.equal(httpOrigin('ws://127.0.0.1:8765/ws'), 'http://127.0.0.1:8765');
  assert.equal(httpOrigin('https://pc.example.com:443/'), 'https://pc.example.com');
  assert.equal(httpOrigin('ftp://x'), null);
  assert.equal(httpOrigin('nonsense'), null);
  assert.equal(routeWsUrl('https://pc.example.com', MID_A), `wss://pc.example.com/ws?m=${MID_A}`);
  assert.equal(routeWsUrl('http://127.0.0.1:8765'), 'ws://127.0.0.1:8765/ws');
  assert.equal(routeWsUrl('https://pc.example.com', 'bad!'), 'wss://pc.example.com/ws');
});

test('routes: filterRoutes keeps only trustworthy routes from the wire (D22)', () => {
  const wire = [
    { kind: 'tailscale', url: 'https://evil.example.com' },
    { kind: 'relay', url: 'https://other-relay.example.net' },
    { kind: 'manual', url: 'http://203.0.113.7:8765' },
  ];
  assert.deepEqual(filterRoutes(wire, { usedOrigin: 'wss://pc.example.com/ws?m=X' }), {});
  const good = [
    { kind: 'relay', url: 'https://pc.example.com' },
    { kind: 'tailscale', url: 'https://desk.tail1234.ts.net' },
    { kind: 'manual', url: 'http://203.0.113.7:8765' },
  ];
  assert.deepEqual(filterRoutes(good, { usedOrigin: `wss://pc.example.com/ws?m=${MID_A}` }),
    { tailscale: 'https://desk.tail1234.ts.net', relay: 'https://pc.example.com' });
  // a relay equal to the saved one is accepted although another route was used
  assert.deepEqual(filterRoutes(good, { usedOrigin: 'wss://desk.tail1234.ts.net/ws', saved: { relay: 'https://pc.example.com', manual: 'http://192.168.1.20:8765' } }),
    { tailscale: 'https://desk.tail1234.ts.net', relay: 'https://pc.example.com', manual: 'http://192.168.1.20:8765' });
  // http Tailscale and look-alike hosts are refused
  assert.deepEqual(filterRoutes([{ kind: 'tailscale', url: 'http://desk.tail1234.ts.net' }, { kind: 'tailscale', url: 'https://ts.net.example.com' }], {}), {});
  // saved routes the wire does not replace are kept
  assert.deepEqual(filterRoutes([], { saved: { tailscale: 'https://desk.tail1234.ts.net', manual: 'https://pc.example.com' } }),
    { tailscale: 'https://desk.tail1234.ts.net', manual: 'https://pc.example.com' });
  assert.equal(sameRoutes({ relay: 'https://pc.example.com' }, { relay: 'https://pc.example.com/' }), true);
  assert.equal(sameRoutes({ relay: 'https://pc.example.com' }, {}), false);
});

test('routes: relayHealth reads /healthz?m= and returns null on failure', async () => {
  const seen = [];
  const srv = http.createServer((req, res) => {
    seen.push(req.url);
    if (req.url.startsWith('/healthz?m=')) {
      res.writeHead(200, { 'Content-Type': 'application/json', 'Access-Control-Allow-Origin': '*' });
      res.end(JSON.stringify({ ok: true, relay: '1.1.0', multi: true, online: false, pcOnline: false, lastSeen: 1766400000000, default: true }));
    } else if (req.url === '/healthz') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, relay: '1.0.0', pcOnline: true }));
    } else { res.writeHead(404); res.end(); }
  });
  await new Promise((resolve) => srv.listen(0, '127.0.0.1', resolve));
  const origin = `http://127.0.0.1:${srv.address().port}`;
  try {
    assert.deepEqual(await relayHealth(origin, MID_A), { online: false, lastSeen: 1766400000000, relay: '1.1.0', multi: true });
    assert.equal(seen[0], `/healthz?m=${MID_A}`);
    assert.deepEqual(await relayHealth(`${origin.replace('http', 'ws')}/ws`, null), { online: true, lastSeen: null, relay: '1.0.0', multi: false });
    assert.equal(await relayHealth(await deadUrl(), MID_A, { timeoutMs: 1000 }), null);
    assert.equal(await relayHealth('not a url', MID_A), null);
  } finally { await new Promise((resolve) => srv.close(resolve)); }
});

test('routes: cache helpers (no tokens, trimmed Recent, flag removal)', () => {
  store.clear();
  assert.equal(cacheGet('m1'), null);
  const recent = Array.from({ length: 30 }, (_, i) => ({
    ws: `ws${String(i).padStart(14, '0')}`, name: `p${i}`, roots: ['C:\\a', 'C:\\b'], lastOpened: 1000 + i,
    openOn: [{ device: 'LAPTOP-B', deviceId: 'd_1', via: 'relay', since: 5, extra: 'x' }], terminals: { live: 2, attention: 1 }, folders: ['x'],
  }));
  cachePut('m1', { lastSeen: 123, route: 'relay', rejected: true, recent, token: 'secret' });
  const c = cacheGet('m1');
  assert.equal(c.lastSeen, 123);
  assert.equal(c.rejected, true);
  assert.equal(c.token, undefined);
  assert.equal(c.recent.length, 20);
  assert.deepEqual(c.recent[0], { ws: recent[0].ws, name: 'p0', roots: ['C:\\a'], lastOpened: 1000, openOn: [{ device: 'LAPTOP-B', deviceId: 'd_1', via: 'relay', since: 5 }], terminals: { live: 2, attention: 1 } });
  assert.ok(c.at > 0);
  cachePut('m1', { rejected: undefined, lastSeen: 456 });
  assert.equal('rejected' in cacheGet('m1'), false);
  assert.equal(cacheGet('m1').lastSeen, 456);
  assert.equal(cacheGet('m1').recent.length, 20);
  assert.ok(!store.get('termpocket.pcs.m1').includes('secret'));
  cacheDrop('m1');
  assert.equal(cacheGet('m1'), null);
  store.set('termpocket.pcs.bad', '{not json');
  assert.equal(cacheGet('bad'), null);
});

test('routes: mergeContinue filters this device, marks offline rows and caps the list', () => {
  const desk = { id: 'local', name: 'DESKTOP-PC', local: true };
  const lap = { id: 'm-lap', name: 'LAPTOP-B', local: false };
  const e = (ws, extra = {}) => ({ ws, name: ws, roots: [`C:\\${ws}`], lastOpened: 100, openOn: [], terminals: { live: 0, attention: 0 }, ...extra });
  const rows = mergeContinue([
    {
      pc: desk, offline: false, myDeviceId: 'local',
      recent: [
        e('mine', { openOn: [{ device: 'DESKTOP-PC', deviceId: 'local', via: 'direct', since: 1 }] }), // only me → not continue
        e('other', { openOn: [{ device: 'DESKTOP-PC', deviceId: 'local' }, { device: 'LAPTOP-B', deviceId: 'd_L' }], lastOpened: 300 }),
        e('terms', { terminals: { live: 2, attention: 0 }, lastOpened: 200 }),
        e('bell', { terminals: { live: 1, attention: 1 }, lastOpened: 50 }),
        e('gone', { missing: true, terminals: { live: 3 } }),
        e('quiet'),
        e('asleep', { terminals: { live: 0, attention: 0, dormant: 2 }, lastOpened: 150 }), // ended by a reboot (M5)
      ],
    },
    {
      pc: lap, offline: true, myDeviceId: 'd_ME',
      recent: [e('l1', { lastOpened: 10 }), e('l2', { lastOpened: 30 }), e('l3', { lastOpened: 20 }), e('l4', { lastOpened: 5, openOn: [{ device: 'SOMEONE', deviceId: 'd_Z' }] })],
    },
  ], { myDevice: 'DESKTOP-PC', max: 8 });
  assert.deepEqual(rows.map((r) => r.ws), ['bell', 'other', 'terms', 'asleep', 'l2', 'l3', 'l4']);
  assert.deepEqual(rows[1].others, ['LAPTOP-B']);
  assert.equal(rows[0].attention, 1);
  assert.equal(rows[2].live, 2);
  assert.equal(rows[3].dormant, 2);
  assert.equal(rows[2].dormant, 0);
  assert.equal(rows[4].offline, true);
  assert.equal(rows[0].offline, false);
  assert.equal(rows[4].pc.name, 'LAPTOP-B');
  assert.equal(mergeContinue([{ pc: lap, offline: true, recent: [e('a'), e('b'), e('c'), e('d')] }], { max: 2 }).length, 2);
  // own device on a remote PC: filtered by its d_ id even under another name
  assert.deepEqual(othersOpenOn([{ device: 'Renamed', deviceId: 'd_ME' }, { device: 'PHONE', deviceId: 'legacy' }], { myDeviceId: 'd_ME', myDevice: 'LAPTOP-B' }), ['PHONE']);
  // "legacy"/"local" ids are shared: the name decides
  assert.deepEqual(othersOpenOn([{ device: 'PHONE-1', deviceId: 'legacy' }, { device: 'LAPTOP-B', deviceId: 'legacy' }], { myDeviceId: 'legacy', myDevice: 'laptop-b' }), ['PHONE-1']);
  // no ids at all (an older PC): by name
  assert.deepEqual(othersOpenOn([{ device: 'LAPTOP-B' }, { device: 'PHONE' }], { myDevice: 'LAPTOP-B' }), ['PHONE']);
});

test('routes: offlineText', () => {
  const now = new Date(2026, 11, 23, 15, 0).getTime();
  assert.equal(offlineText('DESKTOP-PC', new Date(2026, 11, 23, 12, 40).getTime(), now), 'DESKTOP-PC is offline since 12:40');
  assert.equal(offlineText('DESKTOP-PC', new Date(2026, 11, 21, 9, 5).getTime(), now), 'DESKTOP-PC is offline since Mon 09:05');
  assert.equal(offlineText('DESKTOP-PC', new Date(2026, 11, 3, 9, 5).getTime(), now), 'DESKTOP-PC is offline since Dec 3');
  assert.equal(offlineText('DESKTOP-PC', null, now), 'DESKTOP-PC is offline (not seen yet)');
  assert.equal(offlineText('', 0, now), 'The PC is offline (not seen yet)');
});

test('routes: continueRows lists every mirrored project of an offline PC (2.4, D11)', () => {
  const now = new Date(2026, 11, 23, 15, 0).getTime();
  const at = (h, m) => new Date(2026, 11, 23, h, m).getTime();
  const PC = 'pcEngine0001';
  const OTHER = 'otherEngine01';
  const machines = [
    { id: 'm-pc', name: 'WINDOWS-PC', machineId: PC, offline: true },
    { id: 'm-on', name: 'ONLINE-PC', machineId: OTHER, offline: false },
  ];
  // Five copies (more than the 3 cached folders mergeContinue shows for an offline PC).
  const links = [];
  for (let i = 1; i <= 5; i++) {
    links.push({ ws: `w${i}`, root: `/Users/me/Copies/proj${i}`, peer: { machineId: PC, ws: `pcw${i}` }, lastGet: at(14, i), lastUp: null });
  }
  links.push({ ws: 'wo', root: '/Users/me/Copies/other', peer: { machineId: OTHER, ws: 'x' }, lastGet: at(14, 9) });
  links.push({ ws: 'w1', root: '/dup', peer: { machineId: PC, ws: 'pcw1' } }); // a second link of the same copy
  const mirror = { peers: [{ machineId: PC, on: true, repos: [
    { name: 'proj-one', ws: 'w1', state: 'copied' },
    { name: 'fresh', ws: 'w6', top: '/Users/me/Copies/fresh', state: 'copied' }, // cloned, no link yet
    { name: 'waiting', state: 'waiting' },
  ] }] };
  const rows = continueRows(machines, mirror, { links }, { here: 'This Mac', now });
  assert.equal(rows.length, 6);
  assert.ok(rows.every((r) => r.pc.id === 'm-pc' && r.pc.engineId === PC));
  assert.deepEqual(rows.map((r) => r.ws), ['w5', 'w4', 'w3', 'w2', 'w1', 'w6']);
  assert.equal(rows[0].text, 'proj5 · copy on this Mac · from 14:05');
  assert.equal(rows[4].text, 'proj-one · copy on this Mac · from 14:01');
  assert.equal(rows[4].peerWs, 'pcw1');
  assert.equal(rows[5].text, 'fresh · copy on this Mac');
  assert.equal(rows[5].root, '/Users/me/Copies/fresh');
  // without sync.mirror.get (a window of another PC): the links alone; an older day shows the weekday
  const old = continueRows(machines, null, [{ ws: 'w1', root: 'C:\\Copies\\api', peer: { machineId: PC, ws: 'p' }, lastGet: new Date(2026, 11, 21, 9, 5).getTime() }], { here: 'This PC', now });
  assert.deepEqual(old.map((r) => r.text), ['api · copy on this PC · from Mon 09:05']);
  // an online PC, a PC without an engine id, nothing given
  assert.deepEqual(continueRows([{ id: 'x', name: 'X', machineId: PC, offline: false }], mirror, links, { now }), []);
  assert.deepEqual(continueRows([{ id: 'x', name: 'X', offline: true }], mirror, links, { now }), []);
  assert.deepEqual(continueRows(null, null, null), []);
});
