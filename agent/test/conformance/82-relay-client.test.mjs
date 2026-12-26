// Conformance 82: the relay client (m67-spec §11.4; PROTOCOL.md §10.14): the front door runs it, and every case
// asserts that (requireOwner; up to M7 Node ran it on the "svc" stack and tp-door on the "door" stack, §10.19).
// A scriptable stand-in relay (standin.mjs: raw `ws` servers on 127.0.0.1), the same behind a
// TLS front with the test CA (tlsfront.mjs), and the real relay 1.2 (relay/server.js, temp RELAY_DATA).
// Observes: ?m=/default=0, &m= on data sockets, the local leg's headers (/status.phones ip/via), retries after
// HTTP 401/502, a silent relay, a 1.0 hello, ≤ 3 pairing tags resent after a reconnect, close 4000 and the
// replaced delay, relay.set/makeDefault/share guards and texts, relay.json .bak/.removed, exactly one control
// socket per machine id, relayed close codes and reasons, the key never in stack.log, `nodeFallback`, and the
// relay's update push (relay 1.5: {t:"update",version} → one `update` stdout line, for a valid version only).
// Never the user's relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';

import {
  closeAll,
  delay,
  expectedOwner,
  knobTest,
  gitAvailable,
  makeClones,
  REAL_TMP,
  RELAY_AVAILABLE,
  rejectsWith,
  requireOwner,
  rpc,
  SKIP,
  skipOrFail,
  skipUnlessRequired,
  STACK_KIND,
  startRelay,
  startStack,
  syncStoredForm,
  waitFor,
  writeSyncKeyFile,
} from './lib.mjs';

// Tests whose stack runs with a front-door knob: skipped on the release binary (node-only.json "release-binary").
const ktest = knobTest('82-relay-client.test.mjs', test);
import { startStandIn } from './standin.mjs';
import { CA_PEM, startTlsFront } from './tlsfront.mjs';

/** `promise`, or an error naming the step after `ms` (so a hang says where it is). */
function within(promise, ms, what) {
  let t;
  const late = new Promise((_, reject) => {
    t = setTimeout(() => reject(new Error(`timed out after ${ms} ms: ${what}`)), ms);
  });
  return Promise.race([promise, late]).finally(() => clearTimeout(t));
}

const A_ID = '01RELAYCLIENT00000000000A1';
const T_ID = '01RELAYCLIENT00000000000T1';
const R_ID = '01RELAYCLIENT00000000000R1';
const U_ID = '01RELAYCLIENT00000000000U1';
const F_A = '01RELAYFALLBACK000000000A1';
const F_B = '01RELAYFALLBACK000000000B1';
const STEP = { timeout: 60_000 };
/** close 4000: Node waits REPLACED_RETRY_MS (30 s); the door takes the --test-relay-retry-ms knob. */
const REPLACED_MS = STACK_KIND === 'door' ? 2000 : 30_000;
const KNOBS = ['--test-relay-retry-ms', String(REPLACED_MS)];

const skip = SKIP || skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)');

/** The first line after `mark` (an index into stack.lines) matching `pred`. */
function lineAfter(stack, mark, pred, what, ms = 30_000) {
  return waitFor(() => stack.lines.slice(mark).find(pred), ms, `${what}\n--- stack stderr ---\n${stack.log.slice(-3000)}`);
}
const relayLine = (state, extra = () => true) => (l) => l.t === 'relay' && l.state === state && extra(l);
const statusOf = async (stack) => (await fetch(`http://127.0.0.1:${stack.port}/status`)).json();

