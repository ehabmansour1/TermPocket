// The website's computers (web/js/machines.js, always-on step 2 package A), run in Node with a fake
// clock, fake storage and a fake location: the registry (filled from auth and pairing, listed only
// with a token, forget), the list order, health polling (60 s while visible, nothing while hidden,
// never two requests for one machine, 404 / not JSON / no `online` → no relay), the 30 s watch after
// a 4503, switchTo (sessionStorage + ?m= + reload) and Add a computer (the page is not re-pointed).
// Also pair.js refusing Upload/Get and computer codes, and conn.js parking on 4503 (other closes keep
// the backoff). No DOM, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const read = (rel) => fs.readFileSync(path.join(ROOT, rel), 'utf8');

function mapStorage() {
  const map = new Map();
  return {
    map,
    getItem: (k) => (map.has(k) ? map.get(k) : null),
    setItem: (k, v) => { map.set(k, String(v)); },
    removeItem: (k) => { map.delete(k); },
    clear: () => map.clear(),
  };
}
const local = mapStorage();
const session = mapStorage();
globalThis.localStorage = local;
const loc = {
  protocol: 'https:', host: 'pc.example.com', origin: 'https://pc.example.com', pathname: '/', search: '', hash: '',
  replaced: null,
  replace(href) { this.replaced = href; },
};
globalThis.location = loc;
globalThis.history = {
  state: null,
  replaceState(_state, _title, url) {
    const u = new URL(url, `${loc.origin}${loc.pathname}`);
    loc.pathname = u.pathname;
    loc.search = u.search;
    loc.hash = u.hash;
  },
};
const winListeners = {};
globalThis.window = { addEventListener(type, fn) { (winListeners[type] ||= []).push(fn); } };
globalThis.document = { visibilityState: 'visible', addEventListener() {} };

class FakeSocket {
  static OPEN = 1;
  static last = null;
  constructor(url) {
    this.url = url;
    this.readyState = 1;
    this.sent = [];
    FakeSocket.last = this;
  }
  send(data) { this.sent.push(JSON.parse(data)); }
  close() { this.readyState = 3; }
}
globalThis.WebSocket = FakeSocket;

const M = await import('../../web/js/machines.js');
const pair = await import('../../web/js/pair.js');
const { Conn } = await import('../../web/js/conn.js');

const PC = '01PCENGINE0000000000000000';
const MAC = '01MACENGINE000000000000000';
const LAPTOP = '01LAPTOP000000000000000000';
const OLD = '01OLDBOX000000000000000000';
const MASTER = 'k3J9xQ2mV7pL0aZsT8wE4rY6uI1oN5bC_dF-gH2jKlM';
const DEVICE = `d_${'0123456789ABCDEFGHJKMNPQRS'}.${'A'.repeat(43)}`;
const SYNC = 'ABCD-EFGH-JKMN-PQRS-TVWX-YZ01-2345'; // 28 code characters: an Upload/Get code
const COMPUTER = `7KQ2M-X9PDA-${SYNC}`; // 38: pairing code + sync code

const flush = () => new Promise((resolve) => { setImmediate(resolve); });

function fakeClock(start = new Date(2026, 11, 25, 12, 0, 0).getTime()) {
  let t = start;
  let seq = 0;
  const timers = new Map();
  return {
    now: () => t,
    setTimer: (fn, ms) => { const id = ++seq; timers.set(id, { fn, at: t + Math.max(0, ms) }); return id; },
    clearTimer: (id) => { timers.delete(id); },
    pending: () => timers.size,
    async advance(ms) {
      const end = t + ms;
      for (let guard = 0; guard < 1000; guard++) {
        let next = null;
        for (const [id, x] of timers) if (x.at <= end && (!next || x.at < next[1].at)) next = [id, x];
        if (!next) break;
        timers.delete(next[0]);
        t = Math.max(t, next[1].at);
        next[1].fn();
        await flush();
      }
      t = end;
      await flush();
    },
  };
}

/** fetchHealth from a table: id → answer, or a function of the call number (1, 2 …). */
function fakeHealth(table = {}) {
  const calls = [];
  const fn = (id) => {
    calls.push(id);
    const a = table[id];
    const n = calls.filter((x) => x === id).length;
    return Promise.resolve(typeof a === 'function' ? a(n) : a);
  };
  fn.calls = calls;
  fn.count = (id) => calls.filter((x) => x === id).length;
  return fn;
}

