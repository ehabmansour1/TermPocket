// The browser's relay client for the server copy (web/js/wb/vaultnet.js, always-on step 3 C10): the
// credential header and same-origin request rules, paths and bodies, the relay's error codes, the 401
// latch, the 429/503 back-off, the upload-only pause and the in-flight caps. A fake fetch (no network).
// Run: node --test test/vaultnet.test.mjs

import { test } from 'node:test';
import assert from 'node:assert/strict';

import { createVaultNet, NET } from '../../web/js/wb/vaultnet.js';
import { RpcError } from '../../web/js/conn.js';

const CRED = { id: 's_0123456789abcdef01234567', secret: 'Ab-_'.repeat(10) + 'xyz' };
const TAG = '0123456789abcdef0123456789abcdef';
const ID = 'ab'.repeat(32);
const KID = 'bdf301efdecf499b';

const json = (status, body, headers = {}) => new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json', ...headers } });
const tick = async (n = 6) => { for (let i = 0; i < n; i++) await new Promise((r) => setImmediate(r)); };

function fakeFetch(handler) {
  const calls = [];
  const fn = async (url, init) => {
    calls.push({ url, init, body: typeof init.body === 'string' ? JSON.parse(init.body) : init.body });
    return handler(url, init, calls.length);
  };
  fn.calls = calls;
  return fn;
}

test('requests carry the credential and the same-origin rules; nothing is sent without a credential', async () => {
  assert.equal(CRED.secret.length, 43);
  const f = fakeFetch((url, init) => (init.headers['If-None-Match'] === '"3"'
    ? new Response(null, { status: 304, headers: { ETag: '"3"' } })
    : json(200, { ok: true, epoch: '0123456789abcdef', gen: 3, refs: [], machines: [], web: 1 }, { ETag: '"3"' })));
  const net = createVaultNet({ cred: CRED, fetchFn: f });
  assert.equal(net.id, CRED.id);
  const r = await net.vault();
  assert.equal(r.status, 200);
  assert.equal(r.etag, '"3"');
  assert.equal(r.body.gen, 3);
  const { url, init } = f.calls[0];
  assert.equal(url, '/sync/v1/vault');
  assert.equal(init.method, 'GET');
  assert.equal(init.headers.Authorization, `TP-Sync ${CRED.id}.${CRED.secret}`);
  assert.equal(init.credentials, 'omit');
  assert.equal(init.cache, 'no-store');
  assert.equal(init.redirect, 'error');
  assert.equal(init.mode, 'same-origin');
  assert.equal(init.referrerPolicy, 'no-referrer');
  assert.ok(init.signal, 'a timeout signal');
  assert.equal(init.body, undefined);
  assert.deepEqual(await net.vault({ etag: '"3"' }), { status: 304, etag: '"3"' });
  assert.equal(f.calls[1].init.headers['If-None-Match'], '"3"');

  for (const cred of [null, { id: 'x', secret: 'y' }, { id: CRED.id, secret: 'short' }]) {
    const f2 = fakeFetch(() => json(200, { ok: true, relay: '1.4.0' }));
    const bare = createVaultNet({ cred, fetchFn: f2 });
    assert.equal(bare.id, '');
    await assert.rejects(bare.vault(), (err) => err instanceof RpcError && err.code === 'E_AUTH' && err.data.nocred === true);
    await assert.rejects(bare.putObj(ID, new Uint8Array(1)), { code: 'E_AUTH' });
    await assert.rejects(bare.removeSelf(), { code: 'E_AUTH' });
    assert.equal(f2.calls.length, 0, 'no /sync/v1 request without a credential');
    assert.equal((await bare.healthz()).relay, '1.4.0');
    assert.equal(f2.calls[0].url, '/healthz');
    assert.equal(f2.calls[0].init.headers.Authorization, undefined, '/healthz never gets the credential');
  }
  const f3 = fakeFetch(() => json(200, { ok: true, relay: '1.4.0' }));
  await createVaultNet({ fetchFn: f3, base: 'https://pc.example.com/sync/v1/' }).healthz();
  assert.equal(f3.calls[0].url, 'https://pc.example.com/healthz');
});

