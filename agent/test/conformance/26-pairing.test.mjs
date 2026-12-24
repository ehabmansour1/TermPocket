// Conformance 26 (M7, m67-spec §11.4): pairing with a code through the front door, black-box (the pairing.test.mjs
// cases 1–10 that are not about devices.*, which 27 covers): pair.begin, pair.exchange from a device behind the
// relay's local leg (X-Forwarded-For + X-TermPocket-Via: relay), pair.waiting / pair.pending / pair.done,
// allow, deny, cancel, nobody answers (knob) and expired codes (test clock), wrong codes and the limiter, one use
// per code, three waiting requests, probe sockets, device.connected once per 10 minutes (test clock), no secret
// in the logs, and relay.set against a stand-in relay (the link, the routes, the tags, a phone through it).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  closeAll,
  delay,
  httpReq,
  localPeer,
  MACHINE_ID,
  pairDevice,
  requireCap,
  SKIP,
  startStack,
  viaRelay,
  waitFor,
  wsPeer,
} from './lib.mjs';
import { startStandIn } from './standin.mjs';

const FILE = '26-pairing.test.mjs';
const CODE_RE = /^[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}$/;
const PUBLIC = 'https://pc.example.com';

// Wire constants, inlined (m67 §11.3: the suite never imports agent/src, which Phase C deletes). The same values
// are in agent/test/vectors/devices.json and pairing-codes.json.
const DEVICE_ID_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}$/;
const DEVICE_TOKEN_RE = /^d_[0-9A-HJKMNP-TV-Z]{26}\.[A-Za-z0-9_-]{43}$/;
const E_PAIR_WRONG = 'the pairing code is wrong or has expired';
const E_PAIR_USED = 'this pairing code was already used: if this was not you, press Deny on the PC';
const E_PAIR_GONE = 'that request is no longer waiting';
const E_DENIED_NO = 'the PC did not allow this device';
const E_DENIED_TIMEOUT = 'nobody answered on the PC within 2 minutes';
/** A typed code → its 10 canonical characters, or null (upper case, no dash or space, O→0, I and L→1). */
function normalizeCode(text) {
  if (typeof text !== 'string' || text.length > 64) return null;
  const s = text.toUpperCase().replace(/[-\s]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1');
  return /^[0-9A-HJKMNP-TV-Z]{10}$/.test(s) ? s : null;
}
/** The relay rendezvous tag of a normalised code: the first 32 hex of sha256("termpocket-pair\n" + code). */
const pairTag = (code) => crypto.createHash('sha256').update(`termpocket-pair\n${code}`, 'utf8').digest('hex').slice(0, 32);

/** Start an exchange from a proxied socket; resolves {phone, answer (promise of the res frame), pending, code}. */
async function startExchange(stack, local, { code, name, kind = 'phone', headers = viaRelay() } = {}) {
  const c = code ?? (await local.ok('pair.begin', {})).code;
  const phone = await wsPeer(stack.port, { headers });
  const answer = phone.req('pair.exchange', { code: c, name, kind });
  const pending = await local.waitEvent('pair.pending', (p) => p.name === name, 15_000);
  return { phone, answer, pending, code: c };
}

const statusOf = async (stack) => JSON.parse((await httpReq(stack.port, '/status')).body);

describe('26 pairing with a code', { skip: SKIP }, () => {
  let stack;
  let local;
  let tailscaleOn = false;
  before(async () => {
    stack = await startStack({ config: { publicUrl: PUBLIC } });
    local = await localPeer(stack);
    const ts = await waitFor(() => stack.lines.find((l) => l.t === 'tailscale'), 30_000, 'the tailscale line');
    tailscaleOn = ts.state === 'on';
  });
  after(closeAll);

  test('1. pair.begin from this PC: code, link, routes; never from another device', async () => {
    const t0 = Date.now();
    const r = await local.ok('pair.begin', {});
    assert.deepEqual(Object.keys(r).sort(), ['code', 'expiresAt', 'link', 'machineId', 'name', 'pairId', 'routes']);
    assert.match(r.code, CODE_RE);
    assert.match(r.pairId, /^pp_[A-Za-z0-9_-]{12}$/);
    assert.equal(r.machineId, MACHINE_ID);
    assert.equal(r.name, os.hostname());
    assert.ok(r.expiresAt >= t0 + 600_000 - 5_000 && r.expiresAt <= Date.now() + 600_000 + 5_000, `expiresAt ${r.expiresAt}`);
    if (!tailscaleOn) {
      assert.deepEqual(r.routes, [{ kind: 'manual', url: PUBLIC }]);
      assert.equal(r.link, `${PUBLIC}/?m=${MACHINE_ID}#pair=${r.code.replace('-', '')}`);
    }
    assert.notEqual((await local.ok('pair.begin', {})).code, r.code, 'every pair.begin is a new code');
    assert.equal((await local.req('pair.begin', { scope: 'view' })).code, 'E_BADPARAM');
    assert.equal((await local.req('pair.begin', { scope: 'view' })).e, 'view-only pairing is not available yet');
    assert.equal((await local.req('pair.begin', { scope: 'admin' })).e, 'missing or invalid parameter: scope');
    assert.equal((await local.ok('pair.begin', { scope: 'full' })).code.length, 11);

    // The master token from another device (legacy pairing is on): authenticated, but not this PC.
    const other = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '203.0.113.7' } });
    const auth = await other.req('auth', { token: stack.token, client: 'conformance' });
    assert.equal(auth.ok, true, JSON.stringify(auth));
    assert.equal(auth.r.deviceId, 'legacy');
    for (const [m, p] of [['pair.begin', {}], ['pair.approve', { req: 'r_whatever00', allow: true }], ['devices.legacy', { enabled: false }]]) {
      const x = await other.req(m, p);
      assert.deepEqual({ ok: x.ok, code: x.code, e: x.e }, { ok: false, code: 'E_FORBIDDEN', e: 'only TermPocket on this PC can do that' }, m);
    }
    await other.close();
    // pair.approve parameters.
    for (const [p, e] of [
      [{ allow: true }, 'missing or invalid parameter: req'],
      [{ req: 'x'.repeat(65), allow: true }, 'missing or invalid parameter: req'],
      [{ req: 'r_whatever00' }, 'missing or invalid parameter: allow'],
      [{ req: 'r_whatever00', allow: 'yes' }, 'missing or invalid parameter: allow'],
    ]) {
      const x = await local.req('pair.approve', p);
      assert.deepEqual({ code: x.code, e: x.e }, { code: 'E_BADPARAM', e }, JSON.stringify(p));
    }
    const gone = await local.req('pair.approve', { req: 'r_whatever00', allow: true });
    assert.deepEqual({ code: gone.code, e: gone.e }, { code: 'E_PAIR', e: E_PAIR_GONE });
  });

  test('2. exchange over the relay: pair.waiting, pair.pending, approve → token; auth → d_…, stored name', async () => {
    const { phone, answer, pending } = await startExchange(stack, local, { name: 'Pixel 26' });
    const waiting = await phone.waitEvent('pair.waiting');
    assert.deepEqual(Object.keys(waiting).sort(), ['expires', 'pc']);
    assert.equal(waiting.pc, os.hostname());
    assert.equal(waiting.expires, pending.expires);
    assert.deepEqual(Object.keys(pending).sort(), ['expires', 'ip', 'kind', 'name', 'req', 'via']);
    assert.match(pending.req, /^r_[A-Za-z0-9_-]{8,40}$/);
    assert.equal(pending.kind, 'phone');
    assert.equal(pending.via, 'relay');
    assert.equal(pending.ip, '203.0.113.9');
    assert.ok(pending.expires > Date.now() + 100_000 && pending.expires <= Date.now() + 120_000);
    assert.deepEqual((await local.ok('devices.list', {})).pending, [pending]);
    assert.equal((await statusOf(stack)).devices.pending, 1);
    const line = await stack.nextLine((l) => l.t === 'pair.request' && l.req === pending.req, 'pair.request');
    assert.deepEqual({ ...line }, { t: 'pair.request', ...pending });

    assert.deepEqual(await local.ok('pair.approve', { req: pending.req, allow: true }), { result: 'allowed' });
    const res = await answer;
    assert.equal(res.ok, true, JSON.stringify(res));
    assert.deepEqual(Object.keys(res.r).sort(), ['deviceId', 'machineId', 'name', 'routes', 'scope', 'token']);
    assert.match(res.r.deviceId, DEVICE_ID_RE);
    assert.match(res.r.token, DEVICE_TOKEN_RE);
    assert.ok(res.r.token.startsWith(`${res.r.deviceId}.`));
    assert.equal(res.r.machineId, MACHINE_ID);
    assert.equal(res.r.name, os.hostname());
    assert.equal(res.r.scope, 'full');
    assert.ok(Array.isArray(res.r.routes));
    assert.deepEqual(await phone.closed, { code: 1000, reason: 'paired' });
    const done = await local.waitEvent('pair.done', (p) => p.req === pending.req);
    assert.deepEqual(done, { req: pending.req, result: 'allowed', deviceId: res.r.deviceId, name: 'Pixel 26' });
    const doneLine = await stack.nextLine((l) => l.t === 'pair.done' && l.req === pending.req, 'pair.done');
    assert.deepEqual({ ...doneLine }, { t: 'pair.done', req: pending.req, result: 'allowed', deviceId: res.r.deviceId });
    await local.waitEvent('devices.changed');
    const late = await local.req('pair.approve', { req: pending.req, allow: false });
    assert.deepEqual({ code: late.code, e: late.e }, { code: 'E_PAIR', e: E_PAIR_GONE }, 'a second answer changes nothing');

    // The device connects with its token; the stored name wins over what auth says.
    const dev = await wsPeer(stack.port, { headers: viaRelay() });
    const auth = await dev.req('auth', { token: res.r.token, client: 'conformance', device: 'DESKTOP-PC' });
    assert.equal(auth.ok, true, JSON.stringify(auth));
    assert.equal(auth.r.deviceId, res.r.deviceId);
    assert.equal(auth.r.scope, 'full');
    assert.ok(auth.r.features.includes('devices'));
    const row = (await statusOf(stack)).phones.find((x) => x.deviceId === res.r.deviceId);
    assert.equal(row.device, 'Pixel 26');
    assert.equal(row.via, 'relay');
    assert.equal(row.ip, '203.0.113.9');
    // Re-auth: the same token is fine, the master token on that socket is not (another device).
    assert.equal((await dev.ok('auth', { token: res.r.token })).deviceId, res.r.deviceId);
    const master = await dev.req('auth', { token: stack.token });
    assert.deepEqual({ ok: master.ok, e: master.e }, { ok: false, e: 'bad token' });
    // A token of the right shape that this PC never issued.
    const forged = await wsPeer(stack.port, { headers: viaRelay('203.0.113.200') });
    const f = await forged.req('auth', { token: `${res.r.deviceId}.${'A'.repeat(43)}` });
    assert.equal(f.e, 'bad token');
    assert.deepEqual(await forged.closed, { code: 4401, reason: 'bad token' });
    await dev.close();
  });

  test('3. deny → E_DENIED, 4403; the device goes away while waiting → cancelled', async () => {
    const a = await startExchange(stack, local, { name: 'Denied 26' });
    assert.deepEqual(await local.ok('pair.approve', { req: a.pending.req, allow: false }), { result: 'denied' });
    const res = await a.answer;
    assert.deepEqual({ ok: res.ok, code: res.code, e: res.e }, { ok: false, code: 'E_DENIED', e: E_DENIED_NO });
    assert.deepEqual(await a.phone.closed, { code: 4403, reason: 'denied' });
    const line = await stack.nextLine((l) => l.t === 'pair.done' && l.req === a.pending.req, 'pair.done denied');
    assert.deepEqual({ ...line }, { t: 'pair.done', req: a.pending.req, result: 'denied' });
    assert.deepEqual(await local.waitEvent('pair.done', (p) => p.req === a.pending.req), { req: a.pending.req, result: 'denied', name: 'Denied 26' });

    const c = await startExchange(stack, local, { name: 'Gone 26' });
    c.phone.ws.terminate();
    const cancelled = await stack.nextLine((l) => l.t === 'pair.done' && l.req === c.pending.req, 'pair.done cancelled');
    assert.equal(cancelled.result, 'cancelled');
    const late = await local.req('pair.approve', { req: c.pending.req, allow: true });
    assert.deepEqual({ code: late.code, e: late.e }, { code: 'E_PAIR', e: E_PAIR_GONE });
    const names = (await local.ok('devices.list', {})).devices.map((d) => d.name);
    assert.ok(!names.includes('Denied 26') && !names.includes('Gone 26'), JSON.stringify(names));
  });

  test('4. wrong codes: E_PAIR, 4401 "bad pairing code", counted; 10 void the live codes; the 11th → 4429', async () => {
    const { code } = await local.ok('pair.begin', {});
    const wrong = code === '00000-00000' ? '11111-11111' : '00000-00000';
    const before = (await statusOf(stack)).security.authFailures;
    for (let i = 0; i < 10; i++) {
      const p = await wsPeer(stack.port, { headers: viaRelay('203.0.113.50') });
      const res = await p.req('pair.exchange', { code: wrong, name: 'Guess', kind: 'phone' });
      assert.deepEqual({ ok: res.ok, code: res.code, e: res.e }, { ok: false, code: 'E_PAIR', e: E_PAIR_WRONG });
      assert.deepEqual(await p.closed, { code: 4401, reason: 'bad pairing code' });
    }
    assert.equal((await statusOf(stack)).security.authFailures, before + 10);
    // A malformed code or name is a typo, not a guess: E_BADPARAM, "bad pairing request", nothing counted.
    for (const [p, e] of [
      [{ code: 'ABC', name: 'x' }, 'missing or invalid parameter: code'],
      [{ name: 'x' }, 'missing or invalid parameter: code'],
      [{ code: wrong, name: '' }, 'missing or invalid parameter: name'],
    ]) {
      const typo = await wsPeer(stack.port, { headers: viaRelay('203.0.113.51') });
      const r = await typo.req('pair.exchange', p);
      assert.deepEqual({ code: r.code, e: r.e }, { code: 'E_BADPARAM', e }, JSON.stringify(p));
      assert.deepEqual(await typo.closed, { code: 4401, reason: 'bad pairing request' });
    }
    assert.equal((await statusOf(stack)).security.authFailures, before + 10);
    const blocked = await wsPeer(stack.port, { headers: viaRelay('203.0.113.50') });
    assert.deepEqual(await blocked.closed, { code: 4429, reason: 'too many failed auth attempts' });
    // The right code from elsewhere: voided after 10 wrong codes.
    const late = await wsPeer(stack.port, { headers: viaRelay('203.0.113.52') });
    const res = await late.req('pair.exchange', { code, name: 'Late', kind: 'phone' });
    assert.deepEqual({ code: res.code, e: res.e }, { code: 'E_PAIR', e: E_PAIR_WRONG });
    assert.deepEqual((await local.ok('devices.list', {})).pending, []);
    // Spellings: lower case, no dash, spaces and the look-alikes I L O U are the same code.
    const fresh = (await local.ok('pair.begin', {})).code;
    const sloppy = ` ${fresh.toLowerCase().replace('-', ' ').replace(/0/g, 'o').replace(/1/g, 'l')} `;
    assert.equal(normalizeCode(sloppy), fresh.replace('-', ''));
    const s = await startExchange(stack, local, { code: sloppy, name: 'Sloppy 26', headers: viaRelay('203.0.113.53') });
    assert.deepEqual(await local.ok('pair.approve', { req: s.pending.req, allow: false }), { result: 'denied' });
    await s.answer;
  });

  test('5. a code works once; three waiting requests → E_BUSY "busy" (the code is not spent)', async () => {
    const first = await pairDevice(stack, local, { name: 'First 26', headers: viaRelay('203.0.113.59') });
    const again = await wsPeer(stack.port, { headers: viaRelay('203.0.113.60') });
    const res = await again.req('pair.exchange', { code: first.code, name: 'Second 26', kind: 'phone' });
    assert.deepEqual({ code: res.code, e: res.e }, { code: 'E_PAIR', e: E_PAIR_USED });
    assert.deepEqual(await again.closed, { code: 4401, reason: 'bad pairing code' });

    const a = await startExchange(stack, local, { name: 'A 26' });
    const b = await startExchange(stack, local, { name: 'B 26' });
    const c = await startExchange(stack, local, { name: 'C 26' });
    const { code } = await local.ok('pair.begin', {});
    const busy = await wsPeer(stack.port, { headers: viaRelay('203.0.113.61') });
    const r = await busy.req('pair.exchange', { code, name: 'D 26', kind: 'phone' });
    assert.deepEqual({ code: r.code, e: r.e }, { code: 'E_BUSY', e: 'too many pairing requests are waiting: answer them on the PC first' });
    assert.deepEqual(await busy.closed, { code: 4401, reason: 'busy' });
    for (const x of [a, b, c]) await local.ok('pair.approve', { req: x.pending.req, allow: false });
    const d = await startExchange(stack, local, { code, name: 'D 26' });
    await local.ok('pair.approve', { req: d.pending.req, allow: true });
    assert.equal((await d.answer).ok, true);
  });

  test('7c. auth {probe:true}: no device.connected, no devices.changed; lastSeen still updated', async () => {
    const dev = await pairDevice(stack, local, { name: 'Probe 26', kind: 'computer' });
    await delay(700); // the coalesced devices.changed of the pairing itself
    const mark = local.events.length;
    const lineMark = stack.lines.length;
    const p = await wsPeer(stack.port, { headers: viaRelay() });
    const r = await p.req('auth', { token: dev.token, client: 'conformance', probe: true });
    assert.equal(r.ok, true);
    await p.close();
    await delay(900);
    assert.deepEqual(local.events.slice(mark).filter((e) => e.ev === 'device.connected' || e.ev === 'devices.changed'), []);
    assert.ok(!stack.lines.slice(lineMark).some((l) => l.t === 'device.connected'));
    const row = (await local.ok('devices.list', {})).devices.find((x) => x.id === dev.deviceId);
    assert.ok(Number.isInteger(row.lastSeen) && row.lastSeen > 0, JSON.stringify(row));
    assert.equal(row.kind, 'computer');
    // Without probe: both.
    const q = await wsPeer(stack.port, { headers: viaRelay() });
    assert.equal((await q.req('auth', { token: dev.token, client: 'conformance' })).ok, true);
    assert.deepEqual(await local.waitEvent('device.connected', (x) => x.deviceId === dev.deviceId), { deviceId: dev.deviceId, name: 'Probe 26', kind: 'computer', via: 'relay' });
    await waitFor(() => local.events.slice(mark).some((e) => e.ev === 'devices.changed'), 5_000, 'devices.changed');
    await q.close();
  });

  test('10. no master token, device token, code or #pair= link in any log', async () => {
    const dev = await pairDevice(stack, local, { name: 'Logged 26' });
    const p = await wsPeer(stack.port, { headers: viaRelay() });
    await p.req('auth', { token: dev.token, client: 'conformance' });
    const page = await httpReq(stack.port, '/pair');
    const shown = page.body.match(/[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}/)[0];
    const wrong = await wsPeer(stack.port, { headers: viaRelay('203.0.113.90') });
    await wrong.req('pair.exchange', { code: shown === '22222-22222' ? '33333-33333' : '22222-22222', name: 'x' });
    await wrong.closed;
    await delay(300);
    const text = stack.log;
    const secrets = [stack.token, dev.token, dev.token.split('.')[1], dev.code, dev.code.replace('-', ''), shown, shown.replace('-', '')];
    for (const s of secrets) assert.ok(!text.includes(s), `a secret reached the log: ${s.slice(0, 4)}…`);
    assert.ok(!/#pair=/.test(text));
    const status = (await httpReq(stack.port, '/status')).body;
    for (const s of secrets) assert.ok(!status.includes(s), `a secret reached /status: ${s.slice(0, 4)}…`);
    await p.close();
  });

  test('relay.set against a stand-in relay: link and routes follow, tags reach it, a phone pairs through it', { timeout: 120_000 }, async () => {
    const sr = await startStandIn();
    try {
      const r = await local.ok('relay.set', { url: sr.url, key: sr.key }, 30_000);
      assert.equal(r.multi, true);
      const saved = JSON.parse(fs.readFileSync(path.join(stack.home, 'relay.json'), 'utf8').replace(/^\uFEFF/, ''));
      assert.equal(saved.app, true);
      assert.equal(saved.url, sr.url);
      const a = await sr.waitAgent((x) => x.query.get('m') === MACHINE_ID, 20_000, 'the control socket');
      // The pairing link now points at the relay (it serves the PWA), the relay is the first route.
      const begun = await waitFor(async () => {
        const b = await local.ok('pair.begin', {});
        return b.link && b.link.startsWith(sr.http) ? b : null;
      }, 20_000, 'a link on the relay');
      assert.equal(begun.link, `${sr.http}/?m=${MACHINE_ID}#pair=${begun.code.replace('-', '')}`);
      assert.deepEqual(begun.routes[0], { kind: 'relay', url: sr.http });
      assert.ok(begun.routes.some((x) => x.kind === 'manual' && x.url === PUBLIC));
      // The rendezvous tag of the live code reaches the relay.
      const tag = pairTag(normalizeCode(begun.code));
      await waitFor(() => a.msgs.some((m) => m.t === 'pair' && Array.isArray(m.tags) && m.tags.includes(tag)), 15_000, 'the tag at the relay');
      // A phone through the relay pairs (the relay client's local leg marks it).
      const phone = await sr.openPhone(a, { ip: '203.0.113.77' });
      const answer = phone.request('pair.exchange', { code: begun.code, name: 'Relay Phone 26', kind: 'phone' }, 60_000);
      const pending = await local.waitEvent('pair.pending', (p) => p.name === 'Relay Phone 26', 15_000);
      assert.equal(pending.via, 'relay');
      assert.equal(pending.ip, '203.0.113.77');
      await local.ok('pair.approve', { req: pending.req, allow: true });
      const res = await answer;
      assert.equal(res.ok, true, JSON.stringify(res));
      assert.deepEqual(res.r.routes[0], { kind: 'relay', url: sr.http });
      assert.deepEqual(await phone.closed, { code: 1000, reason: 'paired' });
      // Off again: relay.json renamed .removed, the link falls back.
      assert.deepEqual(await local.ok('relay.set', { url: null }, 30_000), { url: null });
      assert.equal(fs.existsSync(path.join(stack.home, 'relay.json')), false);
      assert.ok(fs.existsSync(path.join(stack.home, 'relay.json.removed')));
      if (!tailscaleOn) {
        await waitFor(async () => (await local.ok('pair.begin', {})).link?.startsWith(PUBLIC), 20_000, 'the link back on publicUrl');
      }
      assert.ok(!stack.log.includes(sr.key), 'the relay key is never logged');
    } finally {
      await sr.close();
    }
  });
});

