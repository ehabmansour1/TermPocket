// The browser's port of the sync format (web/js/wb/syncfmt-web.js, always-on step 3 C9), run in Node with
// its WebCrypto and CompressionStream. The constants are the Rust vectors (crates/tp-services synckey.rs
// and syncfmt.rs tests, also in sync-vectors.test.mjs): if this file passes, the browser seals and opens
// byte for byte as the computers do. Codec 1 seals are also opened independently with node:crypto and
// node:zlib. Pure computation: no network, no files.
// Run: node --test test/syncfmt-web.test.mjs

import { test, describe } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import zlib from 'node:zlib';

import {
  C, TEXT, SyncFmtError, probe, codeParts, keyFromCode, keyFromBytes, keyFromParts, vaultTag, objId,
  chunkCount, chunkLen, planBlob, sealChunk, openChunk, openBlob, blobOid, sha256hex, sealVault, openVault,
  openVaultJson, parseRef, b64urlEncode, b64urlDecode, hex, unhex, deflateRaw, inflateRaw, _test,
} from '../../web/js/wb/syncfmt-web.js';

const KHEX = '000102030405060708090a0b0c0d0e0f';
const K = Buffer.from(KHEX, 'hex');
const kBytes = () => Uint8Array.from(K);
const LIVE = 1047552;
const MACHINE = '01JF0000000000000000000000';
const CODE = '000G40R40M30E209185GR38E1WXG';
const KID = 'bdf301efdecf499b';
const OID_A = 'ce013625030ba8dba906f756967f9e9ca394464a';
const OID_B = '38df49a8e0e8b97dcb77e25c48043be4c3b0ae7d';
const OBJ1 = '54504f3100000000bdf301efdecf499b101112131415161718191a1b1c1d1e1f'
  + '00000000000000010000000000000006609628c2ffc6983cab47691eef9fcc4b1db8d58d08e4';
const OBJ2 = '54504f3101000000bdf301efdecf499b303132333435363738393a3b3c3d3e3f'
  + '000000000000000100000000000000186a04f91c27f4e137892afc2401b5cfd75816f12d5ed8260577218a';
const CATALOG_TAG = '020b2cd344c0ebd4363953750b7bfcc2';
const VAULT = '5450563100000000bdf301efdecf499b404142434445464748494a4b4c4d4e4f'
  + 'fd3c016e090f661c9ea597b007d134f3a9316201972ecb';
const MANIFEST = '{"v":1,"kind":"manifest","hash":"sha1","commit":"1111111111111111111111111111111111111111",'
  + '"tree":"2222222222222222222222222222222222222222","chunk":1047552,'
  + '"files":[["a.txt","100644","ce013625030ba8dba906f756967f9e9ca394464a",6,"k"]]}';

const utf8 = (s) => new TextEncoder().encode(s);
const text = (b) => new TextDecoder().decode(b);
const salt = (start) => Uint8Array.from({ length: 16 }, (_, i) => start + i);
const kIndexNode = () => Buffer.from(crypto.hkdfSync('sha256', K, Buffer.from('termpocket-sync v1'), 'index', 32));
const hmacNode = (key, msg) => crypto.createHmac('sha256', key).update(msg).digest();
const gitBlobOid = (data) => crypto.createHash('sha1').update(Buffer.concat([Buffer.from(`blob ${data.length}\0`), data])).digest('hex');
const okm = (s, info) => Buffer.from(crypto.hkdfSync('sha256', K, Buffer.from(s), info, 44));

function gcmSeal(s, info, plain, aad) {
  const o = okm(s, info);
  const c = crypto.createCipheriv('aes-256-gcm', o.subarray(0, 32), o.subarray(32, 44));
  c.setAAD(aad);
  return Buffer.concat([c.update(plain), c.final(), c.getAuthTag()]);
}

function gcmOpen(s, info, ct, aad) {
  const o = okm(s, info);
  const d = crypto.createDecipheriv('aes-256-gcm', o.subarray(0, 32), o.subarray(32, 44));
  d.setAAD(aad);
  d.setAuthTag(ct.subarray(ct.length - 16));
  return Buffer.concat([d.update(ct.subarray(0, ct.length - 16)), d.final()]);
}

let keyPromise = null;
const testKey = () => (keyPromise ||= keyFromBytes(kBytes()));

