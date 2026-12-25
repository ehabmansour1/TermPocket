// Upload/Get test vectors (M4 spec §3.9), recomputed independently with node:crypto and zlib. The Rust crate
// (crates/tp-services, synckey.rs / syncfmt.rs) asserts the same constants: if this file and the Rust tests both
// pass, the two implementations agree byte for byte. Pure computation: no network, no files.
// Run: node --test test/sync-vectors.test.mjs

import { test, describe } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import zlib from 'node:zlib';

const K = Buffer.from('000102030405060708090a0b0c0d0e0f', 'hex');
const SALT_ROOT = Buffer.from('termpocket-sync v1');
const ALPHABET = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
const C = 1047552;

const hmac = (key, text) => crypto.createHmac('sha256', key).update(text).digest();
const sha256 = (data) => crypto.createHash('sha256').update(data).digest();
const hkdf = (salt, ikm, info, len) => Buffer.from(crypto.hkdfSync('sha256', ikm, salt, info, len));
const seq = (from, n) => Buffer.from(Array.from({ length: n }, (_, i) => from + i));
const u32 = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32BE(n);
  return b;
};
const u64 = (n) => {
  const b = Buffer.alloc(8);
  b.writeBigUInt64BE(BigInt(n));
  return b;
};

/** MSB-first, 5 bits per character; `bits` bits of `buf` (the last character padded with zero bits). */
function enc(buf, bits) {
  let out = '';
  for (let pos = 0; pos < bits; pos += 5) {
    let v = 0;
    for (let k = 0; k < 5; k++) {
      const bit = pos + k;
      const on = bit < bits && (buf[bit >> 3] >> (7 - (bit & 7))) & 1;
      v = (v << 1) | on;
    }
    out += ALPHABET[v];
  }
  return out;
}

const kIndex = () => hkdf(SALT_ROOT, K, 'index', 32);
const kid = () => hmac(kIndex(), 'kid').subarray(0, 8);

function syncCode(key) {
  const check = sha256(Buffer.concat([Buffer.from('termpocket-sync-code\n'), key]));
  return enc(key, 128) + enc(check, 10);
}

function gitBlobOid(data) {
  return crypto.createHash('sha1').update(Buffer.concat([Buffer.from(`blob ${data.length}\0`), data])).digest('hex');
}

function objKeyNonce(salt) {
  const okm = hkdf(salt, K, 'termpocket-sync v1 obj', 44);
  return { key: okm.subarray(0, 32), nonce: okm.subarray(32, 44) };
}

function recKeyNonce(salt) {
  const okm = hkdf(salt, K, 'termpocket-sync v1 rec', 44);
  return { key: okm.subarray(0, 32), nonce: okm.subarray(32, 44) };
}

const objId = (o, chunk, i) => hmac(kIndex(), `obj\n${o}\n${chunk}\n${i}`).toString('hex');

function objHeader({ codec, salt, i, n, size }) {
  return Buffer.concat([Buffer.from('TPO1'), Buffer.from([codec, 0, 0, 0]), kid(), salt, u32(i), u32(n), u64(size)]);
}

function sealObject({ codec, plain, salt, i, n, size, id }) {
  const header = objHeader({ codec, salt, i, n, size });
  const { key, nonce } = objKeyNonce(salt);
  const c = crypto.createCipheriv('aes-256-gcm', key, nonce);
  c.setAAD(Buffer.concat([header, Buffer.from(id, 'ascii')]));
  return Buffer.concat([header, c.update(plain), c.final(), c.getAuthTag()]);
}

function openObject(obj, id) {
  const header = obj.subarray(0, 48);
  const salt = obj.subarray(16, 32);
  const { key, nonce } = objKeyNonce(salt);
  const d = crypto.createDecipheriv('aes-256-gcm', key, nonce);
  d.setAAD(Buffer.concat([header, Buffer.from(id, 'ascii')]));
  d.setAuthTag(obj.subarray(obj.length - 16));
  return Buffer.concat([d.update(obj.subarray(48, obj.length - 16)), d.final()]);
}

const recA = ({ dev, dseq, tags, objs }) => Buffer.from(`${dev}\n${dseq}\n${tags.join(',')}\n${objs.join(',')}`, 'utf8');

