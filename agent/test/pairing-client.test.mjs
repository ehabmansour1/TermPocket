// The pairing client shared by the phone app and the desktop app (web/js/pairing-client.js), in Node:
// code normalisation, the relay's pair tag (crypto.subtle and the pure-JS SHA-256 fallback against
// Node's own sha256), pairing links, socket URLs, and exchangeCode against stand-in `ws` servers on
// 127.0.0.1 (port 0). Node's global WebSocket is the client. Nothing touches the user's install.
import test from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import { WebSocketServer } from 'ws';

import {
  CODE_ALPHABET, normalizeCode, formatCode, pairTag, sha256HexJs, parsePairLink, pairSocketUrl,
  exchangeCode, PairError,
} from '../../web/js/pairing-client.js';

const MACHINE = '01JFQ8ZB7N6V2W3X4Y5Z6A7B8C';
const TOKEN = `d_${'0123456789ABCDEFGHJKMNPQRS'}.${'A'.repeat(43)}`;
const nodeTag = (code) => crypto.createHash('sha256').update(`termpocket-pair\n${code}`).digest('hex').slice(0, 32);

function randomCode() {
  let s = '';
  for (let i = 0; i < 10; i++) s += CODE_ALPHABET[crypto.randomInt(32)];
  return s;
}

test('pairing-client: normalizeCode', () => {
  assert.equal(normalizeCode('7KQ2M-X9PDA'), '7KQ2MX9PDA');
  assert.equal(normalizeCode(' 7kq2m x9pda '), '7KQ2MX9PDA');
  assert.equal(normalizeCode('7KQ2M--X9PDA'), '7KQ2MX9PDA');
  assert.equal(normalizeCode('oOiIlL0123'), '0011110123', 'O→0, I/L→1');
  assert.equal(normalizeCode('7KQ2M-X9PD'), null, 'too short');
  assert.equal(normalizeCode('7KQ2M-X9PDAB'), null, 'too long');
  assert.equal(normalizeCode('7KQ2M-X9PDU'), null, 'U is not in the alphabet');
  assert.equal(normalizeCode('7KQ2M.X9PDA'), null);
  assert.equal(normalizeCode(''), null);
  assert.equal(normalizeCode(null), null);
  assert.equal(normalizeCode({}), null);
  assert.equal(formatCode('7kq2mx9pda'), '7KQ2M-X9PDA');
  assert.equal(formatCode('nope'), 'nope');
  assert.equal(CODE_ALPHABET.length, 32);
});

test('pairing-client: the shared code vectors (agent/test/vectors/pairing-codes.json)', async () => {
  const V = JSON.parse(fs.readFileSync(new URL('./vectors/pairing-codes.json', import.meta.url), 'utf8')).cases;
  assert.equal(V.alphabet[0].alphabet, CODE_ALPHABET);
  for (const c of V.normalize) {
    if (c.agentOnly) continue; // the 64-character input cap is the agent's (a typed field never gets there)
    assert.equal(normalizeCode(c.in), c.out, `normalizeCode(${JSON.stringify(c.in)}) ${c.why ?? ''}`);
  }
  for (const c of V.format) assert.equal(formatCode(c.in), c.out);
  for (const c of V.tags) {
    assert.equal(await pairTag(c.code), c.tag, `pairTag(${c.code})`);
    assert.equal(await pairTag(c.code, { subtle: null }), c.tag, `pairTag(${c.code}) without crypto.subtle`);
  }
});

test('pairing-client: sha256HexJs equals Node\'s sha256', () => {
  for (const text of ['', 'abc', 'a'.repeat(55), 'a'.repeat(56), 'a'.repeat(64), 'x'.repeat(1000), 'pair ü €']) {
    assert.equal(sha256HexJs(text), crypto.createHash('sha256').update(text, 'utf8').digest('hex'), JSON.stringify(text.slice(0, 10)));
  }
});

test('pairing-client: pairTag equals Node\'s sha256 for 20 random codes, with and without crypto.subtle', async () => {
  assert.ok(globalThis.crypto && globalThis.crypto.subtle, 'Node has crypto.subtle');
  for (let i = 0; i < 20; i++) {
    const code = randomCode();
    const expected = nodeTag(code);
    assert.equal(await pairTag(code), expected);
    assert.equal(await pairTag(code, { subtle: null }), expected, 'pure-JS fallback');
    assert.equal(await pairTag(formatCode(code).toLowerCase(), { subtle: null }), expected, 'normalised first');
  }
  // A crypto.subtle that fails falls back to the JS implementation.
  const broken = { digest: async () => { throw new Error('not allowed'); } };
  assert.equal(await pairTag('7KQ2MX9PDA', { subtle: broken }), nodeTag('7KQ2MX9PDA'));
  await assert.rejects(pairTag('nope'), (err) => err instanceof PairError && err.code === 'E_BADPARAM');
});