function setup({ cur = PC, tokens = [PC, MAC], health = {}, visible = true, openAdd = null } = {}) {
  local.clear();
  session.clear();
  loc.pathname = '/';
  loc.search = cur ? `?m=${cur}` : '';
  loc.hash = '';
  loc.replaced = null;
  pair.resetFallback();
  for (const id of tokens) local.setItem(`termpocket.token.${id}`, `tok-${id}`);
  const clock = fakeClock();
  const vis = { v: visible };
  const fetchHealth = typeof health === 'function' ? health : fakeHealth(health);
  const notes = [];
  const m = M.createMachines({
    storage: local,
    session,
    fetchHealth,
    now: clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    current: pair.currentMachine,
    visible: () => vis.v,
    location: loc,
    openAdd,
    notify: (text, opts) => notes.push({ text, opts }),
  });
  let changes = 0;
  m.onChange(() => { changes++; });
  return { m, clock, vis, fetchHealth, notes, changes: () => changes };
}

/* ---------------------------------------------------------------------- registry */

test('machines: the registry is filled from auth and pairing; a machine is listed only with a token', () => {
  const { m, changes } = setup({ tokens: [PC, MAC] });
  assert.deepEqual(m.list().map((x) => x.id), [PC], 'the current machine (it has a token) even before any auth');
  assert.equal(m.list()[0].name, 'Your PC');

  assert.equal(m.noteAuth({ machineId: PC, hostname: 'DESKTOP-PC', platform: 'win32', features: ['devices'] }), true);
  assert.equal(m.noteAuth({ machineId: MAC, hostname: 'MacBook' }), false, 'only the machine the page is on');
  assert.equal(m.notePairing({ machineId: MAC, name: 'MacBook' }), true);
  assert.equal(m.notePairing({ machineId: LAPTOP, name: 'Laptop' }), true, 'saved, but it has no token');
  assert.equal(m.notePairing({ machineId: 'bad id!', name: 'x' }), false);
  assert.ok(changes() >= 2);

  const reg = JSON.parse(local.getItem(M.REGISTRY_KEY));
  assert.equal(reg.v, 1);
  assert.deepEqual(Object.keys(reg.list).sort(), [LAPTOP, MAC, PC].sort());
  assert.equal(reg.list[PC].name, 'DESKTOP-PC');
  assert.equal(reg.list[PC].platform, 'win32');
  assert.equal(typeof reg.list[PC].lastSeen, 'number');
  assert.equal(reg.list[MAC].name, 'MacBook');

  const list = m.list();
  assert.deepEqual(list.map((x) => x.id), [PC, MAC], 'the laptop has no token: not listed');
  assert.deepEqual(list[0], { id: PC, name: 'DESKTOP-PC', platform: 'win32', online: true, lastSeen: list[0].lastSeen, since: list[0].since, current: true });
  assert.equal(list[1].online, null, 'not checked yet');
  assert.equal(list[1].current, false);
  assert.equal(m.current(), PC);
  assert.equal(m.has(MAC), true);
  assert.equal(m.has(LAPTOP), false);
  assert.equal(m.name(MAC), 'MacBook');
  m.dispose();
});

test('machines: the legacy token counts for the current machine only; a broken registry reads as empty', () => {
  const { m } = setup({ tokens: [] });
  local.setItem('termpocket.token', MASTER);
  assert.deepEqual(m.list().map((x) => x.id), [PC]);
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  assert.deepEqual(m.list().map((x) => x.id), [PC], 'the legacy token is not the Mac\'s');
  local.setItem(M.REGISTRY_KEY, '{not json');
  assert.deepEqual(M.readRegistry(local), { v: 1, list: {} });
  local.setItem(M.REGISTRY_KEY, JSON.stringify({ v: 1, list: { [MAC]: { id: LAPTOP, name: 'x' }, nope: { id: 'nope' } } }));
  assert.deepEqual(M.readRegistry(local), { v: 1, list: {} }, 'an entry must sit under its own valid id');
  m.dispose();
});

