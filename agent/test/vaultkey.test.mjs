// The browser's sync key and relay credential (web/js/wb/vaultkey.js, always-on step 3 C10): the enrolment
// order and proof, what is stored (non-extractable keys, the credential), the error texts, the origin and
// relay version checks, the 401 latch (revoked), Forget with pending edits, a new web_ id after Forget,
// epoch changes, rotation and rekey, and two tabs. A memory database (vaultdb.js memoryVaultDb), a fake
// computer (conn.request('syncnet.enrollWeb')) and a fake relay behind the real vaultnet.js. No network.
// Run: node --test test/vaultkey.test.mjs

import { test, describe } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';

import {
  createVaultKeys, TEXTS, FLAG, errorText, versionAtLeast, codeCounter, homeScreenHint, newWebMachineId,
} from '../../web/js/wb/vaultkey.js';
import { memoryVaultDb } from '../../web/js/wb/vaultdb.js';
import { createVaultNet } from '../../web/js/wb/vaultnet.js';
import { keyFromBytes, vaultTag, sealVault, b64urlEncode, TEXT as FMT } from '../../web/js/wb/syncfmt-web.js';
import { RpcError, ConnError } from '../../web/js/conn.js';

const ORIGIN = 'https://pc.example.com';
const K = Buffer.from('000102030405060708090a0b0c0d0e0f', 'hex');
const K2 = Buffer.from('f0e0d0c0b0a090807060504030201000', 'hex');
const CODE = '000G40R40M30E209185GR38E1WXG';
const KID = 'bdf301efdecf499b';
const MACHINE = '01JF0000000000000000000000';
const CATALOG_TAG = '020b2cd344c0ebd4363953750b7bfcc2';
const PCDEV = `s_${'c'.repeat(24)}`;
const DEV = 's_0123456789abcdef01234567';
const SECRET = 'Zy_-'.repeat(10) + 'abc';
const NONCE = '5a'.repeat(16);
const E1 = '1111111111111111';
const E2 = '2222222222222222';
const NOW = 1_700_000_000_000;
const ALPHA = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';

const hmac = (key, msg) => crypto.createHmac('sha256', key).update(msg).digest();
const kIndexOf = (k) => Buffer.from(crypto.hkdfSync('sha256', k, Buffer.from('termpocket-sync v1'), 'index', 32));
const kidOf = (k) => hmac(kIndexOf(k), 'kid').subarray(0, 8).toString('hex');
const tick = async (n = 4) => { for (let i = 0; i < n; i++) await new Promise((r) => setImmediate(r)); };

/** The 28-character sync code of 16 key bytes (§3.1: 26 characters of key bits + 2 check characters). */
function syncCodeOf(k) {
  let bits = '';
  for (const b of k) bits += b.toString(2).padStart(8, '0');
  bits += '00';
  let s = '';
  for (let i = 0; i < 130; i += 5) s += ALPHA[parseInt(bits.slice(i, i + 5), 2)];
  const h = crypto.createHash('sha256').update(Buffer.concat([Buffer.from('termpocket-sync-code\n'), k])).digest();
  const ten = (h[0] << 2) | (h[1] >> 6);
  return s + ALPHA[ten >> 5] + ALPHA[ten & 31];
}
const CODE2 = syncCodeOf(K2);
const KID2 = kidOf(K2);

const json = (status, body, headers = {}) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json', ...headers } });

function memStorage() {
  const m = new Map();
  return { getItem: (k) => (m.has(k) ? m.get(k) : null), setItem: (k, v) => { m.set(k, String(v)); }, removeItem: (k) => { m.delete(k); }, map: m };
}

