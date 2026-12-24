// Conformance 27 (M7, m67-spec §11.4): paired devices through the front door, black-box — devices.list (this PC's
// view and a device's own), devices.rename / revoke / kick / legacy with their guards, results and close codes
// (4401 "revoked", 1000 "kicked", 4401 "legacy pairing turned off"), devices.json across a restart, a damaged
// file (.corrupt, the warning line), a BOM, entries that must be dropped, and the 64-device cap.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
  delay,
  httpReq,
  localPeer,
  pairDevice,
  SKIP,
  startStack,
  viaRelay,
  waitFor,
  wsPeer,
} from './lib.mjs';

const LEGACY_OFF = 'legacy pairing turned off';
const CORRUPT_WARNING = 'devices.json was damaged: paired devices were reset and legacy pairing is on';
const FORBIDDEN_LOCAL = 'only TermPocket on this PC can do that';
const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const LOCAL_ROW_KEYS = ['createdAt', 'current', 'id', 'kind', 'lastSeen', 'name', 'online', 'relayKeyShared', 'scope', 'via'];
const DEVICE_ROW_KEYS = LOCAL_ROW_KEYS.filter((k) => k !== 'relayKeyShared');

const hashToken = (token) => crypto.createHash('sha256').update(token, 'utf8').digest('base64url');
const newId = () => `d_${Array.from({ length: 26 }, () => CROCKFORD[crypto.randomInt(32)]).join('')}`;

/** A device as devices.json stores it, with its token: {token, entry}. */
function storedDevice(i, { name = `Device ${i}`, kind = 'phone', via = 'relay' } = {}) {
  const id = newId();
  const token = `${id}.${crypto.randomBytes(32).toString('base64url')}`;
  return { token, entry: { id, name, kind, scope: 'full', tokenHash: hashToken(token), createdAt: 1_700_000_000_000 + i, lastSeen: null, via } };
}

/** A device's socket (through the relay's local leg) authenticated with `token` → the wsPeer (or throws). */
async function deviceSocket(stack, token, ip = '203.0.113.9') {
  const p = await wsPeer(stack.port, { headers: viaRelay(ip) });
  const r = await p.req('auth', { token, client: 'conformance' });
  if (!r.ok) throw new Error(`auth failed: ${JSON.stringify(r)}`);
  p.info = r.r;
  return p;
}

const errOf = (f) => ({ ok: f.ok, code: f.code, e: f.e });

