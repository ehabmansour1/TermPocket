// Upload/Get helpers of the desktop workbench (web/js/wb/sync.js, M4 §12.9), run in Node: codes,
// times, chips, counts, when the UI is on, the RV31 branch-name rule, the live-Get nonce, the
// pairing step of Add a PC (only the 10-character part may reach the wire) and the sync model.
// No DOM, no agent, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  splitCode, normalizeAnyCode, codeProblem, formatSyncCode, formatComputerCode, kidText, pairWithCode,
  agoText, chipText, chipTip, skipText, serverText, counts, syncOn, switchCommandOk, newNonce, stillWorking,
  syncModel, peerItems, decodeSyncCode, syncCodeKid,
} from '../../web/js/wb/sync.js';

// §3.9 vector: K = 00 01 … 0f → this sync code, kid bdf301efdecf499b.
const SYNC = '000G40R40M30E209185GR38E1WXG';
const PAIR = '7KQ2MX9PDA';

test('wb-sync: splitCode takes 10, 28 and 38 characters', () => {
  assert.deepEqual(splitCode(PAIR), { pair: PAIR, sync: null });
  assert.deepEqual(splitCode(SYNC), { pair: null, sync: SYNC });
  assert.deepEqual(splitCode(PAIR + SYNC), { pair: PAIR, sync: SYNC });
  for (const bad of ['', '   ', 'ABC', PAIR.slice(0, 9), `${PAIR}X`, SYNC.slice(1), `${PAIR}${SYNC}0`, 'U'.repeat(10), null, undefined, {}]) {
    assert.deepEqual(splitCode(bad), { pair: null, sync: null }, String(bad));
  }
});

test('wb-sync: splitCode normalises separators, case and O/I/L', () => {
  assert.deepEqual(splitCode('7kq2m-x9pda'), { pair: PAIR, sync: null });
  assert.deepEqual(splitCode(' 7KQ2M X9PDA '), { pair: PAIR, sync: null });
  assert.deepEqual(splitCode('000g-40r4-0m30-e209-185g-r38e-1wxg'), { pair: null, sync: SYNC });
  assert.deepEqual(splitCode('OOOG·4OR4·OM3O·E2O9·L85G·R38E·IWXG'), { pair: null, sync: SYNC });
  assert.deepEqual(splitCode('7KQ2M-X9PDA-000G-40R4-0M30-E209-185G-R38E-1WXG'), { pair: PAIR, sync: SYNC });
  assert.deepEqual(splitCode('7kq2m-x9pda-ooog-4or4-om3o-e2o9-l85g-r38e-iwxg'), { pair: PAIR, sync: SYNC });
  assert.equal(normalizeAnyCode('a-b c'), 'ABC');
  assert.equal(normalizeAnyCode('ab!'), null, 'characters outside the alphabet');
  assert.equal(normalizeAnyCode('UUU'), null, 'U is not in the alphabet');
});

test('wb-sync: code display and problems', () => {
  assert.equal(formatSyncCode(SYNC), '000G-40R4-0M30-E209-185G-R38E-1WXG');
  assert.equal(formatComputerCode(PAIR + SYNC), '7KQ2M-X9PDA-000G-40R4-0M30-E209-185G-R38E-1WXG');
  assert.equal(formatSyncCode('short'), 'short');
  assert.equal(kidText('bdf301efdecf499b'), 'key bdf3 01ef');
  assert.equal(codeProblem(PAIR), null);
  assert.equal(codeProblem(PAIR + SYNC), null);
  assert.match(codeProblem(SYNC), /sync code/);
  assert.match(codeProblem('ABCDE'), /5 characters/);
  assert.match(codeProblem(''), /Enter the pairing code/);
});

test('wb-sync: Add a PC sends exactly the 10-character pairing part to exchangeCode', async () => {
  const sent = [];
  const exchange = async (code) => { sent.push(code); return { deviceId: 'd_X', token: 't' }; };
  const r = await pairWithCode('7kq2m-x9pda-000g-40r4-0m30-e209-185g-r38e-1wxg', exchange);
  assert.deepEqual(sent, [PAIR]);
  assert.equal(sent[0].length, 10);
  assert.ok(!sent.some((c) => String(c).includes(SYNC.slice(0, 6))), 'no part of the sync code reaches the wire');
  assert.equal(r.sync, SYNC);
  assert.deepEqual(r.result, { deviceId: 'd_X', token: 't' });

  const r2 = await pairWithCode('7KQ2M-X9PDA', exchange);
  assert.equal(r2.sync, null);
  assert.deepEqual(sent, [PAIR, PAIR]);

  await assert.rejects(pairWithCode(SYNC, exchange), (err) => err.code === 'E_BADPARAM');
  await assert.rejects(pairWithCode('nonsense', exchange), (err) => err.code === 'E_BADPARAM');
  assert.equal(sent.length, 2, 'nothing is exchanged without a pairing part');
});