describe('82 the relay client against a stand-in relay', { skip, timeout: 600_000 }, () => {
  let sr;
  let A;
  let local;
  const ctl = () => sr.agents.filter((a) => a.ws && a.query.get('m') === A_ID);

  before(async () => {
    sr = await startStandIn();
  });
  after(async () => {
    await closeAll();
    await sr?.close();
  });

  ktest('1 one control socket: /agent?m=<id>&default=0 with the key; hello → connected; owner asserted', STEP, async () => {
    A = await startStack({ machineId: A_ID, relay: { url: sr.url, key: sr.key, mayDefault: false }, knobs: KNOBS });
    const line = await A.nextLine(relayLine('connected', (l) => l.multi === true), 'relay connected');
    assert.equal(line.url, sr.http, 'the relay line carries the http(s) origin');
    assert.equal(line.version, '1.2.0');
    assert.equal(line.isDefault, false);
    const a = await sr.waitAgent((x) => x.query.get('m') === A_ID);
    assert.equal(a.query.get('default'), '0');
    assert.equal(a.headers.authorization, `Bearer ${sr.key}`);
    requireOwner(A, 'relay', expectedOwner(A, 'relay'), { file: '82-relay-client.test.mjs', agentHeaders: ctl().map((x) => x.headers) });
    local = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
  });

  ktest('2 exactly one agent connection per machine id (no second client in the other process)', STEP, async () => {
    await delay(3000);
    assert.equal(ctl().length, 1, `control sockets: ${ctl().length}`);
    assert.equal(sr.live().length, 1);
  });

  ktest('3 pairing tags: at most 3, sent again after a reconnect', STEP, async () => {
    for (let i = 0; i < 4; i++) await local.call('pair.begin', {});
    const a = sr.live()[0];
    const pairs = () => a.msgs.filter((x) => x.t === 'pair');
    await waitFor(() => pairs().at(-1)?.tags.length === 3 || null, 10_000, 'three tags');
    // Each pair.begin sends the tags again, and the last one may still be on its way: wait until
    // they stop changing for 1 s, then compare against the newest.
    let seen = -1;
    while (pairs().length !== seen) {
      seen = pairs().length;
      await delay(1000);
    }
    const tags = pairs().at(-1).tags;
    assert.equal(tags.length, 3, JSON.stringify(tags));
    assert.ok(tags.every((t) => /^[0-9a-f]{32}$/.test(t)), JSON.stringify(tags));
    sr.closeAgents(1011, 'test reconnect');
    const b = await sr.waitAgent((x) => x !== a && x.query.get('m') === A_ID, 20_000, 'a new control socket');
    const again = await waitFor(() => b.msgs.find((x) => x.t === 'pair'), 10_000, 'the tags again');
    assert.deepEqual([...again.tags].sort(), [...tags].sort());
  });

  ktest('4 a phone through the relay: data socket with &m= and the key; the local leg says relay + the phone address', STEP, async () => {
    const a = await sr.waitAgent((x) => x.query.get('m') === A_ID);
    const phone = await sr.openPhone(a, { ip: '203.0.113.5' });
    assert.equal(phone.data.query.get('m'), A_ID);
    assert.equal(phone.data.headers.authorization, `Bearer ${sr.key}`);
    const r = await phone.call('auth', { token: A.token, client: 'conformance' });
    assert.ok(Array.isArray(r.features));
    const st = await statusOf(A);
    const p = st.phones.find((x) => x.ip === '203.0.113.5');
    assert.ok(p, JSON.stringify(st.phones));
    assert.equal(p.via, 'relay');
    phone.close();
  });

  ktest('5 relayed close codes and reasons reach the phone: 4401 legacy pairing turned off, 4429 too many failed auth attempts', { timeout: 90_000 }, async () => {
    const a = await sr.waitAgent((x) => x.query.get('m') === A_ID);
    await within(local.call('devices.legacy', { enabled: false }), 15_000, 'devices.legacy off');
    try {
      const p = await within(sr.openPhone(a, { ip: '203.0.113.20' }), 20_000, 'the legacy phone\'s data socket');
      p.request('auth', { token: A.token, client: 'conformance' }).catch(() => {});
      assert.deepEqual(await within(p.closed, 15_000, 'the legacy phone closed'), { code: 4401, reason: 'legacy pairing turned off' });
    } finally {
      await within(local.call('devices.legacy', { enabled: true }), 15_000, 'devices.legacy on');
    }
    for (let i = 0; i < 10; i++) {
      const p = await within(sr.openPhone(a, { ip: '203.0.113.66' }), 20_000, `phone ${i + 1}'s data socket`);
      p.request('auth', { token: 'x'.repeat(43), client: 'conformance' }).catch(() => {});
      assert.equal((await within(p.closed, 15_000, `phone ${i + 1} closed (bad token)`)).code, 4401, `phone ${i + 1}`);
    }
    const blocked = await within(sr.openPhone(a, { ip: '203.0.113.66' }), 20_000, 'the blocked phone\'s data socket');
    assert.deepEqual(await within(blocked.closed, 15_000, 'the blocked phone closed (4429)'), { code: 4429, reason: 'too many failed auth attempts' });
  });

  ktest('6 HTTP 401, then HTTP 502 from the relay: an error line each, then a retry connects', { timeout: 90_000 }, async () => {
    for (const status of [401, 502]) {
      const mark = A.lines.length;
      let refused = 0;
      sr.refuse = (kind) => (kind === 'agent' && refused++ < 1 ? status : null);
      sr.closeAgents(1011, 'test');
      const err = await lineAfter(A, mark, relayLine('error', (l) => new RegExp(`HTTP ${status}`).test(l.detail ?? '')), `error HTTP ${status}`);
      assert.ok(!JSON.stringify(err).includes(sr.key));
      await lineAfter(A, mark, relayLine('connected'), `connected after ${status}`, 45_000);
      sr.refuse = null;
    }
  });

  ktest('7 close 4000 (replaced): an error line, and the next attempt waits at least the replaced delay', { timeout: REPLACED_MS + 60_000 }, async () => {
    const before = sr.agents.length;
    const mark = A.lines.length;
    const t0 = Date.now();
    sr.closeAgents(4000, 'replaced');
    await lineAfter(A, mark, relayLine('error', (l) => /another PC with the same machine id/.test(l.detail ?? '')), 'the replaced error');
    const next = await waitFor(() => sr.agents.slice(before).find((x) => x.query.get('m') === A_ID), REPLACED_MS + 30_000, 'the next attempt');
    assert.ok(next.at - t0 >= REPLACED_MS - 300, `retried after ${next.at - t0} ms (replaced delay ${REPLACED_MS} ms)`);
    await lineAfter(A, mark, relayLine('connected'), 'connected again');
  });

  ktest('8 a relay 1.0 hello (no multi): connected with multi false', STEP, async () => {
    const mark = A.lines.length;
    const normal = sr.hello;
    sr.hello = () => ({ t: 'hello', relay: '1.0.3' });
    try {
      sr.closeAgents(1011, 'test');
      const l = await lineAfter(A, mark, relayLine('connected', (x) => x.multi === false), 'connected, multi false');
      assert.equal(l.version, '1.0.3');
      assert.equal(l.isDefault, false);
    } finally {
      sr.hello = normal;
    }
    const mark2 = A.lines.length;
    sr.closeAgents(1011, 'test');
    await lineAfter(A, mark2, relayLine('connected', (x) => x.multi === true), 'connected to a 1.2 hello again');
  });

  ktest('9 a silent relay (no pongs): error "relay not answering", then connected once it answers again', { timeout: 200_000 }, async () => {
    const mark = A.lines.length;
    sr.pong = false;
    try {
      await lineAfter(A, mark, relayLine('error', (l) => /^relay not answering/.test(l.detail ?? '')), 'relay not answering', 120_000);
    } finally {
      sr.pong = true;
    }
    await lineAfter(A, A.lines.length - 1, relayLine('connected'), 'connected again', 120_000);
  });

  ktest('10 relay.set / relay.makeDefault / relay.share: guards and texts', { timeout: 60_000 }, async () => {
    const a = await sr.waitAgent((x) => x.query.get('m') === A_ID);
    const phone = await sr.openPhone(a, { ip: '203.0.113.30' });
    await phone.call('auth', { token: A.token, client: 'conformance' });
    for (const [m, p] of [['relay.set', { url: null }], ['relay.makeDefault', {}], ['relay.share', {}]]) {
      const f = await phone.request(m, p);
      assert.equal(f.ok, false, m);
      assert.equal(f.code, 'E_FORBIDDEN', m);
    }
    phone.close();
    assert.deepEqual(await local.call('relay.makeDefault', {}), { sent: true });
    await waitFor(() => sr.live()[0]?.msgs.some((x) => x.t === 'make-default'), 10_000, 'make-default at the relay');
    const shared = await local.call('relay.share', {});
    assert.equal(shared.key, sr.key);
    await rejectsWith(local.call('relay.set', { url: null }), 'E_FORBIDDEN', /^relay\.json was set up by hand: edit or remove it yourself$/);
    await rejectsWith(local.call('relay.set', { url: 'not a url', key: 'k'.repeat(40) }), 'E_BADPARAM', /^missing or invalid parameter: url$/);
    await rejectsWith(local.call('relay.set', { url: sr.url, key: 'short' }), 'E_BADPARAM', /^missing or invalid parameter: key$/);
    await rejectsWith(local.call('relay.set', { url: sr.url, key: 'k'.repeat(40), default: 'yes' }), 'E_BADPARAM', /^missing or invalid parameter: default$/);
    await rejectsWith(local.call('relay.set', { url: 'ws://127.0.0.1:1', key: 'k'.repeat(40) }, 30_000), 'E_RELAY', /^cannot reach the relay at ws:\/\/127\.0\.0\.1:1/);
    const old = http.createServer((req, res) => {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ ok: true, relay: '1.0.3' }));
    });
    await new Promise((r) => old.listen(0, '127.0.0.1', r));
    try {
      const url = `ws://127.0.0.1:${old.address().port}`;
      await rejectsWith(local.call('relay.set', { url, key: 'k'.repeat(40) }, 30_000), 'E_RELAY_OLD', /is version 1\.0\.3: update it to 1\.1\.0 or later/);
    } finally {
      await new Promise((r) => old.close(() => r()));
    }
  });

  ktest('11 relay.set writes relay.json (app:true, the hand-made file kept as .bak); relay.set null renames it .removed', { timeout: 90_000 }, async () => {
    const sr2 = await startStandIn();
    try {
      const mark = A.lines.length;
      const r = await local.call('relay.set', { url: sr2.url, key: sr2.key }, 30_000);
      assert.equal(r.multi, true);
      const saved = JSON.parse(fs.readFileSync(path.join(A.home, 'relay.json'), 'utf8'));
      assert.equal(saved.app, true);
      assert.equal(saved.key, sr2.key);
      assert.equal(saved.default, false, 'default off unless asked');
      assert.equal(JSON.parse(fs.readFileSync(path.join(A.home, 'relay.json.bak'), 'utf8')).key, sr.key);
      await sr2.waitAgent((x) => x.query.get('m') === A_ID, 20_000, 'the new relay');
      await lineAfter(A, mark, relayLine('connected', (l) => l.url === sr2.http), 'connected to the new relay');
      assert.deepEqual(await local.call('relay.set', { url: null }, 30_000), { url: null });
      assert.equal(fs.existsSync(path.join(A.home, 'relay.json')), false);
      assert.ok(fs.existsSync(path.join(A.home, 'relay.json.removed')));
      await lineAfter(A, mark, relayLine('off'), 'relay off');
      await waitFor(() => sr2.live().length === 0, 10_000, 'the client left the relay');
    } finally {
      await sr2.close();
    }
  });

  ktest('12 the relay key never reaches stack.log or a stdout line', () => {
    assert.ok(!A.log.includes(sr.key), 'stack.log');
    assert.ok(!JSON.stringify(A.allLines).includes(sr.key), 'stdout lines');
  });
});

