// Conformance 95: handover on one config folder (m67-spec §7 "Proof", M6 scope): the M5 stack (tp-svc, Node owns
// the relay and Upload/Get) → the door stack (tp-door runs them) → back, on ONE home and ONE relay (relay 1.2
// behind a recording proxy). Each step checks the same machine id and token, a paired computer's device token
// and its lastSeen, the relay registration for that machine id, sync.json reused (no second registration),
// relay.json's flags, and an unknown config.json key kept byte for byte (nested order). Needs both binaries:
// TERMPOCKET_TEST_HANDOVER_SVC_BIN (tp-svc) and TERMPOCKET_TEST_HANDOVER_DOOR_BIN (tp-door). M7 (WP7) adds
// node → rust → node. Never the user's relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
  HANDOVER_BINS,
  REAL_TMP,
  RELAY_AVAILABLE,
  requireOwner,
  rpc,
  SKIP,
  skipUnlessRequired,
  startRelay,
  startStack,
  syncStoredForm,
  waitFor,
  wsClient,
  writeSyncKeyFile,
} from './lib.mjs';
import { startRecordingProxy } from './standin.mjs';

const H_ID = '01HANDOVERPC00000000000001';
const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

const skip =
  SKIP ||
  skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)') ||
  skipUnlessRequired(
    (!HANDOVER_BINS.svc || !HANDOVER_BINS.door) && 'set TERMPOCKET_TEST_HANDOVER_SVC_BIN (tp-svc) and TERMPOCKET_TEST_HANDOVER_DOOR_BIN (tp-door)',
  );

describe('95 handover: tp-svc stack → door stack → tp-svc stack on one home (M6)', { skip, timeout: 420_000 }, () => {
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

  /** Start a stack of `kind` on the shared home and check everything that must survive. */
  async function step(kind, first) {
    const S = await startStack({
      svcBin: HANDOVER_BINS[kind],
      home,
      machineId: H_ID,
      ...(first ? { relay: { url: px.url, key: relay.key, mayDefault: false }, config: { 'x-handover': { b: 1, a: 2 } } } : {}),
      syncKeyFile: keyFile,
    });
    try {
      await S.nextLine((l) => l.t === 'relay' && l.state === 'connected', `${kind}: relay connected`, 45_000);
      requireOwner(S, 'relay', kind === 'door' ? 'door' : 'engine', { file: '95-handover.test.mjs' });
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

  test('1 tp-svc stack (Node owns the relay and the sync credential)', { timeout: 120_000 }, async () => {
    await step('svc', true);
    assert.equal(JSON.parse(kept.relay).default, false);
  });

  test('2 door stack on the same home: same identity, relay, credential and device', { timeout: 120_000 }, async () => {
    await step('door', false);
  });

  test('3 back to the tp-svc stack: Node reads what the door wrote', { timeout: 120_000 }, async () => {
    await step('svc', false);
  });
});
