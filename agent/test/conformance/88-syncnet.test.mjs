// Conformance 88: the Upload/Get transport (m67-spec §4.6, §11.4; PROTOCOL.md §10.15–10.16), target-neutral: on
// the "svc" stack Node's syncNet.js runs it, on the "door" stack tp-door's syncnet.rs (requireOwner). The real
// relay 1.2 behind a recording proxy (every /sync/v1 request seen, some held), and the scriptable stand-in relay
// for old / off / revoked / unreachable. Observes: registration writes sync.json (key order, 0600 on macOS), the
// relay key never goes to another origin, ≤ 4 requests in flight, the 60 s deadline, the states and the retry
// (knob), the syncnet.* guards incl. a paired computer's enrolment and the RV5 binding, and tp-services' sync
// state surviving an engine restart (RC1). Never the user's relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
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
  wsClient,
  writeSyncKeyFile,
} from './lib.mjs';

// Tests whose stack runs with a front-door knob: skipped on the release binary (node-only.json "release-binary").
const ktest = knobTest('88-syncnet.test.mjs', test);
import { startRecordingProxy, startStandIn } from './standin.mjs';

const S_ID = '01SYNCNETCONF000000000000S';
const U_ID = '01SYNCNETCONF000000000000U';
const LAP_ID = '01SYNCNETCONF0000000LAPTOP';
const LAP2_ID = '01SYNCNETCONF000000LAPTOP2';
const OTHER_ID = '01SYNCNETCONF00000000OTHER';
/** The unreachable retry: Node checks again after 30 s; the door takes --test-sync-retry-ms. */
const RETRY_MS = STACK_KIND === 'door' ? 1000 : 30_000;
const KNOBS = ['--test-sync-retry-ms', String(RETRY_MS)];
const LOCAL_ONLY = /^only TermPocket on this PC can do that$/;
const ENROLL_ONLY = /^only this PC or a paired computer can do that$/;

const skip = SKIP || skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)');

const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
/** A paired device in devices.json form, and its token. */
function seedDevice(name, kind) {
  let id = 'd_';
  for (let i = 0; i < 26; i++) id += CROCKFORD[crypto.randomInt(32)];
  const token = `${id}.${crypto.randomBytes(32).toString('base64url')}`;
  const tokenHash = crypto.createHash('sha256').update(token, 'utf8').digest('base64url');
  return { entry: { id, name, kind, scope: 'full', tokenHash, createdAt: Date.now(), lastSeen: null, via: 'relay' }, token, id };
}
const devicesJson = (...ds) => `${JSON.stringify({ version: 1, legacy: { enabled: true, lastSeen: null }, devices: ds.map((d) => d.entry) }, null, 2)}\n`;
const readSync = (stack) => JSON.parse(fs.readFileSync(path.join(stack.home, 'sync.json'), 'utf8').replace(/^\uFEFF/, ''));
const stateOf = async (c) => (await c.call('syncnet.status', {}, 70_000)).state;