test('machines: forget removes the entry and the token (and the legacy token when it is the same)', () => {
  const { m, changes } = setup({ tokens: [PC, MAC] });
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  local.setItem('termpocket.token', `tok-${MAC}`);
  const before = changes();
  assert.equal(m.forget(MAC), true);
  assert.equal(local.getItem(`termpocket.token.${MAC}`), null);
  assert.equal(local.getItem('termpocket.token'), null, 'same value: removed too');
  assert.equal(JSON.parse(local.getItem(M.REGISTRY_KEY)).list[MAC], undefined);
  assert.ok(changes() > before);
  assert.deepEqual(m.list().map((x) => x.id), [PC]);
  assert.equal(local.getItem(`termpocket.token.${PC}`), `tok-${PC}`, 'other machines keep their tokens');
  assert.equal(m.forget(MAC), false, 'nothing left to forget');
  m.dispose();
});

test('machines: list order — the current machine, then online ones, then by name', async () => {
  const { m, clock } = setup({
    tokens: [PC, MAC, LAPTOP, OLD],
    health: { [MAC]: { online: false, lastSeen: 1 }, [LAPTOP]: { online: true, lastSeen: 2 }, [OLD]: null },
  });
  m.noteAuth({ machineId: PC, hostname: 'zz-desk' });
  m.notePairing({ machineId: MAC, name: 'Alpha Mac' });
  m.notePairing({ machineId: LAPTOP, name: 'Yoga' });
  m.notePairing({ machineId: OLD, name: 'beta box' });
  await clock.advance(0);
  const list = m.list();
  assert.deepEqual(list.map((x) => x.name), ['zz-desk', 'Yoga', 'Alpha Mac', 'beta box']);
  assert.deepEqual(list.map((x) => x.online), [true, true, false, null]);
  m.dispose();
});

/* ---------------------------------------------------------------------- health polling */

test('machines: every saved machine is asked every 60 s while visible; not the connected one; nothing while hidden', async () => {
  const fetchHealth = fakeHealth({ [MAC]: { online: true, lastSeen: 5 }, [LAPTOP]: { online: false, lastSeen: 7 }, [PC]: { online: true } });
  const { m, clock, vis } = setup({ tokens: [PC, MAC, LAPTOP], health: fetchHealth });
  m.noteAuth({ machineId: PC, hostname: 'DESKTOP-PC' });
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  m.notePairing({ machineId: LAPTOP, name: 'Laptop' });
  await clock.advance(0);
  assert.deepEqual(fetchHealth.calls.slice().sort(), [LAPTOP, MAC].sort(), 'at once, both other machines');
  assert.equal(m.health(MAC).online, true);
  assert.equal(m.health(LAPTOP).online, false);
  assert.equal(m.health(LAPTOP).lastSeen, 7);

  await clock.advance(M.POLL_MS - 1);
  assert.equal(fetchHealth.calls.length, 2);
  await clock.advance(1);
  assert.equal(fetchHealth.calls.length, 4, 'again after 60 s');
  assert.equal(fetchHealth.count(PC), 0, 'the connected machine is online: never asked');

  vis.v = false;
  m.visibilityChanged();
  assert.equal(clock.pending(), 0, 'hidden: no timer');
  await clock.advance(10 * M.POLL_MS);
  assert.equal(fetchHealth.calls.length, 4);

  vis.v = true;
  m.visibilityChanged();
  await flush();
  assert.equal(fetchHealth.calls.length, 6, 'visible again: asked at once');
  m.refresh();
  await flush();
  assert.equal(fetchHealth.calls.length, 6, 'refresh right after: not again (5 s gap)');
  await clock.advance(M.REFRESH_GAP_MS);
  m.refresh();
  await flush();
  assert.equal(fetchHealth.calls.length, 8);

  // The socket dropped: the page's machine is asked again.
  m.noteDown();
  await clock.advance(0);
  assert.equal(fetchHealth.count(PC), 1);
  m.dispose();
});