describe('27 devices', { skip: SKIP }, () => {
  let stack;
  let local;
  before(async () => {
    stack = await startStack();
    local = await localPeer(stack);
  });
  after(closeAll);

  test('devices.list: this PC sees every row and the waiting requests; a device sees itself as current', async () => {
    const empty = await local.ok('devices.list', {});
    assert.deepEqual(Object.keys(empty).sort(), ['devices', 'legacy', 'pending', 'you']);
    assert.deepEqual(empty.devices, []);
    assert.deepEqual(empty.pending, []);
    assert.equal(empty.you, 'local');
    assert.deepEqual(Object.keys(empty.legacy).sort(), ['enabled', 'lastSeen', 'online']);
    assert.equal(empty.legacy.enabled, true);
    assert.equal(empty.legacy.online, 0);

    const t0 = Date.now();
    const dev = await pairDevice(stack, local, { name: 'Phone 27' });
    const list = await local.ok('devices.list', {});
    assert.equal(list.devices.length, 1);
    const row = list.devices[0];
    assert.deepEqual(Object.keys(row).sort(), LOCAL_ROW_KEYS);
    assert.equal(row.id, dev.deviceId);
    assert.equal(row.name, 'Phone 27');
    assert.equal(row.kind, 'phone');
    assert.equal(row.scope, 'full');
    assert.ok(row.createdAt >= t0 - 5_000 && row.createdAt <= Date.now() + 5_000, `createdAt ${row.createdAt}`);
    assert.equal(row.via, 'relay');
    assert.equal(row.online, false);
    assert.equal(row.current, false);
    assert.equal(row.relayKeyShared, false);

    const sock = await deviceSocket(stack, dev.token);
    // A waiting request: this PC sees it, the device does not.
    const begun = await local.ok('pair.begin', {});
    const asker = await wsPeer(stack.port, { headers: viaRelay('203.0.113.31') });
    const answer = asker.req('pair.exchange', { code: begun.code, name: 'Asker 27', kind: 'browser' });
    const pending = await local.waitEvent('pair.pending', (p) => p.name === 'Asker 27');
    assert.deepEqual((await local.ok('devices.list', {})).pending, [pending]);
    const own = await sock.ok('devices.list', {});
    assert.deepEqual(Object.keys(own).sort(), ['devices', 'legacy', 'pending', 'you']);
    assert.deepEqual(own.pending, []);
    assert.equal(own.you, dev.deviceId);
    assert.deepEqual(Object.keys(own.devices[0]).sort(), DEVICE_ROW_KEYS);
    assert.equal(own.devices[0].current, true);
    assert.equal(own.devices[0].online, true);
    assert.ok(Number.isInteger(own.devices[0].lastSeen), 'lastSeen set by the connection');
    await local.ok('pair.approve', { req: pending.req, allow: false });
    assert.equal((await answer).code, 'E_DENIED');

    // A master-token socket of another device counts as legacy online.
    const legacy = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.32' } });
    assert.equal((await legacy.req('auth', { token: stack.token })).r.deviceId, 'legacy');
    const withLegacy = await local.ok('devices.list', {});
    assert.equal(withLegacy.legacy.online, 1);
    assert.ok(Number.isInteger(withLegacy.legacy.lastSeen), 'legacy lastSeen');
    await legacy.close();
    await sock.close();
  });

  test('devices.rename: this PC only; parameters; the open socket shows the new name', async () => {
    const dev = await pairDevice(stack, local, { name: 'Laptop 27', kind: 'computer' });
    const sock = await deviceSocket(stack, dev.token, '203.0.113.33');
    assert.deepEqual(errOf(await sock.req('devices.rename', { id: dev.deviceId, name: 'Mine' })), { ok: false, code: 'E_FORBIDDEN', e: FORBIDDEN_LOCAL });
    for (const [p, code, e] of [
      [{ name: 'x' }, 'E_BADPARAM', 'missing or invalid parameter: id'],
      [{ id: '', name: 'x' }, 'E_BADPARAM', 'missing or invalid parameter: id'],
      [{ id: 7, name: 'x' }, 'E_BADPARAM', 'missing or invalid parameter: id'],
      [{ id: 'x'.repeat(65), name: 'x' }, 'E_BADPARAM', 'missing or invalid parameter: id'],
      [{ id: 'd_00000000000000000000000000', name: '' }, 'E_NODEVICE', 'unknown device d_00000000000000000000000000'],
      [{ id: 'local', name: 'x' }, 'E_NODEVICE', 'unknown device local'],
      [{ id: dev.deviceId, name: '' }, 'E_BADPARAM', 'missing or invalid parameter: name'],
      [{ id: dev.deviceId, name: ' \u0001\u0007 ' }, 'E_BADPARAM', 'missing or invalid parameter: name'],
      [{ id: dev.deviceId }, 'E_BADPARAM', 'missing or invalid parameter: name'],
    ]) {
      assert.deepEqual(errOf(await local.req('devices.rename', p)), { ok: false, code, e }, JSON.stringify(p));
    }
    const mark = local.events.length;
    const row = await local.ok('devices.rename', { id: dev.deviceId, name: '  Work\u0007 laptop  ' });
    assert.deepEqual(Object.keys(row).sort(), LOCAL_ROW_KEYS);
    assert.equal(row.name, 'Work laptop');
    assert.equal(row.online, true);
    assert.equal((await local.ok('devices.rename', { id: dev.deviceId, name: 'L'.repeat(80) })).name, 'L'.repeat(64));
    await local.ok('devices.rename', { id: dev.deviceId, name: 'Work laptop' });
    const st = JSON.parse((await httpReq(stack.port, '/status')).body);
    assert.equal(st.phones.find((x) => x.deviceId === dev.deviceId).device, 'Work laptop');
    await waitFor(() => local.events.slice(mark).some((e) => e.ev === 'devices.changed'), 5_000, 'devices.changed');
    await sock.close();
  });

  test('devices.revoke: this PC or the device itself; 4401 "revoked"; the token is dead', async () => {
    const one = await pairDevice(stack, local, { name: 'One 27' });
    const two = await pairDevice(stack, local, { name: 'Two 27', kind: 'computer' });
    const three = await pairDevice(stack, local, { name: 'Three 27', kind: 'browser' });
    const p1 = await deviceSocket(stack, one.token, '203.0.113.34');
    const p1b = await deviceSocket(stack, one.token, '203.0.113.35');
    const p3 = await deviceSocket(stack, three.token, '203.0.113.36');
    assert.deepEqual(errOf(await p3.req('devices.revoke', { id: two.deviceId })), { ok: false, code: 'E_FORBIDDEN', e: 'only this PC or that device itself can do that' });
    assert.deepEqual(errOf(await p3.req('devices.revoke', {})), { ok: false, code: 'E_BADPARAM', e: 'missing or invalid parameter: id' });
    assert.deepEqual(errOf(await p3.req('devices.kick', { id: one.deviceId })), { ok: false, code: 'E_FORBIDDEN', e: FORBIDDEN_LOCAL });
    assert.deepEqual(errOf(await local.req('devices.revoke', { id: 'd_00000000000000000000000000' })), { ok: false, code: 'E_NODEVICE', e: 'unknown device d_00000000000000000000000000' });

    const mark = local.events.length;
    assert.deepEqual(await local.ok('devices.revoke', { id: one.deviceId }), { revoked: true, closed: 2, relayKeyShared: false });
    assert.deepEqual(await p1.closed, { code: 4401, reason: 'revoked' });
    assert.deepEqual(await p1b.closed, { code: 4401, reason: 'revoked' });
    await waitFor(() => local.events.slice(mark).some((e) => e.ev === 'devices.changed'), 5_000, 'devices.changed');
    const retry = await wsPeer(stack.port, { headers: viaRelay('203.0.113.37') });
    const r = await retry.req('auth', { token: one.token });
    assert.deepEqual(errOf(r), { ok: false, code: undefined, e: 'bad token' });
    assert.deepEqual(await retry.closed, { code: 4401, reason: 'bad token' });
    assert.deepEqual(errOf(await local.req('devices.revoke', { id: one.deviceId })), { ok: false, code: 'E_NODEVICE', e: `unknown device ${one.deviceId}` });
    // Three revokes itself: it gets the answer, then the close.
    assert.deepEqual(await p3.ok('devices.revoke', { id: three.deviceId }), { revoked: true, closed: 1, relayKeyShared: false });
    assert.deepEqual(await p3.closed, { code: 4401, reason: 'revoked' });
    const names = (await local.ok('devices.list', {})).devices.map((d) => d.name);
    assert.ok(names.includes('Two 27') && !names.includes('One 27') && !names.includes('Three 27'), JSON.stringify(names));
  });

  test('devices.kick: this PC only; 1000 "kicked"; the device may come back; "legacy" kicks master-token sockets', async () => {
    const dev = await pairDevice(stack, local, { name: 'Kicked 27' });
    const a = await deviceSocket(stack, dev.token, '203.0.113.40');
    const b = await deviceSocket(stack, dev.token, '203.0.113.41');
    assert.deepEqual(errOf(await a.req('devices.kick', { id: dev.deviceId })), { ok: false, code: 'E_FORBIDDEN', e: FORBIDDEN_LOCAL });
    assert.deepEqual(await local.ok('devices.kick', { id: dev.deviceId }), { closed: 2 });
    assert.deepEqual(await a.closed, { code: 1000, reason: 'kicked' });
    assert.deepEqual(await b.closed, { code: 1000, reason: 'kicked' });
    const back = await deviceSocket(stack, dev.token, '203.0.113.40');
    assert.equal(back.info.deviceId, dev.deviceId, 'a kicked device is still paired');
    await back.close();
    assert.deepEqual(errOf(await local.req('devices.kick', { id: 'local' })), { ok: false, code: 'E_NODEVICE', e: 'unknown device local' });
    assert.deepEqual(errOf(await local.req('devices.kick', { id: '' })), { ok: false, code: 'E_BADPARAM', e: 'missing or invalid parameter: id' });
    const legacy = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.42' } });
    assert.equal((await legacy.req('auth', { token: stack.token })).r.deviceId, 'legacy');
    assert.deepEqual(await local.ok('devices.kick', { id: 'legacy' }), { closed: 1 });
    assert.deepEqual(await legacy.closed, { code: 1000, reason: 'kicked' });
    assert.deepEqual(await local.ok('devices.kick', { id: 'legacy' }), { closed: 0 });
    assert.equal(local.ws.readyState, 1, "this PC's socket is never kicked");
  });

  test('devices.legacy: this PC only; off closes master-token sockets (4401) and refuses them; persisted', async () => {
    const dev = await pairDevice(stack, local, { name: 'Tablet 27', kind: 'browser' });
    const legacy = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.50' } });
    assert.equal((await legacy.req('auth', { token: stack.token })).r.deviceId, 'legacy');
    const sock = await deviceSocket(stack, dev.token, '203.0.113.51');
    assert.deepEqual(errOf(await sock.req('devices.legacy', { enabled: false })), { ok: false, code: 'E_FORBIDDEN', e: FORBIDDEN_LOCAL });
    for (const p of [{}, { enabled: 'no' }, { enabled: 0 }]) {
      assert.deepEqual(errOf(await local.req('devices.legacy', p)), { ok: false, code: 'E_BADPARAM', e: 'missing or invalid parameter: enabled' }, JSON.stringify(p));
    }
    try {
      assert.deepEqual(await local.ok('devices.legacy', { enabled: false }), { enabled: false, closed: 1 });
      assert.deepEqual(await legacy.closed, { code: 4401, reason: LEGACY_OFF });
      assert.equal(sock.ws.readyState, 1, 'device-token sockets stay');
      assert.deepEqual(await local.ok('devices.legacy', { enabled: false }), { enabled: false, closed: 0 }, 'idempotent');
      const st = JSON.parse((await httpReq(stack.port, '/status')).body);
      assert.equal(st.devices.legacyEnabled, false);
      const file = JSON.parse(fs.readFileSync(path.join(stack.home, 'devices.json'), 'utf8').replace(/^\uFEFF/, ''));
      assert.equal(file.legacy.enabled, false);
      // A master token from another device: refused with the reason (and counted as a failure).
      const refused = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.52' } });
      const r = await refused.req('auth', { token: stack.token });
      assert.deepEqual(errOf(r), { ok: false, code: undefined, e: 'bad token' });
      assert.deepEqual(await refused.closed, { code: 4401, reason: LEGACY_OFF });
      // A wrong token from another device: the plain reason.
      const wrong = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.53' } });
      await wrong.req('auth', { token: 'nope' });
      assert.deepEqual(await wrong.closed, { code: 4401, reason: 'bad token' });
      // This PC: still fine. A loopback socket with a .ts.net Host (a TCP forward) is not this PC.
      assert.equal((await localPeer(stack)).info.deviceId, 'local');
      const tcp = await wsPeer(stack.port, { headers: { Host: 'pc.tailnet.ts.net' } });
      await tcp.req('auth', { token: stack.token });
      assert.deepEqual(await tcp.closed, { code: 4401, reason: LEGACY_OFF });
      const tcpDev = await wsPeer(stack.port, { headers: { Host: 'pc.tailnet.ts.net' } });
      assert.equal((await tcpDev.req('auth', { token: dev.token })).ok, true, 'a device token works through the forward');
      assert.deepEqual(errOf(await tcpDev.req('pair.begin', {})), { ok: false, code: 'E_FORBIDDEN', e: FORBIDDEN_LOCAL }, 'and it is not this PC');
      await tcpDev.close();
    } finally {
      assert.deepEqual(await local.ok('devices.legacy', { enabled: true }), { enabled: true, closed: 0 });
    }
    const again = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.54' } });
    assert.equal((await again.req('auth', { token: stack.token })).ok, true, 'legacy on again');
    await again.close();
    await sock.close();
  });
});