test('paths and bodies of every call; bad parameters send nothing', async () => {
  const f = fakeFetch((url, init) => {
    if (url.startsWith('/sync/v1/obj/') && init.method === 'GET') return new Response(Uint8Array.from([9, 8, 7]), { status: 200 });
    return json(200, { ok: true, ver: 4 });
  });
  const net = createVaultNet({ cred: CRED, fetchFn: f });
  await net.ref(TAG, { ver: 4 });
  assert.equal(f.calls.at(-1).url, `/sync/v1/vault/${TAG}?ver=4`);
  await net.ref(TAG);
  assert.equal(f.calls.at(-1).url, `/sync/v1/vault/${TAG}`);
  assert.deepEqual(await net.putRef(TAG, { expect: 3, body: Uint8Array.from([1, 2, 3]), objs: [ID, ID] }), { ok: true, ver: 4 });
  let c = f.calls.at(-1);
  assert.equal(c.init.method, 'PUT');
  assert.equal(c.url, `/sync/v1/vault/${TAG}`);
  assert.equal(c.init.headers['Content-Type'], 'application/json');
  assert.deepEqual(c.body, { expect: 3, body: 'AQID', objs: [ID], pins: [] });
  await net.putRef(TAG, { expect: 0, body: 'AQID==' });
  assert.deepEqual(f.calls.at(-1).body, { expect: 0, body: 'AQID', objs: [], pins: [] });
  await net.delRef(TAG, { expect: 5 });
  c = f.calls.at(-1);
  assert.equal(c.init.method, 'DELETE');
  assert.equal(c.url, `/sync/v1/vault/${TAG}?expect=5`);
  const got = await net.obj(ID);
  assert.ok(got instanceof Uint8Array);
  assert.deepEqual([...got], [9, 8, 7]);
  assert.equal(f.calls.at(-1).url, `/sync/v1/obj/${ID}`);
  const bytes = Uint8Array.from([1, 2]);
  await net.putObj(ID, bytes);
  c = f.calls.at(-1);
  assert.equal(c.init.method, 'PUT');
  assert.equal(c.init.headers['Content-Type'], 'application/octet-stream');
  assert.equal(c.init.body, bytes);
  await net.self({ kid: KID });
  c = f.calls.at(-1);
  assert.equal(c.init.method, 'POST');
  assert.equal(c.url, '/sync/v1/devices/self');
  assert.deepEqual(c.body, { kid: KID });
  await net.removeSelf();
  c = f.calls.at(-1);
  assert.equal(c.init.method, 'DELETE');
  assert.equal(c.url, `/sync/v1/devices/${CRED.id}`);
  await net.usage();
  assert.equal(f.calls.at(-1).url, '/sync/v1/usage');

  const before = f.calls.length;
  const bad = [
    () => net.ref('XYZ'),
    () => net.ref(TAG, { ver: -1 }),
    () => net.putRef(TAG, { expect: -1, body: 'AA' }),
    () => net.putRef(TAG.toUpperCase(), { expect: 1, body: 'AA' }),
    () => net.putRef(TAG, { expect: 1, body: 'AA', objs: ['12'] }),
    () => net.delRef(TAG, { expect: 1.5 }),
    () => net.obj('12'),
    () => net.putObj(ID, new Uint8Array(0)),
    () => net.putObj(ID, [1, 2]),
    () => net.self({ kid: 'zz' }),
    () => net.have([ID, 'nothex']),
  ];
  for (const fn of bad) await assert.rejects(fn(), { code: 'E_BADPARAM' });
  assert.equal(f.calls.length, before);
});

