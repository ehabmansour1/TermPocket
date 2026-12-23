// The phone app's token storage per PC (web/js/pair.js), in Node with localStorage / location /
// history stand-ins: adopting the PC's machine id (only from an M3 PC, copying the old token),
// forgetting tokens, the one-shot 4503 fallback to /ws without m, #token= / #pair= links and what the
// pairing screen accepts. No DOM, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

const store = new Map();
globalThis.localStorage = {
  getItem: (k) => (store.has(k) ? store.get(k) : null),
  setItem: (k, v) => { store.set(k, String(v)); },
  removeItem: (k) => { store.delete(k); },
};
const loc = { protocol: 'https:', host: 'pc.example.com', origin: 'https://pc.example.com', pathname: '/', search: '', hash: '' };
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
globalThis.window = { addEventListener() {} };
globalThis.document = { addEventListener() {}, visibilityState: 'visible' };

const pair = await import('../../web/js/pair.js');

const A = '01JFQ8ZB7N6V2W3X4Y5Z6A7B8C';
const B = '01JFQ8ZB7N6V2W3X4Y5Z6A7B8D';
const MASTER = 'k3J9xQ2mV7pL0aZsT8wE4rY6uI1oN5bC_dF-gH2jKlM';
const DEVICE = `d_${'0123456789ABCDEFGHJKMNPQRS'}.${'A'.repeat(43)}`;

function reset({ search = '', hash = '' } = {}) {
  store.clear();
  loc.pathname = '/';
  loc.search = search;
  loc.hash = hash;
  pair.resetFallback();
}

test('pair-tokens: without a known PC the legacy token is used on /ws', () => {
  reset();
  store.set('termpocket.token', MASTER);
  assert.equal(pair.currentMachine(), null);
  assert.equal(pair.getToken(), MASTER);
  assert.equal(pair.phoneSocketUrl(), 'wss://pc.example.com/ws');
});

test('pair-tokens: rememberMachine copies the legacy token, keeps it, and puts ?m= into the address', () => {
  reset();
  store.set('termpocket.token', MASTER);
  assert.equal(pair.maybeRememberMachine({ machineId: A, features: ['pty', 'fs', 'devices'] }), true);
  assert.equal(store.get(`termpocket.token.${A}`), MASTER);
  assert.equal(store.get('termpocket.token'), MASTER, 'the legacy key stays (copy, never move)');
  assert.equal(store.get('termpocket.machine'), A);
  assert.equal(loc.search, `?m=${A}`);
  assert.equal(loc.hash, '');
  assert.equal(pair.currentMachine(), A);
  assert.equal(pair.getToken(), MASTER);
  assert.equal(pair.phoneSocketUrl(), `wss://pc.example.com/ws?m=${A}`);
  // Known already: nothing more is adopted.
  assert.equal(pair.maybeRememberMachine({ machineId: B, features: ['devices'] }), false);
  assert.equal(pair.currentMachine(), A);
});

test('pair-tokens: no adoption when the PC lacks the devices feature (an M1/M2 engine in the legacy slot)', () => {
  reset();
  store.set('termpocket.token', MASTER);
  assert.equal(pair.maybeRememberMachine({ machineId: A, features: ['pty', 'fs', 'workspace'] }), false);
  assert.equal(pair.maybeRememberMachine({ machineId: A }), false);
  assert.equal(pair.maybeRememberMachine({ features: ['devices'] }), false, 'no machine id');
  assert.equal(pair.maybeRememberMachine({ machineId: 'bad id!', features: ['devices'] }), false);
  assert.equal(pair.maybeRememberMachine(null), false);
  assert.equal(store.has(`termpocket.token.${A}`), false);
  assert.equal(store.has('termpocket.machine'), false);
  assert.equal(loc.search, '');
  assert.equal(pair.phoneSocketUrl(), 'wss://pc.example.com/ws');
});

test('pair-tokens: a known PC never gets the legacy token it was not learned for', () => {
  reset({ search: `?m=${B}` });
  store.set('termpocket.token', MASTER);
  store.set(`termpocket.token.${A}`, MASTER);
  store.set('termpocket.machine', A);
  assert.equal(pair.currentMachine(), B, '?m= in the address wins over the stored machine');
  assert.equal(pair.getToken(), null);
  reset();
  store.set('termpocket.token', MASTER);
  store.set('termpocket.machine', A);
  assert.equal(pair.currentMachine(), A, 'the stored machine');
  assert.equal(pair.getToken(), null);
  store.set(`termpocket.token.${A}`, DEVICE);
  assert.equal(pair.getToken(), DEVICE);
  reset({ search: '?m=bad!' });
  store.set('termpocket.token', MASTER);
  assert.equal(pair.currentMachine(), null, 'an invalid ?m= is ignored');
  assert.equal(pair.getToken(), MASTER);
});