function sealRecord({ json, salt, a }) {
  const header = Buffer.concat([Buffer.from('TPR1'), Buffer.from([0, 0, 0, 0]), kid(), salt]);
  const { key, nonce } = recKeyNonce(salt);
  const c = crypto.createCipheriv('aes-256-gcm', key, nonce);
  c.setAAD(Buffer.concat([header, a]));
  return Buffer.concat([header, c.update(Buffer.from(json, 'utf8')), c.final(), c.getAuthTag()]);
}

function openRecord(bytes, a) {
  const header = bytes.subarray(0, 32);
  const { key, nonce } = recKeyNonce(bytes.subarray(16, 32));
  const d = crypto.createDecipheriv('aes-256-gcm', key, nonce);
  d.setAAD(Buffer.concat([header, a]));
  d.setAuthTag(bytes.subarray(bytes.length - 16));
  return Buffer.concat([d.update(bytes.subarray(32, bytes.length - 16)), d.final()]);
}

describe('§3.9 keys, codes and ids', () => {
  test('HKDF-Extract PRK, K_index and kid', () => {
    assert.equal(hmac(SALT_ROOT, K).toString('hex'), '67fd80f102fc56f50756761a32cb0fee56ac0a406e9e5cf7e2ff6198b5db1eee');
    assert.equal(kIndex().toString('hex'), '6d5134730b6f8751381f0bf32e99b3fb2a48b03463d33947ebcec81f6194b831');
    assert.equal(kid().toString('hex'), 'bdf301efdecf499b');
  });

  test('sync code (28 characters, groups of 4) and stored form', () => {
    const code = syncCode(K);
    assert.equal(code, '000G40R40M30E209185GR38E1WXG');
    assert.equal(code.match(/.{4}/g).join('-'), '000G-40R4-0M30-E209-185G-R38E-1WXG');
    // The 2 padding bits of the 26th character are zero: it is a multiple of 4 in the alphabet.
    assert.equal(ALPHABET.indexOf(code[25]) & 3, 0);
    assert.equal(`v1.${kid().toString('hex')}.${K.toString('base64url')}`, 'v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw');
    // A changed key character no longer matches the 10-bit check.
    const typo = `${code.slice(0, 5)}${code[5] === '1' ? '2' : '1'}${code.slice(6)}`;
    assert.notEqual(syncCode(decode26(typo.slice(0, 26))).slice(26), typo.slice(26));
  });

  test('repository tags', () => {
    const tag = (text) => hmac(kIndex(), text).toString('hex').slice(0, 32);
    assert.equal(tag('root\ne83c5163316f89bfbde7d9ab23ca2e25604af290'), 'd70bb4348da240ef48f3c0c3697b9a99');
    assert.equal(tag('remote\ngithub.com/owner/repo'), 'fbfa57677ef63f874b0136c646e75471');
    assert.equal(tag('remote\ngitlab.example.com/group/sub/proj'), '3b42ad19f945d59381fc0c2156d43c56');
  });

  test('worktree and stream ids', () => {
    const machine = '01JF0000000000000000000000';
    const wt = sha256(`wt\n${machine}\nc:\\users\\me\\proj\\.git`).toString('hex').slice(0, 16);
    assert.equal(wt, '8137a7268401bf52');
    assert.equal(sha256(`stream\nserver\n${machine}\n${wt}\nmain`).toString('hex').slice(0, 16), '27849e3a443d31b7');
  });
});

/** The 128 key bits of 26 code characters (inverse of enc; for the typo check only). */
function decode26(chars) {
  const out = Buffer.alloc(16);
  let bit = 0;
  for (const ch of chars) {
    const v = ALPHABET.indexOf(ch);
    for (let k = 4; k >= 0; k--) {
      if (bit < 128 && (v >> k) & 1) out[bit >> 3] |= 1 << (7 - (bit & 7));
      bit += 1;
    }
  }
  return out;
}