/** A relay 1.4 with a vault of refs (tag → {ver, at, dev, body}) and the devices calls. */
function fakeRelay() {
  const r = { relay: '1.4.0', epoch: E1, refs: new Map(), machines: [{ machineId: MACHINE, online: true, lastSeen: NOW, dev: PCDEV }], authFail: false, log: [], events: null };
  r.fetch = async (url, init) => {
    const path = url.replace(/^https?:\/\/[^/]+/, '');
    const line = `${init.method} ${path}`;
    r.log.push({ line, init, body: typeof init.body === 'string' ? JSON.parse(init.body) : init.body });
    if (r.events) r.events.push(line);
    if (path === '/healthz') return json(200, r.relay ? { ok: true, relay: r.relay, multi: true, pcOnline: true, sync: 1 } : { ok: true });
    if (r.authFail) return json(401, { ok: false, code: 'E_AUTH', e: 'unknown device' });
    if (path === '/sync/v1/vault' && init.method === 'GET') {
      const refs = [...r.refs.entries()].map(([tag, x]) => ({ tag, ver: x.ver, at: x.at, dev: x.dev, bytes: x.body.length }));
      return json(200, { ok: true, epoch: r.epoch, gen: refs.length, refs, machines: r.machines, web: 1 }, { ETag: `"${refs.length}"` });
    }
    const m = /^\/sync\/v1\/vault\/([0-9a-f]{32})$/.exec(path);
    if (m && init.method === 'GET') {
      const x = r.refs.get(m[1]);
      return x ? json(200, { ok: true, tag: m[1], prev: 0, objs: [], pins: [], ...x }) : json(404, { ok: false, code: 'E_NOREF', e: 'no ref' });
    }
    if (path === '/sync/v1/devices/self' && init.method === 'POST') return json(200, { ok: true });
    if (/^\/sync\/v1\/devices\/s_[0-9a-f]{24}$/.test(path) && init.method === 'DELETE') return json(200, { ok: true });
    return json(404, { ok: false, code: 'E_NOTFOUND', e: 'no route' });
  };
  return r;
}

/** A computer's webidx for `k16`, sealed as the computer would, in the relay's vault → its tag. */
async function putWebidx(relay, k16) {
  const key = await keyFromBytes(Uint8Array.from(k16));
  const tag = await vaultTag(key, `webidx\n${MACHINE}`);
  const body = { v: 1, kind: 'webidx', n: 1, machine: { id: MACHINE, name: 'WINDOWS-PC', os: 'windows' }, trees: [] };
  relay.refs.set(tag, { ver: 1, at: NOW, dev: PCDEV, body: b64urlEncode(await sealVault(key, tag, JSON.stringify(body))) });
  return tag;
}

/** A computer that is on, with the door of syncnet.enrollWeb (C11): nonce, then the proof. */
function fakeConn({ k16 = K, events = null, online = true, features = ['syncWeb'], answer = null, url = ORIGIN } = {}) {
  const calls = [];
  const index = kIndexOf(k16);
  return {
    online,
    calls,
    info: { machineId: MACHINE, hostname: 'WINDOWS-PC', features, deviceId: 'd1' },
    has: (f) => features.includes(f),
    async request(method, params, opt) {
      calls.push({ method, params: structuredClone(params), opt });
      if (events) events.push(params.nonce ? 'enrollWeb proof' : 'enrollWeb');
      if (answer) {
        const a = await answer(params, calls.length);
        if (a !== undefined) return a;
      }
      if (!params.nonce) return { nonce: NONCE };
      const want = hmac(index, `web-enroll\n${params.nonce}\n${params.machineId}`).toString('hex').slice(0, 32);
      if (params.proof !== want) throw new RpcError('Not the sync code of this computer.', method, 'E_SYNC_KEY', { kid: kidOf(k16) });
      return { url, id: DEV, secret: SECRET, epoch: E1, kid: kidOf(k16) };
    },
  };
}

function makeEnv(events, patch = {}) {
  return {
    crypto: globalThis.crypto,
    CompressionStream: globalThis.CompressionStream,
    DecompressionStream: globalThis.DecompressionStream,
    indexedDB: {},
    isSecureContext: true,
    location: { origin: ORIGIN },
    navigator: { userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)', storage: { persist: async () => { if (events) events.push('persist'); return true; } } },
    ...patch,
  };
}

function setup({ relay = fakeRelay(), db = memoryVaultDb(), storage = memStorage(), channel = null, events = null, env = {} } = {}) {
  relay.events = events;
  const keys = createVaultKeys({
    db,
    storage,
    channel,
    env: makeEnv(events, env),
    now: () => NOW,
    makeNet: (cred, opts) => createVaultNet({ cred, fetchFn: relay.fetch, ...opts }),
  });
  return { keys, relay, db, storage };
}