describe('88 the Upload/Get transport against the real relay (recording proxy)', { skip, timeout: 600_000 }, () => {
  let base;
  let relay;
  let px;
  let S;
  let local;
  let phone;
  let laptop;
  const lap = seedDevice('Laptop', 'computer');
  const lap2 = seedDevice('Laptop two', 'computer');
  const mobile = seedDevice('Phone', 'phone');

  before(async () => {
    base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf88-'));
    relay = await startRelay();
    px = await startRecordingProxy(relay);
  });
  after(async () => {
    await closeAll();
    await px?.close();
    if (base) fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  ktest('1 registration with the relay key writes sync.json (key order, 0600 on macOS); owner asserted', { timeout: 90_000 }, async () => {
    S = await startStack({
      machineId: S_ID,
      relay: { url: px.url, key: relay.key },
      syncKeyFile: writeSyncKeyFile(path.join(base, 's.key'), syncStoredForm()),
      files: { 'devices.json': devicesJson(lap, lap2, mobile) },
      knobs: KNOBS,
    });
    await S.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'relay connected');
    local = await rpc(S.port, S.token, { device: 'DESKTOP-S' });
    await waitFor(async () => (await stateOf(local)) === 'ok', 30_000, 'syncnet ok');
    const st = await local.call('syncnet.status', {});
    assert.equal(st.how, 'relay-key');
    assert.equal(st.url, px.http);
    assert.match(st.epoch, /^[0-9a-f]{16}$/);
    const text = fs.readFileSync(path.join(S.home, 'sync.json'), 'utf8');
    const order = ['"v"', '"url"', '"id"', '"secret"', '"how"'].map((k) => text.indexOf(k));
    assert.ok(order.every((x, i) => x >= 0 && (i === 0 || x > order[i - 1])), text.replace(/"secret":\s*"[^"]*"/, '"secret":"…"'));
    const j = readSync(S);
    assert.equal(j.v, 1);
    assert.equal(j.how, 'relay-key');
    assert.equal(st.id6, j.id.slice(-6));
    if (process.platform === 'darwin') assert.equal(fs.statSync(path.join(S.home, 'sync.json')).mode & 0o777, 0o600);
    const regs = px.requests.filter((r) => r.method === 'POST' && r.path === '/sync/v1/devices');
    assert.equal(regs.length, 1, 'one registration');
    assert.equal(regs[0].headers.authorization, `Bearer ${relay.key}`);
    assert.ok(px.requests.some((r) => r.path === '/sync/v1/usage' && r.headers.authorization === `TP-Sync ${j.id}.${j.secret}`));
    requireOwner(S, 'relay', expectedOwner(S, 'relay'), { file: '88-syncnet.test.mjs', agentHeaders: px.upgrades.filter((u) => u.path.startsWith('/agent?')).map((u) => u.headers) });
  });

  ktest('2 syncnet.* guards: this PC only; enroll for this PC or a paired computer (never a phone or the master token)', { timeout: 60_000 }, async () => {
    phone = await wsClient(`${relay.url}/ws?m=${S_ID}`, { headers: { 'X-Forwarded-For': '203.0.113.40' } });
    await phone.call('auth', { token: S.token, client: 'conformance' });
    for (const [m, p] of [['syncnet.status', {}], ['syncnet.ensure', {}], ['syncnet.set', { url: px.http, id: 'x', secret: 'y' }], ['syncnet.forget', {}], ['syncnet.devices', {}], ['syncnet.remove', { id: 'x' }]]) {
      await rejectsWith(phone.call(m, p), 'E_FORBIDDEN', LOCAL_ONLY);
    }
    await rejectsWith(phone.call('syncnet.enroll', { machineId: LAP_ID, name: 'Laptop' }), 'E_FORBIDDEN', ENROLL_ONLY);
    const mob = await wsClient(`${relay.url}/ws?m=${S_ID}`, { headers: { 'X-Forwarded-For': '203.0.113.41' } });
    await mob.call('auth', { token: mobile.token, client: 'conformance' });
    await rejectsWith(mob.call('syncnet.enroll', { machineId: LAP_ID, name: 'Laptop' }), 'E_FORBIDDEN', ENROLL_ONLY);
    await mob.close();
    await rejectsWith(local.call('syncnet.status', { probeSize: 'yes' }), 'E_BADPARAM', /^missing or invalid parameter: probeSize$/);
    await rejectsWith(local.call('syncnet.enroll', { machineId: S_ID, name: 'Me' }), 'E_FORBIDDEN', /^that is this PC$/);
  });

  ktest('3 a paired computer enrols itself; RV5: it stays bound to its machine id, overlapping calls cannot both pass', { timeout: 60_000 }, async () => {
    laptop = await wsClient(`${relay.url}/ws?m=${S_ID}`, { headers: { 'X-Forwarded-For': '203.0.113.42' } });
    await laptop.call('auth', { token: lap.token, client: 'conformance' });
    await rejectsWith(laptop.call('syncnet.status', {}), 'E_FORBIDDEN', LOCAL_ONLY);
    const e = await laptop.call('syncnet.enroll', { machineId: LAP_ID, name: 'Laptop' }, 60_000);
    assert.equal(e.url, px.http);
    assert.match(e.id, /^s_[0-9a-f]{24}$/);
    assert.equal(typeof e.secret, 'string');
    assert.ok(!S.log.includes(e.secret), 'the new secret is not logged');
    await rejectsWith(laptop.call('syncnet.enroll', { machineId: OTHER_ID, name: 'Laptop' }, 60_000), 'E_FORBIDDEN', /^that computer is already set up for Upload\/Get$/);
    const two = await wsClient(`${relay.url}/ws?m=${S_ID}`, { headers: { 'X-Forwarded-For': '203.0.113.43' } });
    await two.call('auth', { token: lap2.token, client: 'conformance' });
    const both = await Promise.allSettled([
      two.call('syncnet.enroll', { machineId: LAP2_ID, name: 'Laptop two' }, 60_000),
      two.call('syncnet.enroll', { machineId: `${LAP2_ID.slice(0, -1)}3`, name: 'Laptop two' }, 60_000),
    ]);
    assert.equal(both.filter((r) => r.status === 'fulfilled').length, 1, JSON.stringify(both.map((r) => r.status === 'fulfilled' ? 'ok' : r.reason.code)));
    assert.ok(['E_BUSY', 'E_FORBIDDEN'].includes(both.find((r) => r.status === 'rejected').reason.code));
    await two.close();
    const j = readSync(S);
    assert.equal(j.enrolled[lap.id], LAP_ID);
    assert.ok(j.created.includes(e.id));
    S.enrolledCred = e;
  });

  ktest('4 the relay key never goes to another origin: syncnet.set to a second server, its requests carry only the credential', { timeout: 90_000 }, async () => {
    const px2 = await startRecordingProxy(relay);
    try {
      const cred = S.enrolledCred;
      const st = await local.call('syncnet.set', { url: px2.http, id: cred.id, secret: cred.secret }, 60_000);
      assert.equal(st.state, 'ok');
      assert.equal(st.url, px2.http);
      await local.call('syncnet.devices', {}, 60_000);
      await local.call('syncnet.enroll', { machineId: OTHER_ID, name: 'Another' }, 60_000);
      assert.ok(px2.requests.length >= 3, JSON.stringify(px2.requests.map((r) => `${r.method} ${r.path}`)));
      for (const r of px2.requests) {
        assert.notEqual(r.headers.authorization, `Bearer ${relay.key}`, `${r.method} ${r.path} carried the relay key`);
        assert.ok(String(r.headers.authorization ?? '').startsWith('TP-Sync '), `${r.method} ${r.path}`);
      }
      // Forget: sync.json is renamed; with relay.json the engine registers with the relay key again (its own relay).
      assert.deepEqual(await local.call('syncnet.forget', {}), { forgot: true });
      assert.ok(fs.existsSync(path.join(S.home, 'sync.json.removed')));
      const regs = () => px.requests.filter((r) => r.method === 'POST' && r.path === '/sync/v1/devices' && r.headers.authorization === `Bearer ${relay.key}`).length;
      const before = regs();
      const again = await local.call('syncnet.ensure', {}, 60_000);
      assert.equal(again.state, 'ok');
      assert.equal(again.url, px.http);
      assert.equal(regs(), before + 1);
      assert.ok(!px2.requests.some((r) => r.headers.authorization === `Bearer ${relay.key}`));
    } finally {
      await px2.close();
    }
  });

  ktest('5 at most 4 requests to the relay in flight, the rest wait their turn', { timeout: 300_000 }, async (t) => {
    if (!gitAvailable()) {
      skipOrFail(t, 'git is not installed');
      return;
    }
    const files = Object.fromEntries(Array.from({ length: 12 }, (_, i) => [`f${i}.txt`, `seed ${i}\n`]));
    const clones = makeClones(path.join(base, 'repos'), S.gitEnv, { name: 'r', into: [path.join(S.work, 'r')], files });
    const ws = (await local.call('workspace.open', { path: clones.dirs[0] })).ws;
    await local.call('sync.status', { ws }, 70_000);
    for (const f of Object.keys(files)) fs.writeFileSync(path.join(clones.dirs[0], f), `changed ${f} ${crypto.randomBytes(8).toString('hex')}\n`);
    px.maxInflight = 0;
    px.hold = (e) => (e.path.startsWith('/sync/v1/') ? delay(400) : null);
    try {
      const up = await local.call('sync.upload', { ws, all: true }, 160_000);
      assert.equal(up.uploaded.length, 12);
    } finally {
      px.hold = null;
    }
    assert.ok(px.maxInflight >= 1 && px.maxInflight <= 4, `max in flight ${px.maxInflight}`);
    S.syncWs = { ws, dir: clones.dirs[0] };
  });

  ktest('6 a request the relay never answers: "timeout" after the 60 s deadline (status 0), not a hang', { timeout: 240_000 }, async (t) => {
    if (!S.syncWs) {
      skipOrFail(t, 'needs step 5 (git)');
      return;
    }
    fs.writeFileSync(path.join(S.syncWs.dir, 'f0.txt'), `again ${Date.now()}\n`);
    px.hold = (e) => (e.path.startsWith('/sync/v1/') ? 'hang' : null);
    const t0 = Date.now();
    try {
      await assert.rejects(local.call('sync.upload', { ws: S.syncWs.ws, paths: ['f0.txt'] }, 200_000), (err) => /timeout|cannot be reached|busy/i.test(err.message));
    } finally {
      px.hold = null;
    }
    assert.ok(Date.now() - t0 >= 55_000, `failed after ${Date.now() - t0} ms`);
  });

  ktest('7 tp-services keeps the sync state across an engine restart (RC1: never "none" after the engine reconnects)', { timeout: 120_000 }, async () => {
    const ws = (await local.call('workspace.open', { path: S.work })).ws;
    const server = async (c) => (await c.call('sync.status', { ws }, 70_000)).server;
    await waitFor(async () => (await server(local)).state === 'ok', 60_000, 'sync.status server ok');
    await local.close();
    await phone?.close();
    await laptop?.close();
    await S.killEngine();
    await S.startEngine();
    local = await rpc(S.port, S.token, { device: 'DESKTOP-S' });
    const seen = [];
    await waitFor(async () => {
      const s = await server(local);
      seen.push(s.state);
      return s.state === 'ok';
    }, 60_000, 'ok again');
    // RC1 (spec §2.5) is a door property: the door keeps the sync state and Node never overwrites it. On the svc
    // stack Node owns sync (M5 behaviour) and reports "none" after its ready until its transport has probed the
    // relay, so a poll may see it there.
    // The rust target (M7) is one process: killEngine restarts tp-services too, so there is no surviving state to
    // keep; it must still come back to "ok" from disk (above).
    if (STACK_KIND === 'door' && !S.single) {
      assert.ok(!seen.includes('none'), `states after the restart: ${seen.join(', ')}`);
      assert.equal(seen[0], 'ok', 'the door kept its state; Node never overwrote it');
    }
    assert.ok(!S.log.includes(relay.key), 'the relay key never reaches stack.log');
  });
});

describe('88 server states against the stand-in relay: old, off, revoked, unreachable and the retry', { skip, timeout: 300_000 }, () => {
  let sr;
  let U;
  let local;
  before(async () => {
    sr = await startStandIn({ sync: 'old' });
  });
  after(async () => {
    await closeAll();
    await sr?.close();
  });

  ktest('old → off → ok → revoked', { timeout: 120_000 }, async () => {
    U = await startStack({ machineId: U_ID, relay: { url: sr.url, key: sr.key }, knobs: KNOBS });
    await U.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'relay connected');
    local = await rpc(U.port, U.token, { device: 'DESKTOP-U' });
    await waitFor(async () => (await stateOf(local)) === 'old', 30_000, 'old');
    sr.sync = 'off';
    assert.equal((await local.call('syncnet.ensure', {}, 60_000)).state, 'off');
    sr.sync = 'on';
    assert.equal((await local.call('syncnet.ensure', {}, 60_000)).state, 'ok');
    requireOwner(U, 'relay', expectedOwner(U, 'relay'), { file: '88-syncnet.test.mjs', agentHeaders: sr.agents.filter((a) => a.ws).map((a) => a.headers) });
    sr.devices.clear();
    assert.equal((await local.call('syncnet.ensure', {}, 60_000)).state, 'revoked');
  });

  // A fixed name: parity.mjs matches test ids across the svc and door cells (RETRY_MS differs between them).
  ktest('unreachable, then ok again without a user action (the background retry)', { timeout: 150_000 }, async () => {
    assert.deepEqual(await local.call('syncnet.forget', {}), { forgot: true });
    assert.equal((await local.call('syncnet.ensure', {}, 60_000)).state, 'ok', 'registered again');
    sr.drop = true;
    const st = await local.call('syncnet.ensure', {}, 60_000);
    assert.equal(st.state, 'unreachable', JSON.stringify(st));
    const t0 = Date.now();
    sr.drop = false;
    await waitFor(async () => (await stateOf(local)) === 'ok', RETRY_MS + 45_000, 'ok again');
    if (STACK_KIND === 'door') assert.ok(Date.now() - t0 < RETRY_MS + 20_000);
  });
});