describe('§3.9 objects', () => {
  test('object vector 1 (codec 0): id, key, nonce and the exact 70 bytes', () => {
    const blob = Buffer.from('hello\n');
    const oid = gitBlobOid(blob);
    assert.equal(oid, 'ce013625030ba8dba906f756967f9e9ca394464a');
    const id = objId(oid, C, 0);
    assert.equal(id, '881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7');
    const salt = seq(0x10, 16);
    const { key, nonce } = objKeyNonce(salt);
    assert.equal(key.toString('hex'), '1117db93702ef1c35b44e51aabc459b61b8331d95ea199e071c763f41c016688');
    assert.equal(nonce.toString('hex'), 'dc492902e9d7510fa59ed46a');
    const obj = sealObject({ codec: 0, plain: blob, salt, i: 0, n: 1, size: 6, id });
    assert.equal(obj.length, 70);
    assert.equal(
      obj.toString('hex'),
      '54504f3100000000bdf301efdecf499b101112131415161718191a1b1c1d1e1f00000000000000010000000000000006609628c2ffc6983cab47691eef9fcc4b1db8d58d08e4',
    );
    assert.deepEqual(openObject(obj, id), blob);
  });

  test('object vector 2 (codec 1): raw deflate, the exact 75 bytes, decrypt + inflate', () => {
    const blob = Buffer.from('hello hello hello hello\n');
    const oid = gitBlobOid(blob);
    assert.equal(oid, '38df49a8e0e8b97dcb77e25c48043be4c3b0ae7d');
    const deflated = zlib.deflateRawSync(blob, { level: 6 });
    assert.equal(deflated.toString('hex'), 'cb48cdc9c957c84027b900');
    const id = objId(oid, C, 0);
    assert.equal(id, '6a9bef07e8c0f723cc662932728c8bcbc80eed94df160b377d271f2b722b9b30');
    const obj = sealObject({ codec: 1, plain: deflated, salt: seq(0x30, 16), i: 0, n: 1, size: 24, id });
    assert.equal(obj.length, 75);
    assert.equal(
      obj.toString('hex'),
      '54504f3101000000bdf301efdecf499b303132333435363738393a3b3c3d3e3f000000000000000100000000000000186a04f91c27f4e137892afc2401b5cfd75816f12d5ed8260577218a',
    );
    const plain = zlib.inflateRawSync(openObject(obj, id), { maxOutputLength: 25 });
    assert.deepEqual(plain, blob);
  });

  test('negative: any flipped bit of header, ciphertext or tag, or another id, fails to decrypt', () => {
    const blob = Buffer.from('hello\n');
    const id = objId(gitBlobOid(blob), C, 0);
    const obj = sealObject({ codec: 0, plain: blob, salt: seq(0x10, 16), i: 0, n: 1, size: 6, id });
    // Header bytes outside the salt (the salt changes the key: also a failure), ciphertext, tag.
    for (const at of [0, 4, 8, 15, 20, 35, 40, 47, 48, 53, 60, 69]) {
      const bad = Buffer.from(obj);
      bad[at] ^= 0x01;
      assert.throws(() => openObject(bad, id), undefined, `bit flipped at ${at}`);
    }
    assert.throws(() => openObject(obj, objId(gitBlobOid(blob), C, 1)), undefined, 'another chunk id');
    // Inflate never produces more than promised: the cap is the expected length + 1.
    const bomb = zlib.deflateRawSync(Buffer.alloc(4096));
    assert.throws(() => zlib.inflateRawSync(bomb, { maxOutputLength: 1025 }));
  });
});

describe('§3.9 records', () => {
  const header = { dev: 's_000000000000000000000001', dseq: 7, tags: ['d70bb4348da240ef48f3c0c3697b9a99'], objs: [] };
  const json = '{"v":1,"kind":"retract","paths":["a.txt"]}';

  test('record vector (codec 0): A, key, nonce and the exact body', () => {
    assert.equal(recA(header).toString('utf8'), 's_000000000000000000000001\n7\nd70bb4348da240ef48f3c0c3697b9a99\n');
    const salt = seq(0x20, 16);
    const { key, nonce } = recKeyNonce(salt);
    assert.equal(key.toString('hex'), '186fab142d6d96248848209ce09a85ccbf0c856b52acde64ccac06039fd3997d');
    assert.equal(nonce.toString('hex'), 'f50499bb0b90bcff72cbf4c7');
    const body = sealRecord({ json, salt, a: recA(header) }).toString('base64url');
    assert.equal(body, 'VFBSMQAAAAC98wHv3s9JmyAhIiMkJSYnKCkqKywtLi8M8C-aGNxVDytQbOgTVZO8-h-RhHv-QtS5cWvhytez1InhARnunOGxZVxUgdVobrjeyuaDHtORzUZd');
    assert.equal(openRecord(Buffer.from(body, 'base64url'), recA(header)).toString('utf8'), json);
  });

  test('negative: another dev, dseq, tags or objs in the AAD fails to decrypt', () => {
    const bytes = sealRecord({ json, salt: seq(0x20, 16), a: recA(header) });
    const variants = [
      { ...header, dev: 's_000000000000000000000002' },
      { ...header, dseq: 8 },
      { ...header, tags: ['fbfa57677ef63f874b0136c646e75471'] },
      { ...header, tags: [...header.tags, 'fbfa57677ef63f874b0136c646e75471'] },
      { ...header, objs: ['881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7'] },
      { ...header, dev: 'live:00000000000000000000000000000000', dseq: 0 },
    ];
    for (const v of variants) assert.throws(() => openRecord(bytes, recA(v)), undefined, JSON.stringify(v));
  });
});