describe('texts and helpers', () => {
  test('the test helper makes the known sync code', () => {
    assert.equal(syncCodeOf(K), CODE);
    assert.equal(kidOf(K), KID);
    assert.notEqual(KID2, KID);
  });

  test('versions, ids, the counter and the iPhone hint', () => {
    for (const [v, ok] of [['1.4.0', true], ['1.4', true], ['1.4.1', true], ['1.10.0', true], ['2', true], ['1.3.9', false], ['1.3', false], ['', false], ['x', false], [undefined, false]]) {
      assert.equal(versionAtLeast(v, '1.4.0'), ok, String(v));
    }
    const a = newWebMachineId();
    assert.match(a, /^web_[0-9a-f]{20}$/);
    assert.notEqual(newWebMachineId(), a);
    assert.deepEqual(codeCounter(''), { count: 0, of: 28, text: '0 of 28', grouped: '' });
    assert.deepEqual(codeCounter('000g40r4o'), { count: 9, of: 28, text: '9 of 28', grouped: '000G-40R4-0' });
    assert.equal(codeCounter(CODE).grouped, '000G-40R4-0M30-E209-185G-R38E-1WXG');
    assert.equal(codeCounter(CODE).text, '28 of 28');
    assert.equal(codeCounter(`A${CODE}`).text, '29 of 38');
    assert.equal(codeCounter(`ABCDEFGHJK${CODE}`).grouped, 'ABCDE-FGHJK-000G-40R4-0M30-E209-185G-R38E-1WXG');
    assert.equal(codeCounter('ab!').grouped, 'ab!', 'not a code: left as typed');
    const iphone = { navigator: { userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)', standalone: false }, matchMedia: () => ({ matches: false }) };
    assert.equal(homeScreenHint(iphone), true);
    assert.equal(homeScreenHint({ ...iphone, navigator: { ...iphone.navigator, standalone: true } }), false);
    assert.equal(homeScreenHint({ ...iphone, matchMedia: () => ({ matches: true }) }), false);
    assert.equal(homeScreenHint({ navigator: { userAgent: 'Mozilla/5.0 (Macintosh)', platform: 'MacIntel', maxTouchPoints: 5 } }), true, 'an iPad that asks for the desktop site');
    assert.equal(homeScreenHint({ navigator: { userAgent: 'Mozilla/5.0 (Windows NT 10.0)' } }), false);
    assert.equal(homeScreenHint({}), false);
  });

  test('the texts of C10', () => {
    assert.equal(TEXTS.title, 'Server copy on this browser');
    assert.equal(TEXTS.help, 'On your PC or Mac: Welcome › Upload/Get › Show sync code. Type it here. It never leaves this browser.');
    assert.equal(TEXTS.button, 'Set up this browser');
    assert.equal(TEXTS.progress, 'Checking with your computer…');
    assert.equal(TEXTS.done(KID), 'This browser is set up (key bdf3 01ef).');
    assert.equal(TEXTS.incomplete, FMT.incomplete);
    assert.equal(TEXTS.typo, FMT.typo);
    assert.equal(TEXTS.pairing, FMT.pairing);
    assert.equal(TEXTS.wrongKey(KID), 'This is not the sync code your computers use (they use key bdf3 01ef).');
    assert.equal(TEXTS.wrongKey(null), 'This is not the sync code your computers use.');
    assert.equal(TEXTS.oldRelay, 'Your server needs relay 1.4 for the server copy.');
    assert.equal(TEXTS.webOff, 'Turn on Server copy on your PC or Mac first (Welcome › Server copy).');
    assert.equal(TEXTS.revoked, 'Your server no longer accepts this browser. Set it up again while your PC or Mac is on.');
    assert.equal(TEXTS.rotated, 'Your computers use a new sync key now. Type the new sync code.');
    assert.equal(TEXTS.forgetPending(2), '2 changes made here have not reached a computer yet. They are lost if you forget now.');
    assert.equal(TEXTS.forgetPending(1), '1 change made here has not reached a computer yet. It is lost if you forget now.');
    assert.match(TEXTS.unsupported('it has no Web Crypto'), /^This browser cannot open the server copy: it has no Web Crypto\. Use a recent Chrome, Edge, Firefox or Safari \(iOS 16\.4 or later\)\.$/);
    assert.match(TEXTS.forgotten, /Rotate sync key/);
    assert.equal(errorText({ code: 'E_SYNC_KEY', data: { kid: KID } }), TEXTS.wrongKey(KID));
    assert.equal(errorText({ code: 'E_AUTH', data: { nocred: true } }), TEXTS.needSetup);
    assert.equal(errorText({ code: 'E_AUTH' }), TEXTS.revoked);
    assert.equal(errorText({ code: 'E_PENDING', data: { n: 3 } }), TEXTS.forgetPending(3));
    assert.equal(errorText({ code: 'E_BADPARAM', data: { why: 'typo' } }), FMT.typo);
    assert.equal(errorText(new Error('unknown method: syncnet.enrollWeb')), TEXTS.oldComputer);
    assert.equal(errorText({ code: 'E_UNSUPPORTED', data: { missing: ['streams'] } }), TEXTS.unsupported('it cannot unpack compressed data'));
    for (const t of Object.values(TEXTS)) if (typeof t === 'string') assert.doesNotMatch(t, /example\.com|https?:/);
  });
});

describe('enrolment', () => {
  test('the order of C10, the proof, what is stored, and the first vault read', async () => {
    const events = [];
    const relay = fakeRelay();
    const webidx = await putWebidx(relay, K);
    const { keys, db, storage } = setup({ relay, events });
    const conn = fakeConn({ events });
    const st0 = await keys.state();
    assert.equal(st0.state, 'none');
    assert.equal(storage.getItem(FLAG), null);
    const changes = [];
    keys.onChange((s) => changes.push(s.state));

    const r = await keys.enroll(conn, ' 000g 40r4 om3o e2o9 185g r38e 1wxg ', { name: 'Phone' });
    assert.deepEqual(r, { kid: KID, id: DEV });
    assert.deepEqual(events, [
      'GET /healthz',
      'enrollWeb',
      'enrollWeb proof',
      'persist',
      'POST /sync/v1/devices/self',
      'GET /sync/v1/vault',
      `GET /sync/v1/vault/${webidx}`,
    ]);
    const [first, second] = conn.calls;
    assert.equal(first.method, 'syncnet.enrollWeb');
    assert.match(first.params.machineId, /^web_[0-9a-f]{20}$/);
    assert.deepEqual(first.params, { machineId: first.params.machineId, name: 'Phone' });
    const proof = hmac(kIndexOf(K), `web-enroll\n${NONCE}\n${first.params.machineId}`).toString('hex').slice(0, 32);
    assert.deepEqual(second.params, { machineId: first.params.machineId, name: 'Phone', nonce: NONCE, proof });

    // Neither the code nor K went to the computer or the relay.
    const sent = JSON.stringify(conn.calls) + JSON.stringify(relay.log.map((x) => [x.line, x.body]));
    for (const secret of [CODE, '000G-40R4', K.toString('hex'), K.toString('base64url'), K.toString('base64')]) {
      assert.ok(!sent.includes(secret), `never sent: ${secret}`);
    }
    for (const x of relay.log) {
      if (x.line.includes('/sync/v1/')) assert.equal(x.init.headers.Authorization, `TP-Sync ${DEV}.${SECRET}`);
      else assert.equal(x.init.headers.Authorization, undefined);
    }
    assert.deepEqual(relay.log.find((x) => x.line === 'POST /sync/v1/devices/self').body, { kid: KID });

    const st = keys.state();
    assert.equal(st.state, 'ready');
    assert.equal(st.kid, KID);
    assert.equal(st.machineId, first.params.machineId);
    assert.deepEqual(st.by, { machineId: MACHINE, name: 'WINDOWS-PC' });
    assert.equal(st.checked.how, 'vault', 'the first vault read opened the webidx');
    assert.ok(changes.includes('ready'));
    assert.equal(storage.getItem(FLAG), '1');

    const rec = await db.get('key', 'current');
    assert.deepEqual(Object.keys(rec).sort(), ['added', 'checked', 'index', 'k', 'kid', 'slot', 'v']);
    assert.equal(rec.kid, KID);
    for (const ck of [rec.k, rec.index]) {
      assert.equal(ck.type, 'secret');
      assert.equal(ck.extractable, false);
    }
    assert.equal(rec.checked.how, 'vault');
    const cred = await db.get('cred', ORIGIN);
    assert.deepEqual(cred, {
      origin: ORIGIN, v: 1, id: DEV, secret: SECRET, machineId: first.params.machineId, name: 'Phone',
      by: { machineId: MACHINE, name: 'WINDOWS-PC' }, at: NOW, epoch: E1,
    });
    assert.equal((await db.get('meta', 'machineId')).v, first.params.machineId);
    assert.equal((await db.get('meta', 'epoch')).v, E1);
    assert.equal(await vaultTag(await keys.key(), `catalog\n${MACHINE}`), CATALOG_TAG, 'the stored key is K');
    assert.equal((await keys.credential()).secret, SECRET);

    // A reload reads the same state.
    const again = setup({ relay, db, storage });
    const st2 = await again.keys.state();
    assert.equal(st2.state, 'ready');
    assert.equal(st2.kid, KID);
    assert.equal(st2.checked.how, 'vault');
    assert.deepEqual(await again.keys.gate(), { ok: true });
  });

  test('typed-code, browser, relay and computer errors stop early and store nothing', async () => {
    const relay = fakeRelay();
    await putWebidx(relay, K);
    const { keys, db, storage } = setup({ relay });
    const conn = fakeConn();
    const sameConn = () => conn.calls.length;
    const sync = () => relay.log.filter((x) => x.line.includes('/sync/v1/')).length;

    await assert.rejects(keys.enroll(conn, '7KQ2M-X9PDA'), { code: 'E_BADPARAM', message: FMT.pairing });
    await assert.rejects(keys.enroll(conn, CODE.slice(0, 20)), { code: 'E_BADPARAM', message: FMT.incomplete });
    await assert.rejects(keys.enroll(conn, `1${CODE.slice(1)}`), { code: 'E_BADPARAM', message: FMT.typo });
    await assert.rejects(keys.enroll(conn, ''), { code: 'E_BADPARAM', message: FMT.empty });
    assert.equal(relay.log.length, 0, 'a wrong code asks nobody');

    relay.relay = '1.3.0';
    await assert.rejects(keys.enroll(conn, CODE), { code: 'E_RELAY_OLD', message: TEXTS.oldRelay });
    relay.relay = null;
    await assert.rejects(keys.enroll(conn, CODE), { code: 'E_ORIGIN', message: TEXTS.origin });
    relay.relay = '1.4.0';
    assert.equal(sameConn(), 0, 'the computer is not asked before the relay check');

    await assert.rejects(keys.enroll(fakeConn({ online: false }), CODE), { code: 'E_NOCONN', message: TEXTS.needComputer });
    await assert.rejects(keys.enroll(null, CODE), { code: 'E_NOCONN' });
    await assert.rejects(keys.enroll(fakeConn({ features: [] }), CODE), { code: 'E_OLDPC', message: TEXTS.oldComputer });
    // No answer in time while the computer is still connected (its keychain asks first, say): try again.
    const timedOut = () => Promise.reject(new ConnError('Timed out waiting for the PC (syncnet.enrollWeb)'));
    const slow = fakeConn({ answer: (p) => (p.nonce ? timedOut() : undefined) });
    await assert.rejects(keys.enroll(slow, CODE), { code: 'E_NONCE', message: TEXTS.nonce });

    await assert.rejects(keys.enroll(fakeConn({ k16: K2 }), CODE), (err) => {
      assert.equal(err.code, 'E_SYNC_KEY');
      assert.equal(err.message, `This is not the sync code your computers use (they use key ${KID2.slice(0, 4)} ${KID2.slice(4, 8)}).`);
      return true;
    });
    const web = new RpcError('Server copy is off.', 'syncnet.enrollWeb', 'E_WEB_OFF');
    await assert.rejects(keys.enroll(fakeConn({ answer: () => { throw web; } }), CODE), { code: 'E_WEB_OFF', message: TEXTS.webOff });
    const late = new RpcError('Nonce expired.', 'syncnet.enrollWeb', 'E_NONCE');
    await assert.rejects(keys.enroll(fakeConn({ answer: (p) => { if (p.nonce) throw late; } }), CODE), { code: 'E_NONCE', message: TEXTS.nonce });
    await assert.rejects(keys.enroll(fakeConn({ answer: () => { throw new Error('unknown method: syncnet.enrollWeb'); } }), CODE), { code: 'E_OLDPC', message: TEXTS.oldComputer });
    await assert.rejects(keys.enroll(fakeConn({ answer: (p) => (p.nonce ? undefined : { nonce: 'xyz' }) }), CODE), { code: 'E_NET', message: TEXTS.badAnswer });
    await assert.rejects(keys.enroll(fakeConn({ url: 'https://other.example.com' }), CODE), { code: 'E_ORIGIN', message: TEXTS.origin });

    assert.equal(sync(), 0, 'no /sync/v1 request without a credential');
    assert.equal(storage.getItem(FLAG), null);
    assert.equal(await db.get('key', 'current'), null);
    assert.equal(await db.get('cred', ORIGIN), null);
    assert.equal(keys.state().state, 'none');

    const bare = setup({ relay, env: { indexedDB: undefined, isSecureContext: false } });
    await assert.rejects(bare.keys.enroll(conn, CODE), (err) => err.code === 'E_UNSUPPORTED' && /not on a secure \(https\) address, it cannot keep data for this website/.test(err.message));
    assert.equal((await bare.keys.state()).state, 'unsupported');
  });

  test('gate(): /healthz before a credential, cached for 10 minutes', async () => {
    const { keys, relay } = setup();
    relay.relay = '1.3.2';
    assert.deepEqual(await keys.gate(), { ok: false, why: 'old', relay: '1.3.2' });
    relay.relay = '1.4.0';
    assert.equal((await keys.gate()).ok, false, 'cached');
    assert.deepEqual(await keys.gate({ force: true }), { ok: true, relay: '1.4.0' });
    assert.equal(relay.log.filter((x) => x.line.includes('/sync/v1/')).length, 0);
  });
});

describe('after enrolment', () => {
  test('the first 401 revokes; Forget keeps pending edits unless forced; a new web_ id after Forget', async () => {
    const relay = fakeRelay();
    const tag = await putWebidx(relay, K);
    const { keys, db, storage } = setup({ relay });
    await keys.enroll(fakeConn(), CODE);
    const firstId = keys.state().machineId;

    relay.authFail = true;
    await assert.rejects(keys.net().vault(), { code: 'E_AUTH' });
    assert.equal(keys.state().state, 'revoked');
    const n = relay.log.length;
    await assert.rejects(keys.net().ref(tag), { code: 'E_AUTH', message: TEXTS.revoked });
    assert.equal(relay.log.length, n, 'no request after the 401');
    assert.equal((await keys.net().healthz()).relay, '1.4.0');
    await tick();
    assert.equal((await db.get('meta', 'revoked')).v, true);
    assert.equal((await setup({ relay, db, storage }).keys.state()).state, 'revoked', 'kept over a reload');

    await db.put('edits', { tree: 't1', path: 'a.txt', op: 'put', state: 'local' });
    await db.put('edits', { tree: 't1', path: 'b.txt', op: 'put', state: 'done' });
    await db.put('edits', { tree: 't2', path: 'c.txt', op: 'delete', state: 'sent' });
    assert.equal(await keys.pending(), 2);
    await assert.rejects(keys.forget(), (err) => err.code === 'E_PENDING' && err.data.n === 2 && err.message === TEXTS.forgetPending(2));
    assert.equal(storage.getItem(FLAG), '1', 'nothing forgotten yet');
    const before = relay.log.length;
    assert.deepEqual(await keys.forget({ force: true }), { lost: 2 });
    assert.equal(relay.log.length, before, 'a revoked browser does not call the relay');
    assert.equal(storage.getItem(FLAG), null);
    assert.equal(await db.get('key', 'current'), null);
    assert.deepEqual(await db.all('edits'), []);
    assert.equal(keys.state().state, 'none');

    relay.authFail = false;
    await keys.enroll(fakeConn({ url: 'wss://pc.example.com/ws' }), CODE);
    const secondId = keys.state().machineId;
    assert.match(secondId, /^web_[0-9a-f]{20}$/);
    assert.notEqual(secondId, firstId, 'a new web_ id after Forget');
    assert.equal(keys.state().state, 'ready');
    assert.deepEqual(await keys.forget(), { lost: 0 });
    assert.equal(relay.log.at(-1).line, `DELETE /sync/v1/devices/${DEV}`, 'Forget removes the browser device');
  });

  test('an epoch change drops the cached copy; another key\'s refs → rotated; rekey with the new code', async () => {
    const relay = fakeRelay();
    await putWebidx(relay, K);
    const { keys, db } = setup({ relay });
    await keys.enroll(fakeConn(), CODE);
    assert.equal(keys.state().state, 'ready');

    await db.put('refs', { tag: '1'.repeat(32), ver: 1 });
    await db.put('objs', { id: 'a'.repeat(64), bytes: new Uint8Array(3) });
    await db.put('seen', { tag: '1'.repeat(32), n: 1 });
    await db.put('edits', { tree: 't', path: 'a.txt', op: 'put', state: 'local' });
    await db.put('meta', { k: 'etag', v: '"5"' });
    await db.put('meta', { k: 'gen', v: 5 });

    const machines = [{ machineId: MACHINE, online: false, lastSeen: NOW, dev: PCDEV }];
    let s = await keys.observe({ ok: true, epoch: E2, gen: 0, refs: [], machines, web: 1 });
    assert.equal(s.state, 'ready', 'no computer wrote yet: not known');
    assert.deepEqual(await db.all('refs'), []);
    assert.deepEqual(await db.all('objs'), []);
    assert.deepEqual(await db.all('seen'), []);
    assert.equal((await db.all('edits')).length, 1, 'edits are kept');
    assert.equal(await db.get('meta', 'etag'), null);
    assert.equal(await db.get('meta', 'gen'), null);
    assert.equal((await db.get('meta', 'epoch')).v, E2);

    // The computers rotated: they write refs with the new key only.
    relay.refs.clear();
    relay.epoch = E2;
    const tag2 = await putWebidx(relay, K2);
    const body = { ok: true, epoch: E2, gen: 1, refs: [{ tag: tag2, ver: 1, at: NOW, dev: PCDEV, bytes: 100 }], machines, web: 1 };
    s = await keys.observe(body);
    assert.equal(s.state, 'rotated');
    assert.equal(s.theirKid, null);
    s = await keys.observe(body, { webidx: [{ tag: tag2, ok: false, error: { code: 'E_SYNC_KEY', data: { kid: KID2 } } }] });
    assert.equal(s.state, 'rotated');
    assert.equal(s.theirKid, KID2);

    await assert.rejects(keys.rekey(CODE), (err) => err.code === 'E_SYNC_KEY' && err.message === TEXTS.wrongKey(KID2));
    assert.equal(keys.state().kid, KID);
    const r = await keys.rekey(CODE2);
    assert.deepEqual(r, { kid: KID2 });
    const st = keys.state();
    assert.equal(st.state, 'ready');
    assert.equal(st.kid, KID2);
    assert.equal(st.checked.how, 'vault');
    assert.equal((await db.get('key', 'current')).kid, KID2);
    assert.equal((await db.get('cred', ORIGIN)).id, DEV, 'the same credential');
    assert.deepEqual(relay.log.filter((x) => x.line === 'POST /sync/v1/devices/self').at(-1).body, { kid: KID2 });
    assert.equal((await db.all('edits')).length, 1);
  });

  test('two tabs: an enrolment in one is seen by the other', async () => {
    const chans = [];
    const channel = () => {
      const ch = {
        fn: null,
        posted: [],
        postMessage(m) {
          this.posted.push(m);
          for (const c of chans) if (c !== ch && c.fn) c.fn({ data: structuredClone(m) });
        },
        addEventListener(type, fn) { if (type === 'message') this.fn = fn; },
        removeEventListener() { this.fn = null; },
      };
      chans.push(ch);
      return ch;
    };
    const relay = fakeRelay();
    await putWebidx(relay, K);
    const db = memoryVaultDb();
    const storage = memStorage();
    const a = setup({ relay, db, storage, channel: channel() });
    const b = setup({ relay, db, storage, channel: channel() });
    assert.equal((await b.keys.state()).state, 'none');
    const seen = [];
    b.keys.onMessage((m) => seen.push(m.t));
    await a.keys.enroll(fakeConn(), CODE);
    assert.deepEqual(chans[0].posted.map((m) => m.t), ['key', 'cred']);
    assert.deepEqual(seen, ['key', 'cred']);
    const st = await b.keys.state();
    assert.equal(st.state, 'ready');
    assert.equal(st.kid, KID);
    a.keys.dispose();
    b.keys.dispose();
  });

  test('observe() calls the listeners only on a real change; a 401 is stored before the other tabs hear of it', async () => {
    const chans = [];
    const channel = () => {
      const ch = {
        fn: null,
        postMessage(m) { for (const c of chans) if (c !== ch && c.fn) c.fn({ data: structuredClone(m) }); },
        addEventListener(type, fn) { if (type === 'message') this.fn = fn; },
        removeEventListener() { this.fn = null; },
      };
      chans.push(ch);
      return ch;
    };
    const relay = fakeRelay();
    const tag = await putWebidx(relay, K);
    const db = memoryVaultDb();
    const storage = memStorage();
    const a = setup({ relay, db, storage, channel: channel() });
    const b = setup({ relay, db, storage, channel: channel() });
    await a.keys.enroll(fakeConn(), CODE);
    assert.equal((await b.keys.state()).state, 'ready');

    const changes = [];
    a.keys.onChange((s) => changes.push(s.state));
    const body = { ok: true, epoch: E1, gen: 1, refs: [{ tag, ver: 1, at: NOW, dev: PCDEV, bytes: 100 }], machines: relay.machines, web: 1 };
    for (let i = 0; i < 3; i++) await a.keys.observe(body, { webidx: [{ tag, ok: true }] });
    await a.keys.observe(body);
    assert.deepEqual(changes, [], 'nothing changed: no listener is called');

    let told = null;
    b.keys.onMessage((m) => { if (m.t === 'cred') told = db.get('meta', 'revoked'); });
    relay.authFail = true;
    await assert.rejects(a.keys.net().vault(), { code: 'E_AUTH' });
    assert.deepEqual(changes, ['revoked']);
    await tick();
    assert.ok(told, 'the other tab was told');
    assert.equal((await told).v, true, 'stored before the other tab heard of it');
    const n = relay.log.length;
    assert.equal((await b.keys.state()).state, 'revoked');
    await assert.rejects(b.keys.net().vault(), { code: 'E_AUTH' });
    assert.equal(relay.log.length, n, 'the other tab sends nothing with the dead credential');
    a.keys.dispose();
    b.keys.dispose();
  });

  test('Forget never says forgotten while the key is still stored', async () => {
    const relay = fakeRelay();
    await putWebidx(relay, K);
    const db = memoryVaultDb();
    const { keys, storage } = setup({ relay, db });
    await keys.enroll(fakeConn(), CODE);
    const { drop, clear } = db;
    db.drop = async () => { throw new Error('blocked'); };
    assert.deepEqual(await keys.forget(), { lost: 0 });
    assert.equal(await db.get('key', 'current'), null, 'every store emptied instead');
    assert.equal(await db.get('cred', ORIGIN), null);
    assert.equal(storage.getItem(FLAG), null);
    assert.equal(keys.state().state, 'none');

    await keys.enroll(fakeConn(), CODE);
    db.clear = async () => { throw new Error('broken store'); };
    await assert.rejects(keys.forget(), /broken store/);
    assert.equal(storage.getItem(FLAG), '1', 'not forgotten: it can be tried again');
    assert.notEqual(await db.get('key', 'current'), null);
    db.drop = drop;
    db.clear = clear;
    assert.deepEqual(await keys.forget(), { lost: 0 });
    assert.equal(storage.getItem(FLAG), null);
  });
});
