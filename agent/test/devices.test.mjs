// The device store (agent/src/devices.js, PROTOCOL.md §10.13): per-device tokens, devices.json (only token
// hashes, mode 0600, atomic writes), the legacy switch, lastSeen flushing and the 64-device cap.
//
// Every store here uses its own temp folder: the user's real config dir is never touched.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import { createDeviceStore, DEVICE_ID_RE, DEVICE_TOKEN_RE, MAX_DEVICES, CORRUPT_WARNING, hashToken, cleanDevice, KINDS, VIAS } from '../src/devices.js';

const quiet = { info() {}, warn() {}, error() {}, debug() {} };
let tmp;
let seq = 0;
const stores = [];

before(() => {
  tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'termpocket-devices-'));
});
after(() => {
  for (const s of stores.splice(0)) s.dispose();
  try {
    fs.rmSync(tmp, { recursive: true, force: true });
  } catch {
    /* Windows may still hold a handle briefly */
  }
});

/** A fresh devices.json path in its own folder. */
function newFile() {
  const dir = path.join(tmp, `d${++seq}`);
  fs.mkdirSync(dir);
  return path.join(dir, 'devices.json');
}

function open(opts) {
  const s = createDeviceStore({ log: quiet, ...opts });
  stores.push(s);
  return s;
}

const readJson = (file) => JSON.parse(fs.readFileSync(file, 'utf8'));