test('relay errors keep their code, message and data; network errors and timeouts are E_NET', async () => {
  let next = null;
  const f = fakeFetch(() => next());
  const net = createVaultNet({ cred: CRED, fetchFn: f, timeouts: { call: 30 } });
  const cases = [
    [() => json(409, { ok: false, code: 'E_STALE', e: 'stale', ver: 7 }), 'E_STALE', { ver: 7 }, 'stale'],
    [() => json(409, { ok: false, code: 'E_MISSING', e: 'missing', missing: [ID] }), 'E_MISSING', { missing: [ID] }],
    [() => json(507, { ok: false, code: 'E_FULL', e: 'full', web: true }), 'E_FULL', { web: true }],
    [() => json(403, { ok: false, code: 'E_FORBIDDEN', e: 'not yours' }), 'E_FORBIDDEN', undefined],
    [() => json(404, { ok: false, code: 'E_NOREF', e: 'no ref' }), 'E_NOREF', undefined],
    [() => new Response('nope', { status: 404 }), 'E_NOTFOUND', undefined],
    [() => new Response('<html>', { status: 400 }), 'E_BADREQ', undefined],
    [() => new Response('oops', { status: 500 }), 'E_NET', undefined],
    [() => new Response('not json', { status: 200 }), 'E_NET', { bad: true }],
    [() => json(200, [1, 2]), 'E_NET', { bad: true }],
  ];
  for (const [res, code, data, message] of cases) {
    next = res;
    const n = f.calls.length;
    await assert.rejects(net.putRef(TAG, { expect: 1, body: 'AA' }), (err) => {
      assert.ok(err instanceof RpcError);
      assert.equal(err.method, 'putRef');
      assert.equal(err.code, code);
      assert.deepEqual(err.data, data);
      if (message) assert.equal(err.message, message);
      return true;
    });
    assert.equal(f.calls.length, n + 1, `${code}: tried once`);
  }
  next = () => Promise.reject(new TypeError('Failed to fetch'));
  await assert.rejects(net.vault(), (err) => err.code === 'E_NET' && /Failed to fetch/.test(err.data.detail));
  const slow = fakeFetch((url, init) => new Promise((resolve, reject) => {
    init.signal.addEventListener('abort', () => reject(new DOMException('aborted', 'AbortError')));
  }));
  const net2 = createVaultNet({ cred: CRED, fetchFn: slow, timeouts: { call: 20 } });
  await assert.rejects(net2.ref(TAG), (err) => err.code === 'E_NET' && err.data.timeout === true);
});

test('the timeout and the in-flight cap last until the body is read; a broken body is E_NET', async () => {
  const f = fakeFetch((url, init) => new Response(new ReadableStream({
    start(c) {
      c.enqueue(new Uint8Array([1, 2, 3]));
      init.signal.addEventListener('abort', () => c.error(new DOMException('aborted', 'AbortError')));
    },
  }), { status: 200 }));
  const net = createVaultNet({ cred: CRED, fetchFn: f, timeouts: { obj: 40 } });
  const all = [0, 1, 2, 3].map(() => net.obj(ID).then(() => null, (err) => err));
  await tick();
  assert.deepEqual(net.inflight, { gets: 3, writes: 0, queued: 1 }, 'a body that is still coming holds its lane');
  for (const err of await Promise.all(all)) {
    assert.ok(err instanceof RpcError, String(err));
    assert.equal(err.code, 'E_NET');
    assert.equal(err.data.timeout, true);
  }
  assert.deepEqual(net.inflight, { gets: 0, writes: 0, queued: 0 });

  const g = fakeFetch(() => new Response(new ReadableStream({ start(c) { c.error(new TypeError('connection reset')); } }), { status: 200 }));
  await assert.rejects(createVaultNet({ cred: CRED, fetchFn: g }).obj(ID), (err) => err instanceof RpcError && err.code === 'E_NET' && /connection reset/.test(err.data.detail));
});

test('an object answer over the limit is refused', async () => {
  const f = fakeFetch(() => new Response(new Uint8Array(NET.OBJ_MAX + 1), { status: 200 }));
  const net = createVaultNet({ cred: CRED, fetchFn: f });
  await assert.rejects(net.obj(ID), { code: 'E_TOOBIG' });
});