test('machines: never two requests for one machine at a time', async () => {
  let release;
  let open = 0;
  let maxOpen = 0;
  const calls = [];
  const fetchHealth = (id) => {
    calls.push(id);
    open++;
    maxOpen = Math.max(maxOpen, open);
    return new Promise((resolve) => { release = (v) => { open--; resolve(v); }; });
  };
  const { m, clock } = setup({ tokens: [PC, MAC], health: fetchHealth });
  m.noteAuth({ machineId: PC });
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  await clock.advance(0);
  assert.deepEqual(calls, [MAC]);
  m.refresh();
  m.visibilityChanged();
  await clock.advance(3 * M.POLL_MS);
  assert.deepEqual(calls, [MAC], 'still waiting for the first answer');
  release({ online: true, lastSeen: 1 });
  await flush();
  await clock.advance(0);
  assert.deepEqual(calls, [MAC, MAC], 'the next one only after the answer');
  assert.equal(maxOpen, 1);
  release(null);
  await flush();
  m.dispose();
});

test('machines: without a relay (404, not JSON, the door\'s {ok, version}) health stays null and asking stops', async () => {
  const res = (status, body, { json = true } = {}) => ({
    status, ok: status >= 200 && status < 300,
    json: async () => { if (!json) throw new SyntaxError('Unexpected token <'); return body; },
  });
  const urls = [];
  const fetchFrom = (answer) => async (url, opts) => { urls.push({ url, opts }); if (answer instanceof Error) throw answer; return answer; };
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(res(404, null)) })(MAC), M.NO_HEALTH);
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(res(200, null, { json: false })) })(MAC), M.NO_HEALTH);
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(res(200, { ok: true, version: '1.0.0' })) })(MAC), M.NO_HEALTH);
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(res(500, null)) })(MAC), null, 'another error: unknown for now');
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(new TypeError('Failed to fetch')) })(MAC), null);
  assert.deepEqual(await M.httpHealth({ fetchImpl: fetchFrom(res(200, { ok: true, online: false, lastSeen: 1766660000000, default: true, sync: 1 })) })(MAC),
    { online: false, lastSeen: 1766660000000 });
  assert.deepEqual(await M.httpHealth({ fetchImpl: fetchFrom(res(200, { ok: true, online: true, lastSeen: null })) })(MAC), { online: true, lastSeen: null });
  assert.equal(await M.httpHealth({ fetchImpl: fetchFrom(res(200, {})) })('bad id!'), null, 'a bad id is never asked');
  assert.equal(urls.at(-1).url, `/healthz?m=${MAC}`, 'same origin');
  assert.equal(urls.at(-1).opts.cache, 'no-store');

  const fetchHealth = fakeHealth({ [MAC]: M.NO_HEALTH, [LAPTOP]: M.NO_HEALTH });
  const { m, clock } = setup({ tokens: [PC, MAC, LAPTOP], health: fetchHealth });
  m.noteAuth({ machineId: PC });
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  m.notePairing({ machineId: LAPTOP, name: 'Laptop' });
  await clock.advance(0);
  assert.equal(fetchHealth.calls.length, 2);
  assert.equal(m.health(MAC), null);
  assert.deepEqual(m.list().map((x) => x.online), [true, null, null]);
  assert.equal(clock.pending(), 0, 'no relay: no more timers');
  await clock.advance(5 * M.POLL_MS);
  m.refresh();
  await flush();
  assert.equal(fetchHealth.calls.length, 2);
  m.dispose();
});

/* ---------------------------------------------------------------------- the 4503 watch */

test('machines: after a 4503 the page\'s machine is offline (seen now), asked every 30 s, and back → reconnect', async () => {
  const L = new Date(2026, 11, 25, 11, 40).getTime();
  const fetchHealth = fakeHealth({
    [PC]: (n) => (n < 3 ? { online: false, lastSeen: L } : { online: true, lastSeen: L + 1 }),
    [MAC]: { online: true, lastSeen: 1 },
  });
  const { m, clock, changes } = setup({ tokens: [PC, MAC], health: fetchHealth });
  m.notePairing({ machineId: MAC, name: 'MacBook' });
  const t0 = clock.now();
  let reconnects = 0;
  const before = changes();
  const stop = m.watchOffline(PC, () => { reconnects++; stop(); });
  assert.deepEqual(m.health(PC), { online: false, lastSeen: null, since: t0 }, 'offline as seen by this page, now');
  assert.ok(changes() > before);

  await clock.advance(0);
  assert.equal(fetchHealth.count(PC), 1);
  assert.deepEqual(m.health(PC), { online: false, lastSeen: L, since: t0 }, 'the relay\'s lastSeen; since stays the page time');
  await clock.advance(M.WATCH_MS - 1);
  assert.equal(fetchHealth.count(PC), 1);
  await clock.advance(1);
  assert.equal(fetchHealth.count(PC), 2, '30 s later');
  assert.equal(reconnects, 0);
  await clock.advance(M.WATCH_MS);
  assert.equal(fetchHealth.count(PC), 3);
  assert.equal(reconnects, 1, 'online again: reconnect');
  assert.equal(m.health(PC).online, true);
  assert.equal(m.health(PC).since, clock.now());
  assert.equal(fetchHealth.count(MAC), 2, 'the Mac kept its own 60 s');
  m.dispose();
});