test('wb-sync: a sync code decodes to its key and its kid without storing it (§3.9 vector)', async () => {
  const d = decodeSyncCode(SYNC);
  assert.equal(Buffer.from(d.key).toString('hex'), '000102030405060708090a0b0c0d0e0f');
  assert.equal(d.check, 'XG');
  assert.deepEqual(await syncCodeKid(`${SYNC.slice(0, 4).toLowerCase()}-${SYNC.slice(4)}`), { kid: 'bdf301efdecf499b', ok: true });
  // a typo in the check characters: same key, check fails
  assert.deepEqual(await syncCodeKid(`${SYNC.slice(0, 27)}H`), { kid: 'bdf301efdecf499b', ok: false });
  assert.equal(decodeSyncCode(PAIR), null);
  assert.equal(decodeSyncCode(`${SYNC.slice(0, 25)}1${SYNC.slice(26)}`), null, 'padding bits must be 0');
  assert.equal(await syncCodeKid('nope'), null);
});

test('wb-sync: peerItems lists online PCs first, then offline, then refused ones', () => {
  const now = Date.UTC(2026, 11, 23, 12, 0, 0);
  const items = peerItems([
    { id: 'b', name: 'Office', online: false, route: null, lastSeen: now - 3 * 3600000 },
    { id: 'c', name: 'Old', online: false, state: 'rejected' },
    { id: 'a', name: 'Laptop', online: true, route: 'tailscale', lastSeen: now },
    { id: '', name: 'broken' },
    null,
  ], now);
  assert.deepEqual(items.map((i) => i.label), ['Laptop', 'Office', 'Old']);
  assert.equal(items[0].icon, 'vm');
  assert.ok(items[0].description.length > 0);
  assert.equal(items[1].icon, 'debug-disconnect');
  assert.match(items[1].description, /Office|offline|ago|seen/i);
  assert.equal(items[2].description, 'pairing refused: pair again');
  assert.equal(items[0].value.id, 'a');
  assert.equal(peerItems(null).length, 0);
});

test('wb-sync: agoText', () => {
  const now = new Date(2026, 11, 23, 15, 30, 0).getTime(); // Wed 23 Dec 2026 15:30 local
  assert.equal(agoText(now, now), 'just now');
  assert.equal(agoText(now - 20 * 1000, now), 'just now');
  assert.equal(agoText(now + 5 * 60 * 1000, now), 'just now', 'a clock ahead of ours');
  assert.equal(agoText(now - 5 * 60 * 1000, now), '5 min ago');
  assert.equal(agoText(now - 59 * 60 * 1000, now), '59 min ago');
  assert.equal(agoText(now - 3 * 3600 * 1000 - 120000, now), '3 h ago');
  assert.equal(agoText(new Date(2026, 11, 22, 20, 0).getTime(), now), 'yesterday');
  assert.equal(agoText(new Date(2026, 11, 21, 12, 40).getTime(), now), 'Mon 12:40');
  assert.equal(agoText(new Date(2026, 11, 3, 9, 0).getTime(), now), 'Dec 3');
  assert.equal(agoText(new Date(2025, 10, 30, 9, 0).getTime(), now), 'Nov 30, 2025');
  const lateNight = new Date(2026, 11, 23, 1, 0).getTime();
  assert.equal(agoText(new Date(2026, 11, 22, 23, 0).getTime(), lateNight), '2 h ago', 'within 12 h: hours, even across midnight');
  assert.equal(agoText(0, now), '');
  assert.equal(agoText(undefined, now), '');
});

test('wb-sync: chips, skip reasons and server lines', () => {
  assert.deepEqual(
    ['have', 'clean', 'merge', 'conflict', 'markers', 'check', 'expired', 'outside'].map(chipText),
    ['have', 'clean', 'merge', 'conflict', 'markers', 'comparing…', 'expired', 'outside'],
  );
  assert.equal(chipText('future'), 'future');
  assert.equal(chipTip({ state: 'expired' }, 'LAPTOP-A'), 'Ask LAPTOP-A to upload it again');
  assert.equal(chipTip({ state: 'markers' }), 'Edit the file and remove the <<<<<<< ||||||| ======= >>>>>>> lines');
  assert.equal(chipTip({ state: 'outside' }), 'not in this folder');
  assert.equal(skipText('secret'), 'looks like a secret');
  assert.equal(skipText('large'), 'larger than 8 MB');
  assert.equal(serverText({ state: 'ok', push: true }), '');
  assert.match(serverText({ state: 'old' }), /update the relay to 1\.2/);
  assert.equal(serverText({ state: 'full', used: 512 * 1048576, quota: 512 * 1048576, ttlDays: 30 }),
    "Your server's sync space is full (512 of 512 MB): uploads older than 30 days are removed automatically.");
  assert.equal(serverText({ state: 'unreachable', detail: 'getaddrinfo ENOTFOUND pc.example.com' }),
    'Your server cannot be reached: getaddrinfo ENOTFOUND pc.example.com.');
});

test('wb-sync: counts sums up and every stream\'s down', () => {
  assert.deepEqual(counts(null), { up: 0, down: 0 });
  assert.deepEqual(counts({ repos: [] }), { up: 0, down: 0 });
  const status = {
    repos: [
      { up: 2, streams: [{ down: 3 }, { down: 1 }] },
      { up: 1, streams: [] },
      { up: -4, streams: [{ down: 'x' }] },
    ],
  };
  assert.deepEqual(counts(status), { up: 3, down: 4 });
});