test('the first 401 latches: onAuthFailed runs once and later calls send nothing', async () => {
  let failed = 0;
  const f = fakeFetch((url) => (url.endsWith('/healthz')
    ? json(200, { ok: true, relay: '1.4.0' })
    : json(401, { ok: false, code: 'E_AUTH', e: 'unknown device' })));
  const net = createVaultNet({ cred: CRED, fetchFn: f, onAuthFailed: () => { failed++; } });
  await assert.rejects(net.vault(), (err) => err.code === 'E_AUTH' && err.message === 'unknown device');
  assert.equal(net.latched, true);
  await assert.rejects(net.ref(TAG), { code: 'E_AUTH' });
  await assert.rejects(net.putObj(ID, new Uint8Array(1)), { code: 'E_AUTH' });
  await assert.rejects(net.self({ kid: KID }), { code: 'E_AUTH' });
  assert.equal(f.calls.length, 1, 'one request only');
  assert.equal(failed, 1);
  assert.equal((await net.healthz()).ok, true, '/healthz is not latched');
  assert.equal(failed, 1);
});

test('503 with a short Retry-After is tried again (twice at most), then the calls pause', async () => {
  const slept = [];
  let t = 1_000_000;
  let busy = 2;
  const f = fakeFetch(() => (busy-- > 0
    ? json(503, { ok: false, code: 'E_BUSY', e: 'busy' }, { 'Retry-After': '2' })
    : json(200, { ok: true, refs: [] })));
  const net = createVaultNet({ cred: CRED, fetchFn: f, now: () => t, sleep: async (ms) => { slept.push(ms); } });
  assert.equal((await net.vault()).status, 200);
  assert.deepEqual(slept, [2000, 2000]);
  assert.equal(f.calls.length, 3);
  busy = 3;
  await assert.rejects(net.vault(), (err) => err.code === 'E_BUSY' && err.data.retryAfter === 2000);
  assert.equal(f.calls.length, 6);
  await assert.rejects(net.ref(TAG), (err) => err.code === 'E_BUSY' && err.data.retryAfter === 2000);
  assert.equal(f.calls.length, 6, 'no request while paused');
  t += 2001;
  busy = 0;
  assert.equal((await net.vault()).status, 200);
});

test('429 without Retry-After backs off 30 s, doubling to 5 min; a long Retry-After is kept', async () => {
  let t = 5_000_000;
  let mode = 'rate';
  const f = fakeFetch(() => {
    if (mode === 'ok') return json(200, { ok: true });
    if (mode === 'long') return json(429, { ok: false, code: 'E_RATE', e: 'slow down' }, { 'Retry-After': '120' });
    return json(429, { ok: false, code: 'E_RATE', e: 'slow down' });
  });
  const slept = [];
  const net = createVaultNet({ cred: CRED, fetchFn: f, now: () => t, sleep: async (ms) => { slept.push(ms); } });
  const waits = [];
  for (let i = 0; i < 6; i++) {
    const n = f.calls.length;
    await assert.rejects(net.usage(), (err) => {
      assert.equal(err.code, 'E_RATE');
      waits.push(err.data.retryAfter);
      return true;
    });
    assert.equal(f.calls.length, n + 1);
    await assert.rejects(net.ref(TAG), { code: 'E_RATE' });
    assert.equal(f.calls.length, n + 1, 'paused: no request');
    t += waits.at(-1) + 1;
  }
  assert.deepEqual(waits, [30_000, 60_000, 120_000, 240_000, 300_000, 300_000]);
  assert.deepEqual(slept, []);
  mode = 'ok';
  await net.usage();
  mode = 'rate';
  await assert.rejects(net.usage(), (err) => err.data.retryAfter === 30_000, 'a success resets the back-off');
  t += 30_001;
  mode = 'long';
  await assert.rejects(net.usage(), (err) => err.data.retryAfter === 120_000);
  assert.deepEqual(slept, [], 'a long Retry-After is not slept on');
});