test('machines: a watch whose answers cannot be read lets the socket try, at most every 30 s; stop() ends it', async () => {
  const fetchHealth = fakeHealth({ [PC]: null });
  const { m, clock } = setup({ tokens: [PC], health: fetchHealth });
  let tries = 0;
  const stop = m.watchOffline(PC, () => { tries++; });
  await clock.advance(0);
  assert.equal(tries, 1);
  await clock.advance(M.WATCH_MS - 1);
  assert.equal(tries, 1);
  await clock.advance(1);
  assert.equal(tries, 2);
  stop();
  await clock.advance(M.WATCH_MS);
  assert.equal(tries, 2, 'stopped');
  assert.equal(fetchHealth.count(PC), 2, 'back to the 60 s poll');
  await clock.advance(M.WATCH_MS);
  assert.equal(fetchHealth.count(PC), 3);
  m.dispose();
});

test('machines: a watch without a machine id (old PC) or without a relay only lets the socket try every 30 s', async () => {
  const fetchHealth = fakeHealth({});
  const { m, clock, vis } = setup({ cur: null, tokens: [], health: fetchHealth });
  let tries = 0;
  m.watchOffline(null, () => { tries++; });
  await clock.advance(M.WATCH_MS - 1);
  assert.equal(tries, 0, 'not at once: the socket just failed');
  await clock.advance(1);
  assert.equal(tries, 1);
  vis.v = false;
  m.visibilityChanged();
  await clock.advance(5 * M.WATCH_MS);
  assert.equal(tries, 1, 'hidden: nothing');
  vis.v = true;
  m.visibilityChanged();
  await clock.advance(0);
  assert.equal(tries, 2, 'visible again and the 30 s are over');
  assert.equal(fetchHealth.calls.length, 0);
  m.dispose();
});

/* ---------------------------------------------------------------------- switch, add */

test('machines: switchTo writes termpocket.switch, termpocket.machine and ?m=, then reloads', () => {
  const { m, clock } = setup({ tokens: [PC, MAC] });
  loc.search = `?m=${PC}&debug=1`;
  loc.hash = '#x';
  assert.equal(m.switchTo(MAC, { reason: 'offline', path: 'C:\\src\\app' }), true);
  assert.deepEqual(JSON.parse(session.getItem(M.SWITCH_KEY)), { to: MAC, from: PC, path: 'C:\\src\\app', reason: 'offline', at: clock.now() });
  assert.equal(local.getItem('termpocket.machine'), MAC);
  assert.equal(loc.replaced, `/?m=${MAC}&debug=1`);

  loc.replaced = null;
  session.clear();
  loc.search = `?m=${MAC}`;
  assert.equal(m.switchTo(PC, { reason: 'back', from: MAC, path: '/Users/me/src/app' }), true);
  assert.deepEqual(JSON.parse(session.getItem(M.SWITCH_KEY)), { to: PC, from: MAC, path: '/Users/me/src/app', reason: 'back', at: clock.now() });

  loc.replaced = null;
  session.clear();
  loc.search = `?m=${PC}`;
  assert.equal(m.switchTo(MAC, { reason: 'whatever' }), true);
  assert.deepEqual(JSON.parse(session.getItem(M.SWITCH_KEY)), { to: MAC, from: PC, path: null, reason: 'user', at: clock.now() });

  loc.replaced = null;
  session.clear();
  local.setItem('termpocket.machine', PC);
  assert.equal(m.switchTo(LAPTOP, { reason: 'user' }), false, 'no token for it');
  assert.equal(m.switchTo(PC, { reason: 'user' }), false, 'already there');
  assert.equal(m.switchTo('bad id!'), false);
  assert.equal(loc.replaced, null);
  assert.equal(session.getItem(M.SWITCH_KEY), null);
  assert.equal(local.getItem('termpocket.machine'), PC);
  m.dispose();
});