describe('82 the relay client over TLS (test CA)', { skip, timeout: 120_000 }, () => {
  let sr;
  let front;
  after(async () => {
    await closeAll();
    await front?.close();
    await sr?.close();
  });

  ktest('wss:// through a TLS front: connected, the certificate checked against the test CA only', { timeout: 90_000 }, async () => {
    sr = await startStandIn();
    front = await startTlsFront(sr);
    const T = await startStack({ machineId: T_ID, relay: { url: front.url, key: sr.key }, extraRoot: CA_PEM, engineEnv: { NODE_EXTRA_CA_CERTS: CA_PEM } });
    const l = await T.nextLine(relayLine('connected'), 'connected over TLS', 45_000);
    assert.equal(l.url, front.http);
    assert.ok(front.connections.length >= 1, 'the TLS front saw the client');
    await sr.waitAgent((x) => x.query.get('m') === T_ID);
    requireOwner(T, 'relay', expectedOwner(T, 'relay'), { file: '82-relay-client.test.mjs', agentHeaders: sr.agents.filter((a) => a.ws).map((a) => a.headers) });
  });
});

describe('82 the relay client against the real relay 1.2', { skip, timeout: 420_000 }, () => {
  let relay;
  before(async () => {
    relay = await startRelay();
  });
  after(closeAll);

  test('registers, is the default machine, /healthz?m= online', { timeout: 60_000 }, async () => {
    const R = await startStack({ machineId: R_ID, relay: { url: relay.url, key: relay.key } });
    const l = await R.nextLine(relayLine('connected', (x) => x.isDefault === true), 'connected as the default');
    assert.equal(l.multi, true);
    const h = await (await fetch(`${relay.http}/healthz?m=${R_ID}`)).json();
    assert.equal(h.online, true);
    requireOwner(R, 'relay', expectedOwner(R, 'relay'), { file: '82-relay-client.test.mjs' });
    assert.ok(!R.log.includes(relay.key));
  });

  test('nodeFallback ["relay"]: Node owns the relay on every stack, and Upload → Get still works', { timeout: 300_000 }, async (t) => {
    if (!gitAvailable()) {
      skipOrFail(t, 'git is not installed');
      return;
    }
    const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf82-'));
    const stored = syncStoredForm();
    const fb = ['relay'];
    const A = await startStack({ machineId: F_A, relay: { url: relay.url, key: relay.key }, nodeFallback: fb, syncKeyFile: writeSyncKeyFile(path.join(base, 'a.key'), stored) });
    const B = await startStack({ machineId: F_B, relay: { url: relay.url, key: relay.key, mayDefault: false }, nodeFallback: fb, syncKeyFile: writeSyncKeyFile(path.join(base, 'b.key'), stored) });
    for (const s of [A, B]) {
      await s.nextLine(relayLine('connected'), 'relay connected');
      // M6 stacks: Node keeps the relay. The rust front door (M7) has no Node: config.json's nodeFallback is
      // ignored and the one process owns the relay; the Upload → Get round trip below must work either way.
      const owner = s.single ? 'door' : 'engine';
      assert.equal(expectedOwner(s, 'relay'), owner);
      requireOwner(s, 'relay', owner, { file: '82-relay-client.test.mjs' });
      if (!s.single) assert.ok(!s.lines.some((l) => l.t === 'relay' && l.src === 'svc'), 'the door emits no relay line');
    }
    const la = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    const lb = await rpc(B.port, B.token, { device: 'LAPTOP-B' });
    for (const c of [la, lb]) await waitFor(async () => (await c.call('syncnet.status', {})).state === 'ok', 30_000, 'syncnet ok');
    const clones = makeClones(path.join(base, 'repos'), A.gitEnv, { name: 'r', into: [path.join(A.work, 'r'), path.join(B.work, 'r')], files: { 'a.txt': 'seed\n' } });
    const wsA = (await la.call('workspace.open', { path: clones.dirs[0] })).ws;
    const wsB = (await lb.call('workspace.open', { path: clones.dirs[1] })).ws;
    await la.call('sync.status', { ws: wsA }, 70_000);
    await lb.call('sync.status', { ws: wsB }, 70_000);
    fs.writeFileSync(path.join(clones.dirs[0], 'a.txt'), 'changed on A\n');
    const up = await la.call('sync.upload', { ws: wsA, paths: ['a.txt'] }, 160_000);
    assert.equal(up.uploaded.length, 1);
    const stream = await waitFor(async () => {
      const st = await lb.call('sync.status', { ws: wsB, refresh: true }, 70_000);
      const s = st.repos.flatMap((r) => r.streams).find((x) => x.source === 'server' && x.machine.id === F_A);
      return s && s.files.some((f) => f.rel === 'a.txt' && f.state === 'clean') ? s : null;
    }, 60_000, "A's upload on B");
    const f = stream.files.find((x) => x.rel === 'a.txt');
    const res = await lb.call('sync.apply', { ws: wsB, stream: stream.id, paths: ['a.txt'], expect: { 'a.txt': f.local } }, 160_000);
    assert.deepEqual(res.conflicts, []);
    assert.equal(fs.readFileSync(path.join(clones.dirs[1], 'a.txt'), 'utf8').replace(/\r\n/g, '\n'), 'changed on A\n');
    fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });
});

// No knob: the update push runs on the release binary too (its own stand-in and stack, so the relay.set null of
// test 11 above does not matter here).
describe('82 the relay client: the relay\'s update push', { skip, timeout: 120_000 }, () => {
  let sr;
  before(async () => {
    sr = await startStandIn();
  });
  after(async () => {
    await closeAll();
    await sr?.close();
  });

  test('{t:"update"} from the relay: one update line, for the valid version only', { timeout: 60_000 }, async () => {
    const U = await startStack({ machineId: U_ID, relay: { url: sr.url, key: sr.key, mayDefault: false } });
    await U.nextLine(relayLine('connected'), 'relay connected');
    const a = await sr.waitAgent((x) => x.query.get('m') === U_ID);
    sr.send(a, { t: 'update', version: 5 });
    sr.send(a, { t: 'update', version: 'x/../y' });
    sr.send(a, { t: 'update', version: '9.9.9' });
    const line = await U.nextLine((l) => l.t === 'update', 'the update line');
    assert.deepEqual(line, { t: 'update', version: '9.9.9' });
    const updates = U.lines.filter((l) => l.t === 'update');
    assert.equal(updates.length, 1, JSON.stringify(updates));
  });
});