describe('keys and codes', () => {
  test('K_index and the kid of the test key; K is zero-filled and the keys are not extractable', async () => {
    const want = '6d5134730b6f8751381f0bf32e99b3fb2a48b03463d33947ebcec81f6194b831';
    assert.equal(kIndexNode().toString('hex'), want);
    assert.equal(hex(await _test.indexBytes(kBytes())), want);
    const k16 = kBytes();
    const k = await keyFromBytes(k16);
    assert.equal(k.kid, KID);
    assert.equal(hex(k.kidBytes), KID);
    assert.deepEqual([...k16], new Array(16).fill(0), 'the caller\'s copy of K is wiped');
    assert.equal(k.k.extractable, false);
    assert.equal(k.index.extractable, false);
    assert.deepEqual([...k.k.usages], ['deriveBits']);
    assert.deepEqual([...k.index.usages], ['sign']);
    assert.equal(k.index.algorithm.name, 'HMAC');
    assert.equal(k.index.algorithm.length, 256);
    const again = keyFromParts({ kid: k.kid, k: k.k, index: k.index });
    assert.equal(await vaultTag(again, 'x'), await vaultTag(k, 'x'));
    assert.throws(() => keyFromParts({ kid: 'nothex', k: k.k, index: k.index }), { code: 'E_BADPARAM' });
    await assert.rejects(keyFromBytes(new Uint8Array(15)), { code: 'E_BADPARAM' });
  });

  test('the kid from every form of the sync code (28, grouped, lower case with o/i/l, 38 characters)', async () => {
    const forms = [
      CODE,
      '000G-40R4-0M30-E209-185G-R38E-1WXG',
      ' 000g 40r4 om3o e2o9 185g r38e 1wxg ',
      '000G40R40M30E2O9I85GR38E1WXG',
      '000G40R40M30E209L85GR38E1WXG',
      '000G\u00b740R4\u00b70M30\u00b7E209\u00b7185G\u00b7R38E\u00b71WXG',
      'ABCDE-FGHJK-000G-40R4-0M30-E209-185G-R38E-1WXG',
    ];
    for (const f of forms) assert.equal((await keyFromCode(f)).kid, KID, f);
    assert.deepEqual(codeParts('ABCDE-FGHJK-000G-40R4-0M30-E209-185G-R38E-1WXG'), { sync: CODE, pair: 'ABCDEFGHJK', error: null });
    assert.deepEqual(codeParts(CODE), { sync: CODE, pair: null, error: null });
  });

  test('code errors: empty, a pairing code, incomplete, typos and the check characters', async () => {
    assert.equal(codeParts('').error, 'empty');
    assert.equal(codeParts('  - ').error, 'empty');
    assert.equal(codeParts(null).error, 'empty');
    assert.deepEqual(codeParts('7KQ2M-X9PDA'), { sync: null, pair: '7KQ2MX9PDA', error: 'pairing' });
    assert.equal(codeParts(CODE.slice(0, 27)).error, 'incomplete');
    assert.equal(codeParts(`${CODE}0`).error, 'incomplete');
    assert.equal(codeParts(`${CODE.slice(0, 27)}!`).error, 'typo');
    // The 26th character carries 3 key bits and the 2 padding bits: W = 11100, X = 11101.
    assert.equal(codeParts('000G40R40M30E209185GR38E1XXG').error, 'typo');
    // A changed key character keeps the shape but fails the 10-bit check.
    assert.equal(codeParts('100G40R40M30E209185GR38E1WXG').error, null);
    await assert.rejects(keyFromCode('100G40R40M30E209185GR38E1WXG'), (err) => {
      assert.ok(err instanceof SyncFmtError);
      assert.equal(err.code, 'E_BADPARAM');
      assert.equal(err.data.why, 'typo');
      assert.equal(err.message, TEXT.typo);
      return true;
    });
    await assert.rejects(keyFromCode('7KQ2MX9PDA'), { code: 'E_BADPARAM', message: TEXT.pairing });
    await assert.rejects(keyFromCode(CODE.slice(0, 20)), { code: 'E_BADPARAM', message: TEXT.incomplete });
    assert.equal(TEXT.incomplete, 'A sync code has 28 letters and digits (7 groups of 4).');
    assert.equal(TEXT.typo, 'That sync code has a typo. Check each group and try again.');
    assert.equal(TEXT.pairing, 'That is a pairing code. Use Menu › Computers › Add a computer…');
  });
});

