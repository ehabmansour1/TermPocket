// Conformance 95: handover on one config folder (m67-spec §7 "Proof"): the rust front door (tp-door --serve, or
// TermPocket engine on the release-binary gate) started three times on ONE home and ONE relay (relay 1.2 behind a
// recording proxy). Each start checks the same machine id and token, a paired computer's device token and its
// lastSeen, the relay registration for that machine id, sync.json reused (no second registration), relay.json's
// flags, and an unknown config.json key kept byte for byte (nested order). Up to M7 the steps moved the home
// between the M5 stack (Node + tp-svc), the door stack (Node + tp-door) and the rust front door; those stacks left
// in m67 WP7 Phase C (the 1.x line, release/1.x, keeps its own suite). Never the user's relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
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

const skip = SKIP || skipUnlessRequired(!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)');

/**
 * One handover run on a fresh home and relay. `steps`: [{test, label, opts (startStack options for this start),
 * owner ("door": the front door must own the relay), check(kept) (optional)}]; the first step writes relay.json and
 * the unknown config key.
 */
function handover(title, skip, steps) {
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
    test(st.test, { timeout: 120_000 }, async () => {
      await step(st, i === 0);
      st.check?.(kept);
    });
  });
});
}

// The rust front door owns the relay and the Upload/Get transport (§7); every start reads what the one before
// wrote. Knob-free, so the release-binary gate runs it too.
handover('95 handover: the rust front door restarted on one home (M7)', skip, [
  {
    test: '1 the rust front door (owns the relay and the sync credential)',
    label: 'start 1',
    opts: {},
    owner: 'door',
    check: (kept) => assert.equal(JSON.parse(kept.relay).default, false),
  },
  { test: '2 the rust front door again on the same home: same identity, relay, credential and device', label: 'start 2', opts: {}, owner: 'door' },
  { test: '3 a third start: Node is gone, the rust front door still reads what it wrote', label: 'start 3', opts: {}, owner: 'door' },
]);
