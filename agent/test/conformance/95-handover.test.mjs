// Conformance 95: handover on one config folder (m67-spec §7 "Proof", M6 scope): the M5 stack (tp-svc, Node owns
// the relay and Upload/Get) → the door stack (tp-door runs them) → back, on ONE home and ONE relay (relay 1.2
// behind a recording proxy). Each step checks the same machine id and token, a paired computer's device token
// and its lastSeen, the relay registration for that machine id, sync.json reused (no second registration),
// relay.json's flags, and an unknown config.json key kept byte for byte (nested order). Needs both binaries:
// TERMPOCKET_TEST_HANDOVER_SVC_BIN (tp-svc) and TERMPOCKET_TEST_HANDOVER_DOOR_BIN (tp-door). M7 (WP7) adds
// node → rust → node: the M6 front door (Node + tp-door) → the rust front door (TERMPOCKET_TEST_ENGINE_BIN) → back,
// with the same checks. Never the user's relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
  ENGINE_BIN,
  HANDOVER_BINS,
  REAL_TMP,
  RELAY_AVAILABLE,
  requireOwner,
  rpc,
  SKIP,
  skipOrFail,
  skipUnlessRequired,
  startRelay,
  startStack,
  SVC_BIN,
  syncStoredForm,
  waitFor,
  wsClient,
  writeSyncKeyFile,
} from './lib.mjs';
import { startRecordingProxy } from './standin.mjs';
import { stackKindOf } from './target.mjs';

const H_ID = '01HANDOVERPC00000000000001';
const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

const skip =
  SKIP ||
  skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)') ||
  skipUnlessRequired(
    (!HANDOVER_BINS.svc || !HANDOVER_BINS.door) && 'set TERMPOCKET_TEST_HANDOVER_SVC_BIN (tp-svc) and TERMPOCKET_TEST_HANDOVER_DOOR_BIN (tp-door)',
  );

/**
 * One handover run on a fresh home and relay. `steps`: [{test, label, opts (startStack options for this stack),
 * owner ("door" | "engine": who must own the relay), check(kept) (optional)}]; the first step writes relay.json and
 * the unknown config key. `skipReason`: a per-test skip (each test still reports its id).
 */