test('pairing-client: parsePairLink', () => {
  assert.deepEqual(parsePairLink(`https://pc.example.com/?m=${MACHINE}#pair=7KQ2M-X9PDA`),
    { origin: 'https://pc.example.com', machineId: MACHINE, code: '7KQ2MX9PDA' });
  assert.deepEqual(parsePairLink(`wss://pc.example.com/ws?m=${MACHINE}`), { origin: 'https://pc.example.com', machineId: MACHINE });
  assert.deepEqual(parsePairLink('ws://192.168.1.20:8765/ws'), { origin: 'http://192.168.1.20:8765' });
  assert.deepEqual(parsePairLink('pc.example.com'), { origin: 'https://pc.example.com' });
  assert.deepEqual(parsePairLink('https://pc.example.com'), { origin: 'https://pc.example.com' });
  assert.deepEqual(parsePairLink('https://pc.example.com:8443/some/path'), { origin: 'https://pc.example.com:8443' });
  assert.deepEqual(parsePairLink('desktop-pc.tailnet.ts.net'), { origin: 'https://desktop-pc.tailnet.ts.net' });
  assert.deepEqual(parsePairLink('localhost:8765'), { origin: 'http://localhost:8765' });
  assert.deepEqual(parsePairLink('100.64.0.1:8765'), { origin: 'http://100.64.0.1:8765' });
  assert.deepEqual(parsePairLink('desktop-pc:8765'), { origin: 'http://desktop-pc:8765' }, 'one-label LAN name');
  assert.deepEqual(parsePairLink('https://pc.example.com/?m=bad!#pair=7KQ2M-X9PDA'), { origin: 'https://pc.example.com', code: '7KQ2MX9PDA' });
  assert.deepEqual(parsePairLink('https://pc.example.com/#pair=WRONG'), { origin: 'https://pc.example.com' });
  assert.equal(parsePairLink(''), null);
  assert.equal(parsePairLink('two words'), null);
  assert.equal(parsePairLink('ftp://pc.example.com'), null);
  assert.equal(parsePairLink('https://user:pw@pc.example.com'), null);
  assert.equal(parsePairLink(null), null);
});

test('pairing-client: pairSocketUrl', async () => {
  assert.equal(await pairSocketUrl('https://pc.example.com', { machineId: MACHINE, code: '7KQ2M-X9PDA' }), `wss://pc.example.com/ws?m=${MACHINE}`);
  assert.equal(await pairSocketUrl('https://pc.example.com', { code: '7KQ2M-X9PDA' }), `wss://pc.example.com/ws?pair=${nodeTag('7KQ2MX9PDA')}`);
  assert.equal(await pairSocketUrl('http://127.0.0.1:8765', { code: '7KQ2MX9PDA' }), `ws://127.0.0.1:8765/ws?pair=${nodeTag('7KQ2MX9PDA')}`);
  assert.equal(await pairSocketUrl('pc.example.com', {}), 'wss://pc.example.com/ws');
  assert.equal(await pairSocketUrl('wss://pc.example.com/ws?m=x', { machineId: 'bad!' }), 'wss://pc.example.com/ws');
  await assert.rejects(pairSocketUrl('not an address', {}), (err) => err instanceof PairError && err.code === 'E_NOROUTE');
});

/* ------------------------------------------------------------------ exchangeCode */

/** A stand-in /ws server: `onFirst(ws, msg, req)` handles the first frame. */
async function standIn(onFirst) {
  const wss = new WebSocketServer({ host: '127.0.0.1', port: 0 });
  await new Promise((resolve) => { wss.once('listening', resolve); });
  const seen = [];
  wss.on('connection', (ws, req) => {
    ws.once('message', (data) => {
      const msg = JSON.parse(String(data));
      seen.push({ msg, url: req.url });
      onFirst(ws, msg, req);
    });
  });
  const { port } = wss.address();
  return {
    url: `ws://127.0.0.1:${port}/ws`,
    seen,
    close: () => new Promise((resolve) => {
      for (const c of wss.clients) c.terminate();
      wss.close(() => resolve());
    }),
  };
}

const RESULT = {
  deviceId: TOKEN.split('.')[0], token: TOKEN, machineId: MACHINE, name: 'DESKTOP-PC', scope: 'full',
  routes: [{ kind: 'relay', url: 'https://pc.example.com' }, { kind: 'bogus', url: 'x' }, { kind: 'tailscale', url: 'https://desktop-pc.tailnet.ts.net' }],
};

test('pairing-client: exchangeCode — waiting, then the result', async () => {
  const srv = await standIn((ws, msg) => {
    ws.send(JSON.stringify({ t: 'evt', ev: 'pair.waiting', p: { pc: 'DESKTOP-PC', expires: 1766400120000 } }));
    setTimeout(() => {
      ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: RESULT }));
      ws.close(1000, 'paired');
    }, 30);
  });
  try {
    const waits = [];
    const r = await exchangeCode({ url: srv.url, code: '7kq2m x9pda', name: 'LAPTOP-B\u0007', kind: 'computer', onWaiting: (w) => waits.push(w) });
    assert.deepEqual(waits, [{ pc: 'DESKTOP-PC', expires: 1766400120000 }]);
    assert.equal(r.token, TOKEN);
    assert.equal(r.deviceId, TOKEN.split('.')[0]);
    assert.equal(r.machineId, MACHINE);
    assert.equal(r.name, 'DESKTOP-PC');
    assert.equal(r.scope, 'full');
    assert.deepEqual(r.routes, [{ kind: 'relay', url: 'https://pc.example.com' }, { kind: 'tailscale', url: 'https://desktop-pc.tailnet.ts.net' }]);
    const first = srv.seen[0].msg;
    assert.equal(first.t, 'req');
    assert.equal(first.m, 'pair.exchange');
    assert.deepEqual(first.p, { code: '7KQ2M-X9PDA', name: 'LAPTOP-B', kind: 'computer', client: 'desktop' });
  } finally {
    await srv.close();
  }
});