test('machines: Add a computer stores the token and the name but does not re-point the page', async () => {
  const openAdd = async () => {
    // What the pairing screen does in "add" mode after pair.exchange.
    assert.equal(pair.storePairing({ token: DEVICE, machineId: MAC }, { add: true }), true);
    return { machineId: MAC, name: 'MacBook' };
  };
  const { m, notes } = setup({ tokens: [PC], openAdd });
  local.setItem('termpocket.machine', PC);
  const r = await m.addComputer();
  assert.deepEqual(r, { machineId: MAC, name: 'MacBook' });
  assert.equal(local.getItem(`termpocket.token.${MAC}`), DEVICE);
  assert.equal(local.getItem('termpocket.machine'), PC, 'not re-pointed');
  assert.equal(loc.search, `?m=${PC}`, 'the address is unchanged');
  assert.equal(pair.currentMachine(), PC);
  assert.equal(pair.getToken(), `tok-${PC}`);
  assert.deepEqual(m.list().map((x) => x.id), [PC, MAC]);
  assert.equal(notes.length, 1);
  assert.equal(notes[0].text, 'Paired with MacBook.');
  assert.equal(notes[0].opts.action.label, 'Switch to it');
  notes[0].opts.action.onClick();
  assert.equal(loc.replaced, `/?m=${MAC}`);
  assert.equal(JSON.parse(session.getItem(M.SWITCH_KEY)).reason, 'user');
  m.dispose();

  // Cancelled: nothing.
  const s2 = setup({ tokens: [PC], openAdd: async () => null });
  assert.equal(await s2.m.addComputer(), null);
  assert.equal(s2.notes.length, 0);
  s2.m.dispose();

  // storePairing add mode needs the machine id and never touches the page's machine.
  local.clear();
  assert.equal(pair.storePairing({ token: DEVICE }, { add: true }), false);
  assert.equal(local.map.size, 0);
  assert.equal(pair.storePairing({ token: DEVICE, machineId: LAPTOP }), true, 'the normal pairing still re-points');
  assert.equal(local.getItem('termpocket.machine'), LAPTOP);
  assert.equal(loc.search, `?m=${LAPTOP}`);
});

/* ---------------------------------------------------------------------- texts */

test('machines: texts', () => {
  const now = new Date(2026, 11, 25, 15, 0).getTime(); // a Friday
  const t1240 = new Date(2026, 11, 25, 12, 40).getTime();
  assert.equal(M.sinceText(t1240, now), '12:40');
  assert.equal(M.sinceText(new Date(2026, 11, 21, 9, 5).getTime(), now), 'Mon 09:05');
  assert.equal(M.sinceText(new Date(2026, 11, 3, 8, 0).getTime(), now), 'Dec 3');
  assert.equal(M.sinceText(null, now), '');
  assert.equal(M.offlineBarText('DESKTOP-PC', t1240, now), 'DESKTOP-PC is offline (since 12:40).');
  assert.equal(M.offlineBarText('DESKTOP-PC', null, now), 'DESKTOP-PC is offline.');
  assert.equal(M.offlineBarText('', null, now), 'Your PC is offline.');
  assert.equal(M.machineStatusText({ online: true }, now), 'Online');
  assert.equal(M.machineStatusText({ online: false, lastSeen: t1240 }, now), 'Offline since 12:40');
  assert.equal(M.machineStatusText({ online: false, lastSeen: null }, now), 'Offline');
  assert.equal(M.machineStatusText({ online: null }, now), 'Status unknown');
  assert.equal(M.machineStatusText({ current: true, online: true }, now), 'In use · Online');
  assert.equal(M.machineStatusText({ current: true, online: null }, now), 'In use');
  assert.deepEqual(M.parseHealth({ ok: true, online: true, lastSeen: 'x' }), { online: true, lastSeen: null });
  assert.equal(M.parseHealth([]), M.NO_HEALTH);
});