describe('ids', () => {
  test('vault tags: the catalog vector, and the step 3 labels and the proof equal node:crypto', async () => {
    const k = await testKey();
    assert.equal(await vaultTag(k, `catalog\n${MACHINE}`), CATALOG_TAG);
    const idx = kIndexNode();
    const web = 'web_0123456789abcdef0123';
    const labels = [
      `webidx\n${MACHINE}`,
      `tree\n${MACHINE}\n0123456789abcdef0123456789abcdef`,
      `webedits\n${web}\n${CATALOG_TAG}`,
      `web-enroll\n${'ab'.repeat(16)}\n${web}`,
    ];
    for (const label of labels) {
      const tag = await vaultTag(k, label);
      assert.match(tag, /^[0-9a-f]{32}$/);
      assert.equal(tag, hmacNode(idx, label).toString('hex').slice(0, 32), JSON.stringify(label));
    }
    await assert.rejects(vaultTag(k, ''), { code: 'E_BADPARAM' });
  });

  test('object ids (the Rust vectors)', async () => {
    const k = await testKey();
    assert.equal(await objId(k, OID_A, LIVE, 0), '881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7');
    assert.equal(await objId(k, OID_B, LIVE, 0), '6a9bef07e8c0f723cc662932728c8bcbc80eed94df160b377d271f2b722b9b30');
    assert.equal(await objId(k, OID_A, LIVE, 1), hmacNode(kIndexNode(), `obj\n${OID_A}\n${LIVE}\n1`).toString('hex'));
  });

  test('git blob oids (sha1 and sha256) and sha256', async () => {
    assert.equal(await blobOid(utf8('hello\n')), OID_A);
    assert.equal(await blobOid(utf8('hello hello hello hello\n'), 'sha1'), OID_B);
    assert.equal(await blobOid(new Uint8Array(0)), 'e69de29bb2d1d6434b8b29ae775ad8c2e48c5391');
    const want = crypto.createHash('sha256').update(Buffer.concat([Buffer.from('blob 6\0'), Buffer.from('hello\n')])).digest('hex');
    assert.equal(await blobOid(utf8('hello\n'), 'sha256'), want);
    await assert.rejects(blobOid(utf8('x'), 'md5'), { code: 'E_BADPARAM' });
    assert.equal(await sha256hex(utf8(MANIFEST)), crypto.createHash('sha256').update(MANIFEST).digest('hex'));
  });

  test('chunk counts and plans', async () => {
    const k = await testKey();
    const o = 'b'.repeat(40);
    for (const [size, n] of [[0, 1], [1, 1], [LIVE, 1], [LIVE + 1, 2], [8 * 1024 * 1024, 9]]) {
      assert.equal(chunkCount(size, LIVE), n, `size ${size}`);
      const plan = await planBlob(k, o, size, LIVE);
      assert.equal(plan.ids.length, n);
      assert.equal(new Set(plan.ids).size, n);
      assert.equal(plan.chunk, LIVE);
      assert.equal(plan.size, size);
    }
    const two = await planBlob(k, o, LIVE + 1, LIVE);
    assert.equal(chunkLen(two, 0), LIVE);
    assert.equal(chunkLen(two, 1), 1);
    assert.equal(chunkLen(await planBlob(k, o, 0, LIVE), 0), 0);
    await assert.rejects(planBlob(k, o, 10, 1000), { code: 'E_BADPARAM' }, 'a chunk below 64 KiB - 1024');
    await assert.rejects(planBlob(k, o, 10, LIVE + 1), { code: 'E_BADPARAM' });
    await assert.rejects(planBlob(k, o, -1, LIVE), { code: 'E_BADPARAM' });
    await assert.rejects(planBlob(k, o, C.BLOB_MAX + 1, LIVE), { code: 'E_TOOBIG' });
  });
});