test('a 429 of the daily upload limit holds back only uploads', async () => {
  const t = 9_000_000;
  let rateWeb = true;
  const f = fakeFetch((url, init) => {
    if (init.method === 'PUT' && url.includes('/obj/')) {
      return json(429, rateWeb ? { ok: false, code: 'E_RATE', e: 'daily upload limit', web: true } : { ok: false, code: 'E_RATE', e: 'slow down' }, { 'Retry-After': '3600' });
    }
    return json(200, { ok: true, ver: 1 });
  });
  const net = createVaultNet({ cred: CRED, fetchFn: f, now: () => t });
  await assert.rejects(net.putObj(ID, new Uint8Array(4)), (err) => err.code === 'E_RATE' && err.data.web === true && err.data.retryAfter === 3_600_000);
  await assert.rejects(net.putObj(ID, new Uint8Array(4)), { code: 'E_RATE' });
  assert.equal(f.calls.length, 1);
  await net.ref(TAG);
  await net.putRef(TAG, { expect: 1, body: 'AA' });
  assert.equal(f.calls.length, 3, 'reads and refs go on');

  rateWeb = false;
  const g = createVaultNet({ cred: CRED, fetchFn: f, now: () => t });
  await assert.rejects(g.putObj(ID, new Uint8Array(4)), { code: 'E_RATE' });
  const n = f.calls.length;
  await assert.rejects(g.ref(TAG), { code: 'E_RATE' }, 'another 429 holds back every call');
  assert.equal(f.calls.length, n);
});

test('at most 3 GETs and 2 writes are in flight', async () => {
  const pending = [];
  let gets = 0;
  let writes = 0;
  let maxGets = 0;
  let maxWrites = 0;
  const fetchFn = (url, init) => new Promise((resolve) => {
    const write = init.method !== 'GET';
    if (write) writes++; else gets++;
    maxGets = Math.max(maxGets, gets);
    maxWrites = Math.max(maxWrites, writes);
    pending.push(() => {
      if (write) writes--; else gets--;
      resolve(json(200, { ok: true }));
    });
  });
  const net = createVaultNet({ cred: CRED, fetchFn });
  const all = [];
  for (let i = 0; i < 5; i++) all.push(net.ref(TAG));
  await tick();
  assert.equal(pending.length, 3);
  assert.deepEqual(net.inflight, { gets: 3, writes: 0, queued: 2 });
  for (let i = 0; i < 3; i++) all.push(net.putRef(TAG, { expect: 1, body: 'AA' }));
  await tick();
  assert.equal(pending.length, 5);
  assert.deepEqual(net.inflight, { gets: 3, writes: 2, queued: 3 });
  pending.shift()();
  await tick();
  assert.equal(pending.length, 5, 'one GET done, the next one started');
  for (let round = 0; round < 10 && pending.length; round++) {
    while (pending.length) pending.shift()();
    await tick();
  }
  await Promise.all(all);
  assert.equal(maxGets, 3);
  assert.equal(maxWrites, 2);
  assert.deepEqual(net.inflight, { gets: 0, writes: 0, queued: 0 });
});

test('have() asks in batches of 1024 and keeps the order asked', async () => {
  const ids = Array.from({ length: 2500 }, (_, i) => i.toString(16).padStart(64, '0'));
  const f = fakeFetch((url, init) => {
    const asked = JSON.parse(init.body).ids;
    const missing = asked.filter((id) => parseInt(id.slice(-1), 16) % 2 === 0).reverse();
    missing.push('f'.repeat(64));
    return json(200, { ok: true, missing });
  });
  const net = createVaultNet({ cred: CRED, fetchFn: f });
  const r = await net.have([...ids, ids[0]]);
  assert.deepEqual(f.calls.map((c) => c.body.ids.length), [1024, 1024, 452]);
  assert.ok(f.calls.every((c) => c.url === '/sync/v1/obj/have' && c.init.method === 'POST'));
  assert.deepEqual(r.missing, ids.filter((id) => parseInt(id.slice(-1), 16) % 2 === 0), 'only ids that were asked, in the order asked');
  assert.deepEqual(await net.have([]), { missing: [] });
  assert.equal(f.calls.length, 3);
});