/* ---------------------------------------------------------------------- pair.js: codes are not tokens */

test('pair: Upload/Get codes (28) and computer codes (38) are refused, never taken as a token', () => {
  const here = 'https://pc.example.com';
  const refused = { type: 'refused', text: 'This is an Upload/Get code. Use it on a computer, not here.' };
  assert.equal(pair.SYNC_CODE_REFUSED, refused.text);
  assert.deepEqual(pair.classifyPairInput(SYNC, here), refused);
  assert.deepEqual(pair.classifyPairInput(SYNC.replace(/-/g, ''), here), refused);
  assert.deepEqual(pair.classifyPairInput(SYNC.toLowerCase(), here), refused);
  assert.deepEqual(pair.classifyPairInput(SYNC.replace(/-/g, ' '), here), refused);
  assert.deepEqual(pair.classifyPairInput(COMPUTER, here), refused);
  assert.deepEqual(pair.classifyPairInput(COMPUTER.replace(/-/g, ''), here), refused);
  assert.deepEqual(pair.classifyPairInput(SYNC.slice(0, -1), here), refused, 'a typo in a shown code is still not a token');
  assert.deepEqual(pair.classifyPairInput(`https://pc.example.com/#token=${SYNC}`, here), refused);
  // Unchanged: pairing codes, device tokens and master tokens.
  assert.deepEqual(pair.classifyPairInput('7KQ2M-X9PDA', here), { type: 'code', code: '7KQ2MX9PDA' });
  assert.deepEqual(pair.classifyPairInput(DEVICE, here), { type: 'token', token: DEVICE });
  assert.deepEqual(pair.classifyPairInput(MASTER, here), { type: 'token', token: MASTER });
  assert.equal(pair.isSyncCodeLike(MASTER), false);
  assert.equal(pair.isSyncCodeLike('7KQ2M-X9PDA'), false);
  // A master token with 5 "-" and no "_" or "u" splits into 38 code characters: still a token.
  const MASTER5 = 'k3J9xQ2mV7-pL0aZsT8wE-4rY6iI1oN5-bCdF-gH-Kp';
  assert.equal(pair.isSyncCodeLike(MASTER5), false);
  assert.deepEqual(pair.classifyPairInput(MASTER5, here), { type: 'token', token: MASTER5 });

  // A #token= link carrying a code is not stored either.
  local.clear();
  loc.search = '';
  loc.hash = `#token=${encodeURIComponent(SYNC)}`;
  assert.equal(pair.captureFromHash(), null);
  assert.equal(local.map.size, 0);
  assert.equal(loc.hash, '', 'stripped from the address');
});

/* ---------------------------------------------------------------------- conn.js: 4503 */

function newConn(opts = {}) {
  const c = new Conn({ getToken: () => 'tok', url: `wss://pc.example.com/ws?m=${PC}`, ...opts });
  clearInterval(c._livenessTimer);
  return c;
}

test('conn: a 4503 with the onOffline hook parks the connection (no retry loop) until reconnect', () => {
  const ctls = [];
  let stops = 0;
  const c = newConn({ onOffline: (ctl) => { ctls.push(ctl); return () => { stops++; }; } });
  const statuses = [];
  c.on('status', (s, d) => statuses.push([s, d]));
  try {
    c.start();
    const s1 = FakeSocket.last;
    s1.onclose({ code: 4503, reason: 'PC offline' });
    assert.equal(c.parked, true);
    assert.equal(c.status, 'offline');
    assert.equal(c.detail, 'PC offline');
    assert.equal(c.retryAt, 0);
    assert.equal(c._retryTimer, null, 'no retry timer');
    assert.equal(ctls.length, 1);
    assert.equal(ctls[0].code, 4503);
    assert.equal(ctls[0].reason, 'PC offline');
    assert.deepEqual(statuses.at(-1), ['offline', 'PC offline']);

    ctls[0].reconnect(); // the PC is back
    assert.notEqual(FakeSocket.last, s1, 'a new socket at once');
    assert.equal(c.parked, false);
    assert.equal(stops, 1, 'the watch is stopped');
    assert.equal(c.status, 'connecting');

    // Another close code keeps the backoff.
    FakeSocket.last.onclose({ code: 1006, reason: '' });
    assert.equal(c.parked, false);
    assert.ok(c.retryAt > Date.now(), 'a retry is scheduled');
    assert.equal(ctls.length, 1, 'the hook is not asked');
    c.reconnectNow();
    FakeSocket.last.onclose({ code: 4503, reason: 'unknown PC' });
    assert.equal(c.parked, true);
    assert.equal(c.detail, 'unknown PC');
    c.stop();
    assert.equal(c.parked, false);
    assert.equal(stops, 2, 'stop() ends the watch too');
    assert.equal(c.status, 'idle');
  } finally {
    c.stop();
  }
});