describe('device store', () => {
  test('mint: id and token format, the token is returned once and only its hash is stored', () => {
    const file = newFile();
    const store = open({ file });
    const { device, token } = store.mint({ name: 'Pixel 9', kind: 'phone', via: 'relay' });
    assert.match(device.id, DEVICE_ID_RE);
    assert.match(token, DEVICE_TOKEN_RE);
    assert.ok(token.startsWith(`${device.id}.`));
    assert.equal(token.length, 2 + 26 + 1 + 43);
    assert.equal(device.name, 'Pixel 9');
    assert.equal(device.kind, 'phone');
    assert.equal(device.via, 'relay');
    assert.equal(device.scope, 'full');
    assert.equal(device.relayKeyShared, false);
    assert.equal(device.tokenHash, undefined, 'callers never see the hash');

    const text = fs.readFileSync(file, 'utf8');
    assert.ok(!text.includes(token), 'no plaintext token on disk');
    assert.ok(!text.includes(token.slice(29)), 'not even the secret part');
    const data = JSON.parse(text);
    assert.equal(data.version, 1);
    assert.deepEqual(data.legacy, { enabled: true, lastSeen: null });
    assert.equal(data.devices.length, 1);
    assert.equal(data.devices[0].tokenHash, crypto.createHash('sha256').update(token).digest('base64url'));
    assert.equal(data.devices[0].tokenHash, hashToken(token));
    if (process.platform !== 'win32') assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  });

  test('verify: the right token, a wrong secret, an unknown id, garbage', () => {
    const store = open({ file: null });
    const { device, token } = store.mint({ name: 'Laptop', kind: 'computer', via: 'direct' });
    assert.equal(store.verify(token)?.id, device.id);
    assert.equal(store.verify(token).tokenHash, undefined);
    const wrongSecret = `${device.id}.${crypto.randomBytes(32).toString('base64url')}`;
    assert.equal(store.verify(wrongSecret), null);
    const unknown = `d_${'0'.repeat(26)}.${token.slice(29)}`;
    assert.equal(store.verify(unknown), null);
    for (const bad of [undefined, null, 42, '', 'token', token.slice(0, -1), `${token}x`, `${token} `]) assert.equal(store.verify(bad), null);
  });

  test('a token keeps working after a restart (read from disk); a revoked one does not', () => {
    const file = newFile();
    const a = open({ file });
    const one = a.mint({ name: 'One', kind: 'phone' });
    const two = a.mint({ name: 'Two', kind: 'browser' });
    a.dispose();
    const b = open({ file });
    assert.equal(b.verify(one.token)?.name, 'One');
    assert.equal(b.verify(two.token)?.name, 'Two');
    assert.equal(b.remove(one.device.id), true);
    assert.equal(b.remove(one.device.id), false);
    b.dispose();
    const c = open({ file });
    assert.equal(c.verify(one.token), null);
    assert.equal(c.verify(two.token)?.id, two.device.id);
    assert.deepEqual(c.list().map((d) => d.name), ['Two']);
  });

  test('an untouched install writes nothing; mint with a bad name writes nothing', () => {
    const file = newFile();
    const store = open({ file });
    store.seen('legacy', 'relay');
    store.flush();
    assert.throws(() => store.mint({ name: '   ', kind: 'phone' }), (e) => e.code === 'E_BADPARAM');
    assert.equal(fs.existsSync(file), false);
    assert.equal(store.legacyEnabled(), true);
  });

  test('a corrupt file is moved to devices.json.corrupt; legacy is on and the warning is set until a write', () => {
    const file = newFile();
    fs.writeFileSync(file, '{"version":1,"devices":[');
    const store = open({ file });
    assert.equal(fs.existsSync(`${file}.corrupt`), true);
    assert.equal(fs.readFileSync(`${file}.corrupt`, 'utf8'), '{"version":1,"devices":[');
    assert.equal(fs.existsSync(file), false);
    assert.equal(store.legacyEnabled(), true);
    assert.deepEqual(store.list(), []);
    assert.equal(store.warning(), CORRUPT_WARNING);
    store.mint({ name: 'After', kind: 'phone' });
    assert.equal(store.warning(), null, 'cleared by the next successful write');
    assert.equal(readJson(file).devices.length, 1);
  });

  test('a file with a BOM loads; entries with a bad id or hash are dropped', () => {
    const file = newFile();
    const good = { id: `d_${'A'.repeat(26)}`, name: 'Good', kind: 'computer', scope: 'full', tokenHash: crypto.createHash('sha256').update('x').digest('base64url'), createdAt: 1, lastSeen: null, via: 'relay' };
    const badId = { ...good, id: 'd_short' };
    const badHash = { ...good, id: `d_${'B'.repeat(26)}`, tokenHash: 'nope' };
    fs.writeFileSync(file, `\ufeff${JSON.stringify({ version: 1, legacy: { enabled: false, lastSeen: 5 }, devices: [good, badId, badHash] })}`);
    const store = open({ file });
    assert.equal(store.warning(), null);
    assert.equal(store.legacyEnabled(), false);
    assert.deepEqual(store.legacy(), { enabled: false, lastSeen: 5 });
    assert.deepEqual(store.list().map((d) => d.id), [good.id]);
    assert.equal(store.get(good.id).name, 'Good');
    assert.equal(store.get(badHash.id), null);
  });

  test('the legacy switch persists', () => {
    const file = newFile();
    const a = open({ file });
    assert.equal(a.legacyEnabled(), true);
    a.setLegacy(false);
    assert.equal(readJson(file).legacy.enabled, false);
    a.dispose();
    const b = open({ file });
    assert.equal(b.legacyEnabled(), false);
    b.setLegacy(true);
    b.dispose();
    assert.equal(open({ file }).legacyEnabled(), true);
  });

  test('seen() stays in memory until flush(); dispose() flushes too', () => {
    const file = newFile();
    let t = 1_000;
    const store = open({ file, now: () => t });
    const { device } = store.mint({ name: 'Tab', kind: 'browser', via: 'direct' });
    t = 2_000;
    store.seen(device.id, 'tailscale');
    store.seen('legacy', 'relay');
    assert.equal(store.get(device.id).lastSeen, 2_000);
    assert.equal(store.get(device.id).via, 'tailscale');
    assert.equal(readJson(file).devices[0].lastSeen, null, 'not written yet');
    store.flush();
    let data = readJson(file);
    assert.equal(data.devices[0].lastSeen, 2_000);
    assert.equal(data.devices[0].via, 'tailscale');
    assert.equal(data.legacy.lastSeen, 2_000);
    t = 3_000;
    store.seen(device.id, 'relay');
    store.dispose();
    data = readJson(file);
    assert.equal(data.devices[0].lastSeen, 3_000);
    assert.equal(data.devices[0].via, 'relay');
  });

  test('rename and markRelayShared write now', () => {
    const file = newFile();
    const store = open({ file });
    const { device } = store.mint({ name: 'Old', kind: 'computer' });
    assert.equal(store.rename(device.id, '  New\u0000 name  '), true);
    assert.equal(readJson(file).devices[0].name, 'New name');
    assert.equal(store.rename(device.id, ''), false);
    assert.equal(store.rename(`d_${'0'.repeat(26)}`, 'x'), false);
    assert.equal(store.markRelayShared(device.id), true);
    assert.equal(readJson(file).devices[0].relayKeyShared, true);
    assert.equal(store.get(device.id).relayKeyShared, true);
    assert.equal(store.markRelayShared('d_nope'), false);
  });

  test(`at most ${MAX_DEVICES} devices: the next mint is E_BUSY`, () => {
    const store = open({ file: null });
    for (let i = 0; i < MAX_DEVICES; i++) store.mint({ name: `D${i}`, kind: 'phone' });
    assert.equal(store.size, MAX_DEVICES);
    assert.throws(() => store.mint({ name: 'One too many', kind: 'phone' }), (e) => e.code === 'E_BUSY');
    store.remove(store.list()[0].id);
    assert.ok(store.mint({ name: 'Room again', kind: 'phone' }).token);
  });

  test('device vectors (test/vectors/devices.json): names, token / id shapes, hashes, files', () => {
    const V = JSON.parse(fs.readFileSync(new URL('./vectors/devices.json', import.meta.url), 'utf8')).cases;
    const [k] = V.constants;
    assert.equal(k.maxDevices, MAX_DEVICES);
    assert.equal(k.corruptWarning, CORRUPT_WARNING);
    assert.deepEqual(k.kinds, [...KINDS]);
    assert.deepEqual(k.vias, [...VIAS]);
    for (const c of V.names) assert.equal(cleanDevice(c.in), c.out, `cleanDevice(${JSON.stringify(c.in)}) ${c.why ?? ''}`);
    for (const c of V.tokens) assert.equal(DEVICE_TOKEN_RE.test(c.token), c.valid, `token ${c.token} ${c.why ?? ''}`);
    for (const c of V.ids) assert.equal(DEVICE_ID_RE.test(c.id), c.valid, `id ${c.id}`);
    for (const c of V.hashes) assert.equal(hashToken(c.token), c.tokenHash);
    for (const c of V.files) {
      const file = newFile();
      if (c.file !== null) fs.writeFileSync(file, c.file);
      const store = open({ file });
      assert.deepEqual(store.legacy(), c.legacy, `${c.why}: legacy`);
      assert.deepEqual(store.list().map((d) => d.id), c.ids, `${c.why}: devices`);
      if (c.devices) assert.deepEqual(store.list(), c.devices, `${c.why}: entries`);
      assert.equal(!!store.warning(), c.warning, `${c.why}: warning`);
      assert.equal(fs.existsSync(`${file}.corrupt`), c.corrupt, `${c.why}: .corrupt`);
      if (c.file === null) assert.equal(fs.existsSync(file), false, `${c.why}: nothing written`);
      // The first write uses the documented key order.
      store.setLegacy(!store.legacyEnabled());
      const data = readJson(file);
      assert.deepEqual(Object.keys(data), k.fileKeys);
      assert.deepEqual(Object.keys(data.legacy), k.legacyKeys);
      for (const d of data.devices) assert.deepEqual(Object.keys(d), k.deviceKeys.filter((key) => key !== 'relayKeyShared' || d.relayKeyShared === true));
    }
  });

  test('a failed write: mint is rolled back with E_IO; other changes stay in memory', () => {
    const dir = path.join(tmp, `ro${++seq}`);
    fs.mkdirSync(dir);
    const file = path.join(dir, 'devices.json');
    const store = open({ file });
    const { device } = store.mint({ name: 'Kept', kind: 'phone' });
    // Make every write fail: devices.json becomes a folder (rename onto a directory fails everywhere).
    fs.rmSync(file);
    fs.mkdirSync(file);
    assert.throws(() => store.mint({ name: 'Lost', kind: 'phone' }), (e) => e.code === 'E_IO');
    assert.deepEqual(store.list().map((d) => d.name), ['Kept']);
    assert.equal(store.rename(device.id, 'Renamed'), true);
    assert.equal(store.get(device.id).name, 'Renamed');
    fs.rmSync(file, { recursive: true });
    store.flush();
    assert.equal(readJson(file).devices[0].name, 'Renamed', 'retried by the next flush');
  });
});