function handover(title, skip, steps, skipReason = null) {
describe(title, { skip, timeout: 420_000 }, () => {
  let base;
  let home;
  let relay;
  let px;
  let keyFile;
  let laptop;
  /** What every step must find unchanged. */
  const kept = {};

  const read = (name) => fs.readFileSync(path.join(home, name), 'utf8');
  const registrations = () => px.requests.filter((r) => r.method === 'POST' && r.path === '/sync/v1/devices' && r.headers.authorization === `Bearer ${relay.key}`).length;

  before(async () => {
    if (skipReason) return;
    base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf95-'));
    home = path.join(base, 'home');
    fs.mkdirSync(home, { recursive: true });
    relay = await startRelay();
    px = await startRecordingProxy(relay);
    keyFile = writeSyncKeyFile(path.join(base, 'k.key'), syncStoredForm());
    let id = 'd_';
    for (let i = 0; i < 26; i++) id += CROCKFORD[crypto.randomInt(32)];
    const token = `${id}.${crypto.randomBytes(32).toString('base64url')}`;
    const tokenHash = crypto.createHash('sha256').update(token, 'utf8').digest('base64url');
    laptop = { id, token };
    fs.writeFileSync(
      path.join(home, 'devices.json'),
      `${JSON.stringify({ version: 1, legacy: { enabled: true, lastSeen: null }, devices: [{ id, name: 'Laptop', kind: 'computer', scope: 'full', tokenHash, createdAt: Date.now() - 1000, lastSeen: null, via: 'relay' }] }, null, 2)}\n`,
    );
  });
  after(async () => {
    await closeAll();
    await px?.close();
    if (base) fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  /** Start a stack (`opts`) on the shared home and check everything that must survive. */
  async function step({ label: kind, opts, owner }, first) {
    const S = await startStack({
      ...opts,
      home,
      machineId: H_ID,
      ...(first ? { relay: { url: px.url, key: relay.key, mayDefault: false }, config: { 'x-handover': { b: 1, a: 2 } } } : {}),
      syncKeyFile: keyFile,
    });
    try {
      await S.nextLine((l) => l.t === 'relay' && l.state === 'connected', `${kind}: relay connected`, 45_000);
      requireOwner(S, 'relay', owner, { file: '95-handover.test.mjs' });
      const local = await rpc(S.port, S.token, { device: 'DESKTOP-H' });
      await waitFor(async () => (await local.call('syncnet.status', {}, 70_000)).state === 'ok', 45_000, `${kind}: syncnet ok`);
      assert.equal(registrations(), 1, `${kind}: sync.json reused (one registration in all)`);
      const h = await (await fetch(`${relay.http}/healthz?m=${H_ID}`)).json();
      assert.equal(h.online, true, `${kind}: registered on the relay as ${H_ID}`);
      // The paired computer still gets in with its device token, through the relay.
      const lap = await wsClient(`${relay.url}/ws?m=${H_ID}`, { headers: { 'X-Forwarded-For': '203.0.113.95' } });
      const info = await lap.call('auth', { token: laptop.token, client: 'conformance' });
      assert.equal(info.deviceId, laptop.id);
      await lap.close();
      const d = (await local.call('devices.list', {})).devices.find((x) => x.id === laptop.id);
      assert.ok(d, `${kind}: the device is listed`);
      assert.ok(Number.isFinite(d.lastSeen) && d.lastSeen >= (kept.lastSeen ?? 0), `${kind}: lastSeen ${d.lastSeen}`);
      kept.lastSeen = d.lastSeen;
      await local.close();
    } finally {
      await S.close();
    }
    const cfg = JSON.parse(read('config.json'));
    const sync = JSON.parse(read('sync.json'));
    const now = {
      machineId: cfg.machineId,
      token: cfg.token,
      handover: read('config.json').match(/"x-handover": \{[^}]*\}/)?.[0] ?? null,
      relay: read('relay.json'),
      syncId: sync.id,
    };
    assert.equal(now.machineId, H_ID);
    assert.ok(now.handover, 'the unknown key is still there');
    assert.deepEqual(Object.keys(cfg['x-handover']), ['b', 'a'], 'nested order kept');
    if (!first) {
      for (const k of Object.keys(now)) assert.equal(now[k], kept[k], `${kind}: ${k} changed`);
    }
    Object.assign(kept, now);
  }

  steps.forEach((st, i) => {
    test(st.test, { timeout: 120_000 }, async (t) => {
      if (skipReason) {
        // The M7 matrix (TERMPOCKET_TEST_ENGINE set in every cell) must run it: under REQUIRE=1 a missing
        // binary fails there. The M6 matrix never sets it and skips with the same reason in every cell.
        if (process.env.TERMPOCKET_TEST_ENGINE) skipOrFail(t, skipReason);
        else t.skip(skipReason);
        return;
      }
      await step(st, i === 0);
      st.check?.(kept);
    });
  });
});
}

// M6 scope (WP2): the M5 stack (tp-svc: Node owns the relay and the Upload/Get transport) → the door stack →
// back.
handover('95 handover: tp-svc stack → door stack → tp-svc stack on one home (M6)', skip, [
  {
    test: '1 tp-svc stack (Node owns the relay and the sync credential)',
    label: 'svc',
    opts: { svcBin: HANDOVER_BINS.svc, engine: 'node' },
    owner: 'engine',
    check: (kept) => assert.equal(JSON.parse(kept.relay).default, false),
  },
  { test: '2 door stack on the same home: same identity, relay, credential and device', label: 'door', opts: { svcBin: HANDOVER_BINS.door, engine: 'node' }, owner: 'door' },
  { test: '3 back to the tp-svc stack: Node reads what the door wrote', label: 'svc', opts: { svcBin: HANDOVER_BINS.svc, engine: 'node' }, owner: 'engine' },
]);

// M7 scope (WP7, §7 "Proof"): the shipping M6 front door (Node behind tp-door) → the rust front door (tp-door
// --serve, one process, TERMPOCKET_TEST_ENGINE_BIN) → back to M6, on one home and one relay. It needs the rust
// binary in EVERY cell (the M7 matrix sets TERMPOCKET_TEST_ENGINE_BIN in the node cells too); without it (the M6
// matrix) each test skips with the same reason in every cell, so the ids stay the same everywhere.
const M6_DOOR = HANDOVER_BINS.door || (stackKindOf(SVC_BIN) === 'door' ? SVC_BIN : '');
const M7_SKIP_REASON =
  !ENGINE_BIN
    ? 'the M7 handover needs the rust front door (TERMPOCKET_TEST_ENGINE_BIN)'
    : !M6_DOOR
      ? 'the M7 handover needs tp-door for the M6 stack (TERMPOCKET_TEST_HANDOVER_DOOR_BIN, or TERMPOCKET_TEST_SVC_BIN = tp-door)'
      : null;
handover(
  '95 handover: M6 front door (Node + tp-door) → rust front door → M6 on one home (M7)',
  SKIP || skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)'),
  [
    {
      test: 'M7 1 the M6 front door (Node behind tp-door; the door owns the relay)',
      label: 'm6',
      opts: { svcBin: M6_DOOR, engine: 'node' },
      owner: 'door',
      check: (kept) => assert.equal(JSON.parse(kept.relay).default, false),
    },
    { test: 'M7 2 the rust front door on the same home: same identity, relay, credential and device', label: 'rust', opts: { engine: 'rust', engineBin: ENGINE_BIN }, owner: 'door' },
    { test: 'M7 3 back to the M6 front door: Node and tp-door read what the rust front door wrote', label: 'm6', opts: { svcBin: M6_DOOR, engine: 'node' }, owner: 'door' },
  ],
  M7_SKIP_REASON,
);