test('pair-tokens: forgetToken(m) clears both keys only when they are equal', () => {
  reset();
  store.set('termpocket.token', MASTER);
  store.set(`termpocket.token.${A}`, MASTER);
  pair.forgetToken(A);
  assert.equal(store.has(`termpocket.token.${A}`), false);
  assert.equal(store.has('termpocket.token'), false, 'the copied master token goes too');

  reset();
  store.set('termpocket.token', MASTER);
  store.set(`termpocket.token.${A}`, DEVICE);
  pair.forgetToken(A);
  assert.equal(store.has(`termpocket.token.${A}`), false);
  assert.equal(store.get('termpocket.token'), MASTER, 'a different legacy token stays');

  reset();
  store.set('termpocket.token', MASTER);
  store.set(`termpocket.token.${A}`, DEVICE);
  pair.forgetToken(null);
  assert.equal(store.has('termpocket.token'), false, 'no PC known: the legacy token was the one in use');
  assert.equal(store.get(`termpocket.token.${A}`), DEVICE);
});

test('pair-tokens: forgetDevice (Menu › Forget this device) removes this PC\'s token and the legacy token', () => {
  reset();
  store.set('termpocket.token', MASTER);
  store.set(`termpocket.token.${A}`, DEVICE);
  store.set(`termpocket.token.${B}`, DEVICE);
  pair.forgetDevice(A);
  assert.equal(store.has(`termpocket.token.${A}`), false);
  assert.equal(store.has('termpocket.token'), false, 'no master token left behind on a forgotten device');
  assert.equal(store.get(`termpocket.token.${B}`), DEVICE, 'another PC\'s pairing is not touched');
});

test('pair-tokens: the 4503 fallback — a master token yes, once only', () => {
  reset({ search: `?m=${A}` });
  store.set(`termpocket.token.${A}`, MASTER);
  assert.equal(pair.phoneSocketUrl(), `wss://pc.example.com/ws?m=${A}`);
  assert.equal(pair.fallbackWithoutMachine({ code: 1006, reason: '' }), false, 'only 4503');
  assert.equal(pair.fallbackWithoutMachine({ code: 4401, reason: 'bad token' }), false);
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'PC offline' }), true);
  assert.equal(pair.usingFallback(), true);
  assert.equal(pair.phoneSocketUrl(), 'wss://pc.example.com/ws', 'the fallback socket has no m');
  assert.equal(pair.getToken(), MASTER, 'same token');
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'PC offline' }), false, 'once per page load');
  // A bad token there (or another PC): back to ?m=, never tried again.
  pair.endFallback();
  assert.equal(pair.usingFallback(), false);
  assert.equal(pair.phoneSocketUrl(), `wss://pc.example.com/ws?m=${A}`);
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'unknown PC' }), false);
});

test('pair-tokens: the 4503 fallback — never for a device token or without a known PC', () => {
  reset({ search: `?m=${A}` });
  store.set(`termpocket.token.${A}`, DEVICE);
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'PC offline' }), false);
  assert.equal(pair.usingFallback(), false);
  reset();
  store.set('termpocket.token', MASTER);
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'PC offline' }), false, 'already on /ws');
  reset({ search: `?m=${A}` });
  assert.equal(pair.fallbackWithoutMachine({ code: 4503, reason: 'PC offline' }), false, 'no token');
});

test('pair-tokens: storePairing keeps the device token per PC and ends a fallback', () => {
  reset({ search: `?m=${A}` });
  store.set(`termpocket.token.${A}`, MASTER);
  assert.equal(pair.fallbackWithoutMachine({ code: 4503 }), true);
  pair.storePairing({ token: DEVICE, machineId: B });
  assert.equal(store.get(`termpocket.token.${B}`), DEVICE);
  assert.equal(store.get('termpocket.machine'), B);
  assert.equal(loc.search, `?m=${B}`);
  assert.equal(pair.usingFallback(), false);
  assert.equal(pair.getToken(), DEVICE);
  assert.equal(store.get(`termpocket.token.${A}`), MASTER, 'other PCs keep their tokens');
});