test('wb-sync: syncOn needs the folder source, the host key API and the PC\'s sync feature', () => {
  const conn = (features) => ({ info: { features } });
  const key = { status() {} };
  const folder = (app) => ({ can: (c) => c !== 'vscode', app });
  assert.equal(syncOn(folder({ syncKey: key, conn: conn(['fs', 'git', 'sync']) })), true);
  assert.equal(syncOn({ can: (c) => c === 'vscode', app: { syncKey: key, conn: conn(['sync']) } }), false, 'VS Code source');
  assert.equal(syncOn({ app: { syncKey: key, conn: conn(['sync']) } }), false, 'no can(): a VS Code source');
  assert.equal(syncOn(folder({ syncKey: key, conn: conn(['fs', 'git']) })), false, 'an older PC');
  assert.equal(syncOn(folder({ conn: conn(['sync']) })), false, 'the PWA: no key API');
  assert.equal(syncOn(folder({ syncKey: key, conn: { info: null } })), false, 'not connected yet');
});

test('wb-sync: switchCommandOk types only shell-safe branch names (RV31)', () => {
  for (const ok of ['main', 'feature/x', 'release-1.2', 'fix_42', 'a.b/c-d']) assert.equal(switchCommandOk(ok), true, ok);
  for (const bad of ['', '-rf', '--orphan', 'a;b', 'x$(id)', 'a`b`', 'a|b', 'a&b', "a'b", 'a"b', 'a b', 'ä', 'a\nb', null, 42]) {
    assert.equal(switchCommandOk(bad), false, String(bad));
  }
});

test('wb-sync: newNonce is 32 lowercase hex and fresh each time', () => {
  const a = newNonce();
  const b = newNonce();
  assert.match(a, /^[0-9a-f]{32}$/);
  assert.notEqual(a, b);
  const fixed = { getRandomValues: (u) => { u.fill(0xab); return u; } };
  assert.equal(newNonce(fixed), 'ab'.repeat(16));
  assert.throws(() => newNonce({}), /random/);
});

test('wb-sync: a timeout is "still working", other errors are not (RV27)', () => {
  assert.equal(stillWorking(Object.assign(new Error('services timeout: sync.upload'), { code: 'E_TIMEOUT' })), true);
  assert.equal(stillWorking(new Error('Timed out waiting for the PC (sync.apply)')), true);
  assert.equal(stillWorking(Object.assign(new Error('x'), { code: 'E_SYNC_OFFLINE' })), false);
  assert.equal(stillWorking(null), false);
});

test('wb-sync: the model loads sync.status, refreshes on sync.changed for its window and stays off without sync', async () => {
  const handlers = new Map();
  const calls = [];
  const features = ['fs', 'git', 'sync'];
  const STATUS = { available: true, key: { state: 'set', kid: 'bdf301efdecf499b' }, server: { state: 'ok', push: true }, repos: [{ root: 'C:\\p', up: 1, streams: [{ id: 's1', at: 5, down: 2, files: [{ path: 'C:\\p\\a.js', state: 'clean' }] }] }] };
  const connHandlers = new Map();
  const wb = {
    windowId: '3f9a0c1d2e4b5a69',
    can: (c) => c !== 'vscode',
    app: {
      syncKey: {},
      conn: {
        info: { features },
        on(ev, fn) { connHandlers.set(ev, fn); return () => connHandlers.delete(ev); },
      },
    },
    call: async (m, p) => { calls.push([m, p]); return STATUS; },
    onVsc(ev, fn) { handlers.set(ev, fn); return () => handlers.delete(ev); },
    onWindowChange() { return () => {}; },
  };
  const model = syncModel(wb);
  assert.equal(syncModel(wb), model, 'one model per workbench');
  await model.refresh();
  assert.deepEqual(calls[0], ['sync.status', {}]);
  assert.equal(model.status, STATUS);
  assert.equal(model.stream('s1').stream.down, 2);
  assert.equal(model.streamFile('c:/p/a.js').file.state, 'clean');
  assert.equal(model.repoFor('C:\\p\\sub\\x').root, 'C:\\p');

  const reasons = [];
  model.onChanged((p) => reasons.push(p.reason));
  handlers.get('sync.changed')({ ws: wb.windowId, reason: 'upload' });
  await model.refresh({ fetch: true });
  assert.deepEqual(reasons, ['upload']);
  assert.ok(calls.some(([m, p]) => m === 'sync.status' && p.refresh === true), 'fetch asks the server first');

  const seen = [];
  model.on(() => seen.push(model.busy && model.busy.label));
  const v = await model.run('Uploading 2…', async () => 7);
  assert.equal(v, 7);
  assert.ok(seen.includes('Uploading 2…'));
  assert.equal(model.busy, null);

  features.splice(features.indexOf('sync'), 1);
  connHandlers.get('features.changed')();
  await model.refresh();
  assert.equal(model.status, null, 'an older PC: no Upload/Get state');
  model.dispose();
  assert.equal(handlers.size, 0, 'listeners removed');
});