describe('§3.9 vault refs (always-on, also opened by the browser)', () => {
  const machine = '01JF0000000000000000000000';
  const tag = () => hmac(kIndex(), `catalog\n${machine}`).toString('hex').slice(0, 32);
  const vaultAad = (header, t) => Buffer.concat([header, Buffer.from('tp-vault-v1\n'), Buffer.from(t, 'ascii')]);

  function sealVault({ t, plain, salt, codec = 0 }) {
    const header = Buffer.concat([Buffer.from('TPV1'), Buffer.from([codec, 0, 0, 0]), kid(), salt]);
    const okm = hkdf(salt, K, 'termpocket-sync v1 vault', 44);
    const c = crypto.createCipheriv('aes-256-gcm', okm.subarray(0, 32), okm.subarray(32, 44));
    c.setAAD(vaultAad(header, t));
    return Buffer.concat([header, c.update(plain), c.final(), c.getAuthTag()]);
  }

  function openVault(bytes, t) {
    const header = bytes.subarray(0, 32);
    const okm = hkdf(bytes.subarray(16, 32), K, 'termpocket-sync v1 vault', 44);
    const d = crypto.createDecipheriv('aes-256-gcm', okm.subarray(0, 32), okm.subarray(32, 44));
    d.setAAD(vaultAad(header, t));
    d.setAuthTag(bytes.subarray(bytes.length - 16));
    return Buffer.concat([d.update(bytes.subarray(32, bytes.length - 16)), d.final()]);
  }

  test('vault vector (codec 0, salt 0x40..): the tag and the exact 55 bytes', () => {
    assert.equal(tag(), '020b2cd344c0ebd4363953750b7bfcc2');
    const sealed = sealVault({ t: tag(), plain: Buffer.from('{"v":1}'), salt: seq(0x40, 16) });
    assert.equal(sealed.length, 55);
    assert.equal(sealed.toString('hex'), '5450563100000000bdf301efdecf499b404142434445464748494a4b4c4d4e4f'
      + 'fd3c016e090f661c9ea597b007d134f3a9316201972ecb');
    assert.equal(openVault(sealed, tag()).toString('utf8'), '{"v":1}');
  });

  test('negative: another tag, a flipped byte or a cut body fails to open', () => {
    const sealed = sealVault({ t: tag(), plain: Buffer.from('{"v":1}'), salt: seq(0x40, 16) });
    const other = hmac(kIndex(), `shelfidx\n${machine}`).toString('hex').slice(0, 32);
    assert.throws(() => openVault(sealed, other), undefined, 'a body copied to another tag');
    for (const at of [4, 20, 40, 54]) {
      const bad = Buffer.from(sealed);
      bad[at] ^= 0x01;
      assert.throws(() => openVault(bad, tag()), undefined, `byte ${at}`);
    }
    assert.throws(() => openVault(sealed.subarray(0, 47), tag()), undefined, 'cut');
    // Codec 1 is raw deflate inside the same seal.
    const plain = Buffer.from('{"v":1,"pad":"' + 'x'.repeat(200) + '"}');
    const packed = sealVault({ t: tag(), plain: zlib.deflateRawSync(plain), salt: seq(0x50, 16), codec: 1 });
    assert.equal(packed[4], 1);
    assert.deepEqual(zlib.inflateRawSync(openVault(packed, tag())), plain);
  });
});