describe('objects', () => {
  test('object vector 1 (codec 0): key, nonce and the exact 70 bytes; vector 2 (codec 1) opens', async () => {
    const k = await testKey();
    const plan = await planBlob(k, OID_A, 6, LIVE);
    assert.deepEqual(plan.ids, ['881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7']);
    const kn = await _test.deriveBytes(k, salt(0x10), 'termpocket-sync v1 obj', 44);
    assert.equal(hex(kn.subarray(0, 32)), '1117db93702ef1c35b44e51aabc459b61b8331d95ea199e071c763f41c016688');
    assert.equal(hex(kn.subarray(32)), 'dc492902e9d7510fa59ed46a');
    const obj = await sealChunk(k, plan, 0, utf8('hello\n'), { salt: salt(0x10), codec: 0 });
    assert.equal(obj.length, 70);
    assert.equal(hex(obj), OBJ1);
    // Deflate is not shorter here, so the automatic choice is codec 0 too.
    assert.equal(hex(await sealChunk(k, plan, 0, utf8('hello\n'), { salt: salt(0x10) })), OBJ1);
    assert.equal(text(await openChunk(k, plan, 0, unhex(OBJ1))), 'hello\n');
    const plan2 = await planBlob(k, OID_B, 24, LIVE);
    assert.equal(text(await openChunk(k, plan2, 0, unhex(OBJ2))), 'hello hello hello hello\n');
    await assert.rejects(sealChunk(k, plan, 0, utf8('hello')), { code: 'E_BADPARAM' }, 'the wrong length');
    await assert.rejects(sealChunk(k, plan, 1, utf8('hello\n')), { code: 'E_BADPARAM' }, 'no such chunk');
  });

  test('every flipped bit, another id, a newer codec, another key and header lies are refused', async () => {
    const k = await testKey();
    const plan = await planBlob(k, OID_A, 6, LIVE);
    const obj = unhex(OBJ1);
    for (let byte = 0; byte < obj.length; byte++) {
      for (const bit of [0x01, 0x80]) {
        const bad = obj.slice();
        bad[byte] ^= bit;
        await assert.rejects(openChunk(k, plan, 0, bad), undefined, `byte ${byte}`);
      }
    }
    await assert.rejects(openChunk(k, await planBlob(k, OID_B, 6, LIVE), 0, obj), { code: 'E_SYNC_DAMAGED' }, 'another blob\'s id');
    const codec2 = obj.slice();
    codec2[4] = 2;
    await assert.rejects(openChunk(k, plan, 0, codec2), (err) => err.code === 'E_SYNC_DAMAGED' && err.data.newer === true && /newer TermPocket/.test(err.message));
    const flags = obj.slice();
    flags[5] = 1;
    await assert.rejects(openChunk(k, plan, 0, flags), { code: 'E_SYNC_DAMAGED' });
    const kid = obj.slice();
    kid.fill(0, 8, 16);
    await assert.rejects(openChunk(k, plan, 0, kid), (err) => err.code === 'E_SYNC_KEY' && err.data.kid === '0000000000000000');
    await assert.rejects(openChunk(k, plan, 0, obj.slice(0, 63)), { code: 'E_SYNC_DAMAGED' });
    const n0 = obj.slice();
    n0.fill(0, 36, 40);
    await assert.rejects(openChunk(k, plan, 0, n0), { code: 'E_SYNC_DAMAGED' });
    const i1 = obj.slice();
    i1[35] = 1;
    await assert.rejects(openChunk(k, plan, 0, i1), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openChunk(k, plan, 1, obj), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openChunk(k, { ...plan, size: 7 }, 0, obj), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openChunk(k, { ...plan, ids: [plan.ids[0], '1'.repeat(64)] }, 0, obj));
  });

  test('a chunk that inflates to more than it promises is refused', async () => {
    const k = await testKey();
    const plan = await planBlob(k, 'a'.repeat(40), 10, LIVE);
    const header = Buffer.alloc(48);
    Buffer.from('TPO1').copy(header, 0);
    header[4] = 1;
    Buffer.from(KID, 'hex').copy(header, 8);
    Buffer.from(salt(0x40)).copy(header, 16);
    header.writeUInt32BE(0, 32);
    header.writeUInt32BE(1, 36);
    header.writeBigUInt64BE(10n, 40);
    const deflated = zlib.deflateRawSync(Buffer.alloc(24, 'x'));
    const ct = gcmSeal(salt(0x40), 'termpocket-sync v1 obj', deflated, Buffer.concat([header, Buffer.from(plan.ids[0])]));
    await assert.rejects(openChunk(k, plan, 0, Buffer.concat([header, ct])), { code: 'E_SYNC_DAMAGED' });
  });

  test('a codec 1 seal opens with node:crypto and node:zlib, and with openChunk', async () => {
    const k = await testKey();
    const raw = Buffer.from('abc '.repeat(500));
    const plan = await planBlob(k, gitBlobOid(raw), raw.length, LIVE);
    const obj = Buffer.from(await sealChunk(k, plan, 0, raw));
    assert.equal(obj[4], 1, 'deflate is shorter: codec 1');
    assert.ok(obj.length < raw.length);
    const header = obj.subarray(0, 48);
    assert.equal(header.subarray(0, 4).toString(), 'TPO1');
    assert.equal(header.subarray(8, 16).toString('hex'), KID);
    assert.equal(header.readUInt32BE(32), 0);
    assert.equal(header.readUInt32BE(36), 1);
    assert.equal(Number(header.readBigUInt64BE(40)), raw.length);
    const plain = gcmOpen(header.subarray(16, 32), 'termpocket-sync v1 obj', obj.subarray(48), Buffer.concat([header, Buffer.from(plan.ids[0])]));
    assert.deepEqual(zlib.inflateRawSync(plain), raw);
    assert.deepEqual(Buffer.from(await openChunk(k, plan, 0, obj)), raw);
    // Two seals of the same chunk differ (a fresh salt each time) and both open.
    const again = Buffer.from(await sealChunk(k, plan, 0, raw));
    assert.notDeepEqual(again, obj);
    assert.deepEqual(Buffer.from(await openChunk(k, plan, 0, again)), raw);
    // Forced codec 1 on a short chunk is still a valid object.
    const plan6 = await planBlob(k, OID_A, 6, LIVE);
    const forced = await sealChunk(k, plan6, 0, utf8('hello\n'), { codec: 1 });
    assert.equal(forced[4], 1);
    assert.equal(text(await openChunk(k, plan6, 0, forced)), 'hello\n');
  });

  test('openBlob: two chunks with the oid check; swapped, missing or changed chunks fail', async () => {
    const k = await testKey();
    const chunk = C.CHUNK_MIN;
    const data = crypto.randomBytes(100_000);
    const oid = gitBlobOid(data);
    const plan = await planBlob(k, oid, data.length, chunk);
    assert.equal(plan.ids.length, 2);
    const objs = new Map();
    for (let i = 0; i < 2; i++) objs.set(plan.ids[i], await sealChunk(k, plan, i, data.subarray(i * chunk, Math.min(data.length, (i + 1) * chunk))));
    const get = (id) => objs.get(id);
    assert.deepEqual(Buffer.from(await openBlob(k, plan, get, { oid, hash: 'sha1' })), data);
    await assert.rejects(openBlob(k, plan, get, { oid: '0'.repeat(40), hash: 'sha1' }), { code: 'E_SYNC_DAMAGED' });
    const swapped = (id) => objs.get(id === plan.ids[0] ? plan.ids[1] : plan.ids[0]);
    await assert.rejects(openBlob(k, plan, swapped, { oid }), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openBlob(k, plan, () => null, { oid }), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openBlob(k, plan, get, {}), { code: 'E_BADPARAM' });
  });

  test('openBlob sha256 mode: the C4 manifest literal; its sha256 equals node:crypto', async () => {
    const k = await testKey();
    const bytes = utf8(MANIFEST);
    const sum = await sha256hex(bytes);
    assert.equal(sum, crypto.createHash('sha256').update(MANIFEST, 'utf8').digest('hex'));
    const plan = await planBlob(k, `manifest:${sum}`, bytes.length, LIVE);
    assert.equal(plan.ids[0], hmacNode(kIndexNode(), `obj\nmanifest:${sum}\n${LIVE}\n0`).toString('hex'));
    const obj = await sealChunk(k, plan, 0, bytes);
    const got = await openBlob(k, plan, () => obj, { sha256: sum });
    assert.equal(text(got), MANIFEST);
    assert.deepEqual(JSON.parse(text(got)).files[0], ['a.txt', '100644', OID_A, 6, 'k']);
    await assert.rejects(openBlob(k, plan, () => obj, { sha256: '0'.repeat(64) }), { code: 'E_SYNC_DAMAGED' });
  });
});