test('pairing-client: exchangeCode — the PC denies: E_DENIED', async () => {
  const srv = await standIn((ws, msg) => {
    ws.send(JSON.stringify({ t: 'evt', ev: 'pair.waiting', p: { pc: 'DESKTOP-PC', expires: 1 } }));
    ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: 'the PC did not allow this device', code: 'E_DENIED' }));
    ws.close(4403, 'denied');
  });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'Phone', kind: 'phone' }),
      (err) => err instanceof PairError && err.code === 'E_DENIED' && /did not allow/.test(err.message));
    assert.equal(srv.seen[0].msg.p.client, 'pwa');
    assert.equal(srv.seen[0].msg.p.kind, 'phone');
  } finally {
    await srv.close();
  }
});

test('pairing-client: exchangeCode — a wrong code: E_PAIR; an unknown kind is sent as browser', async () => {
  const srv = await standIn((ws, msg) => {
    ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: 'the pairing code is wrong or has expired', code: 'E_PAIR' }));
    ws.close(4401, 'bad pairing code');
  });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'x', kind: 'toaster' }),
      (err) => err.code === 'E_PAIR' && /wrong or has expired/.test(err.message));
    assert.equal(srv.seen[0].msg.p.kind, 'browser');
  } finally {
    await srv.close();
  }
});

test('pairing-client: exchangeCode — relay close 4404: E_UNKNOWNCODE; 4503: E_OFFLINE', async () => {
  const srv = await standIn((ws) => { ws.close(4404, 'unknown pairing code'); });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer' }),
      (err) => err instanceof PairError && err.code === 'E_UNKNOWNCODE');
  } finally {
    await srv.close();
  }
  const off = await standIn((ws) => { ws.close(4503, 'PC offline'); });
  try {
    await assert.rejects(exchangeCode({ url: off.url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer' }),
      (err) => err instanceof PairError && err.code === 'E_OFFLINE');
  } finally {
    await off.close();
  }
});

test('pairing-client: exchangeCode — the PC closes 4401 "pairing timeout" without an answer: E_TIMEOUT', async () => {
  const srv = await standIn((ws) => { ws.close(4401, 'pairing timeout'); });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'x', kind: 'phone' }),
      (err) => err instanceof PairError && err.code === 'E_TIMEOUT');
  } finally {
    await srv.close();
  }
});

test('pairing-client: exchangeCode — an older PC ("first message must be auth"): E_OLDPC', async () => {
  const srv = await standIn((ws, msg) => {
    ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: false, e: 'first message must be auth' }));
    ws.close(4401, 'unauthorized');
  });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer' }),
      (err) => err instanceof PairError && err.code === 'E_OLDPC');
  } finally {
    await srv.close();
  }
});

test('pairing-client: exchangeCode — nobody listening: E_NOROUTE; no answer: E_TIMEOUT; abort: E_CANCELLED', async () => {
  const srv = await standIn(() => { /* never answers */ });
  const url = srv.url;
  try {
    await assert.rejects(exchangeCode({ url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer', timeoutMs: 150 }),
      (err) => err instanceof PairError && err.code === 'E_TIMEOUT');
    const ac = new AbortController();
    const p = exchangeCode({ url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer', signal: ac.signal });
    setTimeout(() => ac.abort(), 50);
    await assert.rejects(p, (err) => err instanceof PairError && err.code === 'E_CANCELLED');
  } finally {
    await srv.close();
  }
  await assert.rejects(exchangeCode({ url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer', timeoutMs: 10000 }),
    (err) => err instanceof PairError && err.code === 'E_NOROUTE');
  await assert.rejects(exchangeCode({ url, code: 'nope', name: 'x', kind: 'computer' }),
    (err) => err instanceof PairError && err.code === 'E_BADPARAM');
});

test('pairing-client: exchangeCode — a result without a device token is refused', async () => {
  const srv = await standIn((ws, msg) => {
    ws.send(JSON.stringify({ t: 'res', id: msg.id, ok: true, r: { token: 'master-token-xyz', machineId: MACHINE } }));
  });
  try {
    await assert.rejects(exchangeCode({ url: srv.url, code: '7KQ2MX9PDA', name: 'x', kind: 'computer' }),
      (err) => err instanceof PairError && err.code === 'E_OLDPC');
  } finally {
    await srv.close();
  }
});