test('conn: without the hook (the desktop app) a 4503 is retried with the backoff; 4401 is unchanged', () => {
  const c = newConn();
  try {
    c.start();
    FakeSocket.last.onclose({ code: 4503, reason: 'PC offline' });
    assert.equal(c.parked, false);
    assert.equal(c.status, 'offline');
    assert.ok(c.retryAt > Date.now());
  } finally {
    c.stop();
  }
  let asked = 0;
  const d = newConn({ onOffline: () => { asked++; } });
  const got = [];
  d.on('unauthorized', (p) => got.push(p));
  try {
    d.start();
    FakeSocket.last.onclose({ code: 4401, reason: 'revoked' });
    assert.deepEqual(got, [{ reason: 'revoked' }]);
    assert.equal(d.status, 'unauthorized');
    assert.equal(asked, 0);
    assert.equal(d.parked, false);
  } finally {
    d.stop();
  }
  // A hook that throws: the backoff runs as before.
  const e = newConn({ onOffline: () => { throw new Error('boom'); } });
  const err = console.error;
  console.error = () => {};
  try {
    e.start();
    FakeSocket.last.onclose({ code: 4503, reason: 'PC offline' });
    assert.equal(e.parked, false);
    assert.ok(e.retryAt > Date.now());
  } finally {
    console.error = err;
    e.stop();
  }
});

test('pair: another tab moving to another computer does not move this page (its token stays its own)', () => {
  local.clear();
  loc.search = '';
  local.setItem('termpocket.machine', PC);
  local.setItem(`termpocket.token.${PC}`, `tok-${PC}`);
  local.setItem(`termpocket.token.${MAC}`, `tok-${MAC}`);
  assert.equal(pair.currentMachine(), PC);
  // Another tab: Computers › the Mac (switchTo writes termpocket.machine, then reloads there).
  local.setItem('termpocket.machine', MAC);
  for (const fn of winListeners.storage || []) fn({ key: 'termpocket.machine', oldValue: PC, newValue: MAC, storageArea: local });
  assert.equal(pair.currentMachine(), PC, 'this page stays on its computer');
  assert.equal(pair.getToken(), `tok-${PC}`);
  pair.forgetToken(); // the PC refused the token
  assert.equal(local.getItem(`termpocket.token.${MAC}`), `tok-${MAC}`, 'the other computer\'s token is kept');
  // A pairing made in this page follows the stored machine again.
  assert.equal(pair.storePairing({ token: DEVICE, machineId: LAPTOP }), true);
  loc.search = '';
  assert.equal(pair.currentMachine(), LAPTOP);
  local.clear();
});

/* ---------------------------------------------------------------------- wiring */

test('machines: app.js, sw.js and the README know the new module', () => {
  const app = read('web/app.js');
  assert.match(app, /app\.machines = machines;/);
  assert.match(app, /conn\.onOffline = \(\) => machines\.watchOffline\(currentMachine\(\), \(\) => conn\.reconnectNow\(\)\);/);
  assert.match(app, /machines\.noteAuth\(info\)/);
  assert.match(app, /app\.codeFolder\(from, other\.id\)/);
  assert.ok(app.indexOf('app.machines = machines;') < app.indexOf('for (const t of TABS)'), 'set before the tabs start');
  const sw = read('web/sw.js');
  assert.match(sw, /const VERSION = 'v23';/);
  for (const f of ['js/machines.js', 'js/wb/sync.js', 'js/routes.js']) assert.ok(sw.includes(`'${f}'`), `sw.js CORE: ${f}`);
  assert.match(read('web/README.md'), /js\/machines\.js/);
  assert.match(read('web/js/pair.js'), /from '\.\/wb\/sync\.js'/);
});