describe('vault refs', () => {
  test('the VAULT vector (codec 0, salt 0x40) and its binding cases', async () => {
    const k = await testKey();
    const tag = await vaultTag(k, `catalog\n${MACHINE}`);
    assert.equal(tag, CATALOG_TAG);
    const sealed = await sealVault(k, tag, '{"v":1}', { salt: salt(0x40), codec: 0 });
    assert.equal(sealed.length, 55);
    assert.equal(hex(sealed), VAULT);
    assert.equal(hex(await sealVault(k, tag, utf8('{"v":1}'), { salt: salt(0x40) })), VAULT, 'automatic codec 0');
    assert.equal(text(await openVault(k, tag, sealed)), '{"v":1}');
    const other = await vaultTag(k, `shelfidx\n${MACHINE}`);
    await assert.rejects(openVault(k, other, sealed), { code: 'E_SYNC_DAMAGED' }, 'copied to another tag');
    for (const byte of [4, 20, 40, 54]) {
      const bad = sealed.slice();
      bad[byte] ^= 1;
      await assert.rejects(openVault(k, tag, bad), undefined, `byte ${byte}`);
    }
    await assert.rejects(openVault(k, tag, sealed.slice(0, 47)), { code: 'E_SYNC_DAMAGED' });
    await assert.rejects(openVault(k, tag, new Uint8Array(65_537)), { code: 'E_SYNC_DAMAGED' });
    const kid = sealed.slice();
    kid[8] ^= 0xff;
    await assert.rejects(openVault(k, tag, kid), { code: 'E_SYNC_KEY' });
    const codec = sealed.slice();
    codec[4] = 2;
    await assert.rejects(openVault(k, tag, codec), (err) => err.code === 'E_SYNC_DAMAGED' && err.data.newer === true);
  });

  test('a larger body is deflated with a fresh salt; node:crypto + node:zlib open it; too big is refused', async () => {
    const k = await testKey();
    const tag = CATALOG_TAG;
    const big = '{"name":"repo","branch":"main"},'.repeat(200);
    const a = Buffer.from(await sealVault(k, tag, big));
    const b = Buffer.from(await sealVault(k, tag, big));
    assert.notDeepEqual(a, b);
    assert.equal(a[4], 1);
    assert.ok(a.length < big.length);
    assert.equal(text(await openVault(k, tag, a)), big);
    assert.equal(text(await openVault(k, tag, b)), big);
    const header = a.subarray(0, 32);
    assert.equal(header.subarray(0, 4).toString(), 'TPV1');
    const aad = Buffer.concat([header, Buffer.from('tp-vault-v1\n'), Buffer.from(tag)]);
    const plain = gcmOpen(header.subarray(16, 32), 'termpocket-sync v1 vault', a.subarray(32), aad);
    assert.equal(zlib.inflateRawSync(plain).toString('utf8'), big);
    await assert.rejects(sealVault(k, tag, crypto.randomBytes(70_000)), (err) => err.code === 'E_TOOBIG' && err.data.max === 65_536);
    await assert.rejects(sealVault(k, 'not-a-tag', '{}'), { code: 'E_BADPARAM' });
  });

  test('parseRef rules and openVaultJson', async () => {
    const k = await testKey();
    const tag = await vaultTag(k, `webidx\n${MACHINE}`);
    const body = { v: 1, kind: 'webidx', n: 3, machine: { id: MACHINE, name: 'WINDOWS-PC', os: 'windows' } };
    const sealed = await sealVault(k, tag, JSON.stringify(body));
    const dev = `s_${'0'.repeat(24)}`;
    const json = { ok: true, tag, ver: 5, prev: 4, at: 1_700_000_000_000, dev, body: b64urlEncode(sealed), objs: [], pins: [] };
    const ref = parseRef(tag, json);
    assert.deepEqual(ref, { tag, ver: 5, prev: 4, at: 1_700_000_000_000, dev, body: json.body, objs: [], pins: [] });
    assert.deepEqual(await openVaultJson(k, ref), body);
    assert.equal(parseRef(tag, { ...json, body: `${json.body}==` }).body, json.body, 'trailing = are trimmed');
    const stored = { tag, ver: 5, at: 1, dev, body: json.body, objs: ['a'.repeat(64)], pins: [] };
    assert.equal(parseRef(tag, stored).prev, 0, 'a stored copy has no prev');
    const nulls = [
      ['another tag in the answer', { ...json, tag: '1'.repeat(32) }],
      ['ver 0', { ...json, ver: 0 }],
      ['ver not an integer', { ...json, ver: 1.5 }],
      ['a negative prev', { ...json, prev: -1 }],
      ['a negative at', { ...json, at: -1 }],
      ['a browser-made dev', { ...json, dev: 'web_0123' }],
      ['not base64url', { ...json, body: 'a+b/' }],
      ['an empty body', { ...json, body: '' }],
      ['a body over 65,536 bytes', { ...json, body: 'A'.repeat(C.VAULT_CHARS_MAX + 1) }],
      ['bad objs', { ...json, objs: ['xyz'] }],
      ['too many objs', { ...json, objs: new Array(257).fill('a'.repeat(64)) }],
      ['too many pins', { ...json, pins: new Array(17).fill('b'.repeat(64)) }],
    ];
    for (const [why, j] of nulls) assert.equal(parseRef(tag, j), null, why);
    assert.equal(parseRef('XYZ', json), null);
    assert.equal(parseRef(tag, null), null);
    assert.equal(parseRef(tag, [json]), null);
    const moved = await vaultTag(k, `catalog\n${MACHINE}`);
    await assert.rejects(openVaultJson(k, { ...ref, tag: moved }), { code: 'E_SYNC_DAMAGED' }, 'a body moved to another tag');
    const list = await sealVault(k, tag, '[1,2]');
    await assert.rejects(openVaultJson(k, { tag, body: b64urlEncode(list) }), { code: 'E_SYNC_DAMAGED' });
    const notJson = await sealVault(k, tag, '{"v":');
    await assert.rejects(openVaultJson(k, { tag, body: b64urlEncode(notJson) }), { code: 'E_SYNC_DAMAGED' });
  });
});