describe('27 devices: devices.json', { skip: SKIP }, () => {
  after(closeAll);

  test('kept across a front-door restart; the file holds hashes, never tokens', { timeout: 120_000 }, async () => {
    const stack = await startStack();
    const local = await localPeer(stack);
    const kept = await pairDevice(stack, local, { name: 'Kept 27', kind: 'computer' });
    const gone = await pairDevice(stack, local, { name: 'Gone 27' });
    await local.ok('devices.rename', { id: kept.deviceId, name: 'Renamed 27' });
    await local.ok('devices.revoke', { id: gone.deviceId });
    await local.ok('devices.legacy', { enabled: false });
    const before = (await local.ok('devices.list', {})).devices;
    await stack.restartFrontDoor();
    const local2 = await localPeer(stack);
    const after2 = await local2.ok('devices.list', {});
    const strip = (rows) => rows.map(({ id, name, kind, scope, createdAt, via, relayKeyShared }) => ({ id, name, kind, scope, createdAt, via, relayKeyShared }));
    assert.deepEqual(strip(after2.devices), strip(before));
    assert.equal(after2.legacy.enabled, false);
    const sock = await deviceSocket(stack, kept.token);
    assert.equal(sock.info.deviceId, kept.deviceId);
    const dead = await wsPeer(stack.port, { headers: viaRelay('203.0.113.60') });
    await dead.req('auth', { token: gone.token });
    assert.deepEqual(await dead.closed, { code: 4401, reason: 'bad token' });
    const text = fs.readFileSync(path.join(stack.home, 'devices.json'), 'utf8').replace(/^\uFEFF/, '');
    const file = JSON.parse(text);
    assert.deepEqual(Object.keys(file), ['version', 'legacy', 'devices']);
    assert.equal(file.version, 1);
    assert.deepEqual(Object.keys(file.legacy), ['enabled', 'lastSeen']);
    assert.equal(file.legacy.enabled, false);
    assert.equal(file.devices.length, 1);
    assert.deepEqual(Object.keys(file.devices[0]), ['id', 'name', 'kind', 'scope', 'tokenHash', 'createdAt', 'lastSeen', 'via']);
    assert.equal(file.devices[0].tokenHash, hashToken(kept.token));
    assert.equal(file.devices[0].name, 'Renamed 27');
    for (const tk of [kept.token, gone.token, kept.token.split('.')[1], stack.token]) assert.ok(!text.includes(tk), 'no token in devices.json');
    await sock.close();
    await stack.close();
  });

  test('a damaged file: moved to .corrupt, the warning (line and list), legacy on; the next change writes a new one', async () => {
    const damaged = '{"version":2,"legacy":{"enabled":false},"devices":[]}\n';
    const stack = await startStack({ files: { 'devices.json': damaged } });
    const line = await stack.nextLine((l) => l.t === 'devices.warning', 'the devices.warning line');
    assert.deepEqual({ ...line }, { t: 'devices.warning', detail: CORRUPT_WARNING });
    assert.equal(fs.readFileSync(path.join(stack.home, 'devices.json.corrupt'), 'utf8'), damaged);
    assert.equal(fs.existsSync(path.join(stack.home, 'devices.json')), false, 'nothing written yet');
    const local = await localPeer(stack);
    const list = await local.ok('devices.list', {});
    assert.equal(list.warning, CORRUPT_WARNING);
    assert.equal(list.legacy.enabled, true);
    assert.deepEqual(list.devices, []);
    // A device never sees the warning.
    const dev = await pairDevice(stack, local, { name: 'After 27' });
    assert.ok(fs.existsSync(path.join(stack.home, 'devices.json')), 'pairing wrote a new file');
    const sock = await deviceSocket(stack, dev.token);
    assert.equal((await sock.ok('devices.list', {})).warning, undefined);
    assert.equal((await local.ok('devices.list', {})).warning, undefined, 'the warning ends once a new file is written');
    await stack.close();
    // Not JSON at all.
    const s2 = await startStack({ files: { 'devices.json': 'not json {' } });
    assert.equal((await s2.nextLine((l) => l.t === 'devices.warning', 'the warning')).detail, CORRUPT_WARNING);
    assert.equal(fs.readFileSync(path.join(s2.home, 'devices.json.corrupt'), 'utf8'), 'not json {');
    await s2.close();
  });

  test('a BOM is fine; bad and duplicate entries are dropped; stored legacy off is honoured', async () => {
    const good = storedDevice(1, { name: 'Bom 27', kind: 'computer', via: 'tailscale' });
    const badHash = storedDevice(2);
    badHash.entry.tokenHash = 'short';
    const badId = storedDevice(3);
    badId.entry.id = 'd_lowercase000000000000000000';
    const odd = storedDevice(4, { name: '  Odd\u0001 27 ', kind: 'fridge', via: 'pigeon' });
    const file = { version: 1, legacy: { enabled: false, lastSeen: null }, devices: [good.entry, badHash.entry, badId.entry, { ...good.entry, name: 'Dup' }, odd.entry] };
    const stack = await startStack({ files: { 'devices.json': `\uFEFF${JSON.stringify(file, null, 2)}\n` } });
    await delay(300);
    assert.ok(!stack.lines.some((l) => l.t === 'devices.warning'), 'no warning');
    const local = await localPeer(stack);
    const list = await local.ok('devices.list', {});
    assert.equal(list.warning, undefined);
    assert.equal(list.legacy.enabled, false);
    assert.deepEqual(
      list.devices.map((d) => [d.id, d.name, d.kind, d.via, d.createdAt]),
      [
        [good.entry.id, 'Bom 27', 'computer', 'tailscale', 1_700_000_000_001],
        [odd.entry.id, 'Odd 27', 'browser', null, 1_700_000_000_004],
      ],
    );
    assert.equal((await deviceSocket(stack, good.token)).info.deviceId, good.entry.id);
    const bad = await wsPeer(stack.port, { headers: viaRelay('203.0.113.70') });
    await bad.req('auth', { token: badHash.token });
    assert.deepEqual(await bad.closed, { code: 4401, reason: 'bad token' });
    const master = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.71' } });
    await master.req('auth', { token: stack.token });
    assert.deepEqual(await master.closed, { code: 4401, reason: LEGACY_OFF });
    await stack.close();
  });

  test('64 paired devices: a 65th is refused with E_BUSY "busy" before anyone is asked', { timeout: 120_000 }, async () => {
    const all = Array.from({ length: 64 }, (_, i) => storedDevice(i));
    const file = { version: 1, legacy: { enabled: true, lastSeen: null }, devices: all.map((d) => d.entry) };
    const stack = await startStack({ files: { 'devices.json': JSON.stringify(file) } });
    const local = await localPeer(stack);
    assert.equal((await local.ok('devices.list', {})).devices.length, 64);
    const { code } = await local.ok('pair.begin', {});
    const p = await wsPeer(stack.port, { headers: viaRelay('203.0.113.80') });
    const r = await p.req('pair.exchange', { code, name: 'One too many', kind: 'phone' });
    assert.deepEqual(errOf(r), { ok: false, code: 'E_BUSY', e: 'too many paired devices (64): revoke one first' });
    assert.deepEqual(await p.closed, { code: 4401, reason: 'busy' });
    assert.deepEqual((await local.ok('devices.list', {})).pending, []);
    // One revoked: the same code works (E_BUSY did not spend it).
    await local.ok('devices.revoke', { id: all[0].entry.id });
    const q = await wsPeer(stack.port, { headers: viaRelay('203.0.113.81') });
    const answer = q.req('pair.exchange', { code, name: 'Fits now', kind: 'phone' });
    const pending = await local.waitEvent('pair.pending', (x) => x.name === 'Fits now');
    await local.ok('pair.approve', { req: pending.req, allow: true });
    assert.equal((await answer).ok, true);
    assert.equal((await local.ok('devices.list', {})).devices.length, 64);
    await stack.close();
  });
});