describe('26 pairing: timeouts and the clock (knobs)', { skip: SKIP }, () => {
  after(closeAll);

  test('nobody answers (knob 400 ms): E_DENIED "nobody answered …", 4403, pair.done expired', async (t) => {
    if (requireCap(t, 'knobs', `${FILE}::nobody answers (knob 400 ms): E_DENIED "nobody answered …", 4403, pair.done expired`)) return;
    const stack = await startStack({ knobs: ['--test-pair-approval-ms', '400'] });
    const local = await localPeer(stack);
    const x = await startExchange(stack, local, { name: 'Timeout 26' });
    assert.ok(x.pending.expires <= Date.now() + 1_000, 'the window is the knob');
    const res = await x.answer;
    assert.deepEqual({ ok: res.ok, code: res.code, e: res.e }, { ok: false, code: 'E_DENIED', e: E_DENIED_TIMEOUT });
    assert.deepEqual(await x.phone.closed, { code: 4403, reason: 'denied' });
    const line = await stack.nextLine((l) => l.t === 'pair.done' && l.req === x.pending.req, 'pair.done expired');
    assert.deepEqual({ ...line }, { t: 'pair.done', req: x.pending.req, result: 'expired' });
    assert.equal((await local.ok('devices.list', {})).devices.length, 0);
    await stack.close();
  });

  test('the test clock: codes expire after 10 minutes, waiting requests after 2; device.connected once per 10 minutes', { timeout: 120_000 }, async (t) => {
    if (requireCap(t, 'knobs', `${FILE}::the test clock: codes expire after 10 minutes, waiting requests after 2; device.connected once per 10 minutes`)) return;
    const stack = await startStack();
    const local = await localPeer(stack);
    // A waiting request: 2 minutes on the clock end it.
    const x = await startExchange(stack, local, { name: 'Clock 26' });
    stack.clock(121_000);
    const res = await x.answer;
    assert.deepEqual({ code: res.code, e: res.e }, { code: 'E_DENIED', e: E_DENIED_TIMEOUT });
    assert.equal((await stack.nextLine((l) => l.t === 'pair.done' && l.req === x.pending.req, 'expired')).result, 'expired');
    // A code: still good at 9 minutes, gone after 10.
    const { code, expiresAt } = await local.ok('pair.begin', {});
    stack.clock(9 * 60_000);
    const ok = await startExchange(stack, local, { code, name: 'Nine 26' });
    await local.ok('pair.approve', { req: ok.pending.req, allow: false });
    await ok.answer;
    const { code: code2 } = await local.ok('pair.begin', {});
    stack.clock(600_001);
    const late = await wsPeer(stack.port, { headers: viaRelay('203.0.113.120') });
    const r = await late.req('pair.exchange', { code: code2, name: 'Late 26' });
    assert.deepEqual({ code: r.code, e: r.e }, { code: 'E_PAIR', e: E_PAIR_WRONG });
    assert.ok(expiresAt > 0);

    // device.connected: once per device per 10 minutes (on the clock), never for this PC.
    const dev = await pairDevice(stack, local, { name: 'Clocked 26', headers: viaRelay('203.0.113.121') });
    const count = () => stack.lines.filter((l) => l.t === 'device.connected' && l.id === dev.deviceId).length;
    const connect = async () => {
      const p = await wsPeer(stack.port, { headers: viaRelay('203.0.113.121') });
      assert.equal((await p.req('auth', { token: dev.token, client: 'conformance' })).ok, true);
      return p;
    };
    await connect();
    await waitFor(() => count() === 1, 10_000, 'the first device.connected');
    await connect();
    stack.clock(9 * 60_000);
    const seen = await connect();
    await localPeer(stack);
    await delay(500);
    assert.equal(count(), 1);
    assert.ok(!seen.events.some((e) => e.ev === 'device.connected' || e.ev === 'devices.changed'), 'a device never gets these');
    stack.clock(61_000);
    await connect();
    await waitFor(() => count() === 2, 10_000, 'the second device.connected');
    assert.ok(!stack.lines.some((l) => l.t === 'device.connected' && l.id === 'local'));
    await stack.close();
  });
});