describe('encodings, deflate and probe', () => {
  test('base64url is strict (no padding, no other characters, canonical last bits); hex', () => {
    for (let n = 0; n <= 7; n++) {
      const b = crypto.randomBytes(n);
      const t = b64urlEncode(b);
      assert.equal(t, b.toString('base64url'));
      assert.deepEqual(Buffer.from(b64urlDecode(t)), b);
    }
    assert.deepEqual([...b64urlDecode('AA')], [0]);
    assert.deepEqual([...b64urlDecode('AAE')], [0, 1]);
    for (const bad of ['AB', 'AAB', 'A', 'AA==', 'AAA=', 'a+b/', 'AAAAA', ' AA', null, 7]) {
      assert.throws(() => b64urlDecode(bad), { code: 'E_BADPARAM' }, String(bad));
    }
    assert.deepEqual([...unhex('0aFF')], [10, 255]);
    assert.equal(hex(Uint8Array.from([0, 15, 255])), '000fff');
    assert.throws(() => unhex('abc'), { code: 'E_BADPARAM' });
    assert.throws(() => unhex('zz'), { code: 'E_BADPARAM' });
  });

  test('inflate stops at its cap; broken data gives null; deflate is raw RFC 1951', async () => {
    const bomb = zlib.deflateRawSync(Buffer.alloc(4096));
    assert.equal(await inflateRaw(bomb, 1025), null);
    const ok = await inflateRaw(bomb, 4096);
    assert.equal(ok.length, 4096);
    assert.ok(ok.every((x) => x === 0));
    assert.equal(await inflateRaw(Uint8Array.from([0xff, 0xff, 0xff, 0x00, 0x13]), 100), null);
    const d = await deflateRaw(utf8('hello hello hello hello\n'));
    assert.equal(zlib.inflateRawSync(Buffer.from(d)).toString(), 'hello hello hello hello\n');
    assert.equal(text(await inflateRaw(zlib.deflateRawSync(Buffer.from('cb48', 'utf8')), 4)), 'cb48');
  });

  test('probe(): ok here; what is missing elsewhere', async () => {
    const env = {
      crypto: globalThis.crypto,
      CompressionStream: globalThis.CompressionStream,
      DecompressionStream: globalThis.DecompressionStream,
      indexedDB: {},
      isSecureContext: true,
    };
    assert.deepEqual(await probe(env), { ok: true, missing: [] });
    assert.deepEqual(await probe({ ...env, indexedDB: undefined }), { ok: false, missing: ['indexeddb'] });
    assert.deepEqual(await probe({ ...env, isSecureContext: false, crypto: undefined }), { ok: false, missing: ['secure', 'subtle'] });
    assert.deepEqual(await probe({ ...env, DecompressionStream: undefined }), { ok: false, missing: ['streams'] });
    assert.deepEqual(await probe({}), { ok: false, missing: ['subtle', 'streams', 'indexeddb'] });
  });
});