test('pair-tokens: captureFromHash — #token= for the PC in the address or as legacy; #pair=', () => {
  reset({ hash: `#token=${MASTER}` });
  store.set('termpocket.machine', A);
  assert.deepEqual(pair.captureFromHash(), { token: MASTER });
  assert.equal(store.get('termpocket.token'), MASTER);
  assert.equal(store.has('termpocket.machine'), false, 'an old-style link: the PC is learned again');
  assert.equal(loc.hash, '', 'the hash is stripped');

  reset({ search: `?m=${A}`, hash: `#token=${MASTER}` });
  assert.deepEqual(pair.captureFromHash(), { token: MASTER });
  assert.equal(store.get(`termpocket.token.${A}`), MASTER);
  assert.equal(store.has('termpocket.token'), false);
  assert.equal(loc.search, `?m=${A}`, 'the query stays');

  reset({ search: `?m=${A}`, hash: '#pair=7kq2m-x9pda' });
  assert.deepEqual(pair.captureFromHash(), { pair: '7KQ2MX9PDA', machineId: A });
  assert.equal(loc.hash, '');
  assert.equal(store.size, 0, 'nothing stored before the exchange');

  reset({ hash: '#pair=nonsense' });
  assert.deepEqual(pair.captureFromHash(), { pair: null });
  reset({ hash: '#other' });
  assert.equal(pair.captureFromHash(), null);
  assert.equal(loc.hash, '#other', 'other hashes are left alone');
});

test('pair-tokens: what the pairing screen accepts', () => {
  reset();
  const here = 'https://pc.example.com';
  assert.deepEqual(pair.classifyPairInput('7KQ2M-X9PDA', here), { type: 'code', code: '7KQ2MX9PDA' });
  assert.deepEqual(pair.classifyPairInput(' 7kq2m x9pda ', here), { type: 'code', code: '7KQ2MX9PDA' });
  assert.deepEqual(pair.classifyPairInput(`https://pc.example.com/?m=${A}#pair=7KQ2M-X9PDA`, here), { type: 'link', code: '7KQ2MX9PDA', machineId: A });
  assert.deepEqual(pair.classifyPairInput('https://pc.example.com/#pair=7KQ2M-X9PDA', here), { type: 'link', code: '7KQ2MX9PDA' });
  assert.deepEqual(pair.classifyPairInput(`https://other.example.com/?m=${A}#pair=7KQ2M-X9PDA`, here),
    { type: 'navigate', href: `https://other.example.com/?m=${A}#pair=7KQ2M-X9PDA` });
  assert.deepEqual(pair.classifyPairInput(`https://pc.example.com/#token=${MASTER}`, here), { type: 'token', token: MASTER });
  assert.deepEqual(pair.classifyPairInput(MASTER, here), { type: 'token', token: MASTER });
  assert.deepEqual(pair.classifyPairInput(DEVICE, here), { type: 'token', token: DEVICE });
  assert.equal(pair.classifyPairInput('7KQ2M-X9PD', here), null, 'a mistyped code is not a token');
  assert.equal(pair.classifyPairInput('desktop-pc.tailnet.ts.net', here), null, 'a host name is not a token');
  assert.equal(pair.classifyPairInput('https://pc.example.com/', here), null, 'a link without a code');
  assert.equal(pair.classifyPairInput('', here), null);
});

test('pair-tokens: pairErrorText', () => {
  assert.match(pair.pairErrorText({ code: 'E_PAIR', message: 'the pairing code is wrong or has expired' }), /wrong or has expired.*Pair a device/);
  assert.match(pair.pairErrorText({ code: 'E_PAIR', message: 'this pairing code was already used: if this was not you, press Deny on the PC' }), /^This pairing code was already used/);
  assert.equal(pair.pairErrorText({ code: 'E_DENIED', message: 'the PC did not allow this device' }), 'The PC did not allow this device.');
  assert.match(pair.pairErrorText({ code: 'E_UNKNOWNCODE', message: 'x' }), /No PC/);
  assert.match(pair.pairErrorText({ code: 'E_OLDPC', message: 'x' }), /older TermPocket/);
  assert.equal(pair.pairErrorText({ code: 'E_CANCELLED', message: 'x' }), '');
});
