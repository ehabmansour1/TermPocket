// The PWA's connection (web/js/conn.js) in Node: 'ws:<ws>' pseudo windows (a folder opened in
// TermPocket, no VS Code) are routed to the native fs.* methods; error frames keep code/data;
// auth carries the device name; features.changed updates info.features; the origin id.
// A fake WebSocket and minimal window/document stand-ins; nothing touches the network.
import test from 'node:test';
import assert from 'node:assert/strict';

const WS = '3f9a0c1d2e4b5a69';

// conn.js only touches the DOM in the Conn constructor; give it just enough.
const store = new Map();
globalThis.localStorage = {
  getItem: (k) => (store.has(k) ? store.get(k) : null),
  setItem: (k, v) => { store.set(k, String(v)); },
  removeItem: (k) => { store.delete(k); },
};
globalThis.document = { visibilityState: 'visible', addEventListener() {} };
globalThis.window = { addEventListener() {} };
globalThis.location = { protocol: 'http:', host: '127.0.0.1' };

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

const { Conn, RpcError, isWsWindow, originId, newOriginId } = await import('../../web/js/conn.js');

/** A Conn whose request() is a recorder (vsc routing never reaches the socket). */
function stubbedConn(answers = {}) {
  const c = Object.create(Conn.prototype);
  c.calls = [];
  c.request = (m, p, opts) => {
    c.calls.push({ m, p, opts });
    const a = answers[m];
    return Promise.resolve(typeof a === 'function' ? a(p) : a);
  };
  return c;
}

test('conn-ws: isWsWindow', () => {
  assert.equal(isWsWindow(`ws:${WS}`), true);
  assert.equal(isWsWindow('w-12'), false);
  assert.equal(isWsWindow(null), false);
});

test('conn-ws: fs.* on a ws: window go out as the native method with ws', async () => {
  const c = stubbedConn({ 'fs.read': (p) => ({ path: p.path, content: 'hi', hash: 'h1' }), 'fs.write': { hash: 'h2' } });
  const r = await c.vsc(`ws:${WS}`, 'fs.read', { path: 'C:\\p\\a.txt' });
  assert.deepEqual(c.calls[0].m, 'fs.read');
  assert.deepEqual(c.calls[0].p, { path: 'C:\\p\\a.txt', ws: WS });
  assert.equal(r.hash, 'h1');
  await c.vsc(`ws:${WS}`, 'fs.write', { path: 'a', content: 'x', baseHash: 'h1' }, { timeout: 5000 });
  assert.deepEqual(c.calls[1].p, { path: 'a', content: 'x', baseHash: 'h1', ws: WS });
  assert.equal(c.calls[1].opts.timeout, 5000);
  for (const m of ['fs.list', 'fs.stat', 'fs.search', 'fs.mkdir', 'fs.rename', 'fs.delete']) {
    await c.vsc(`ws:${WS}`, m, {});
    assert.equal(c.calls.at(-1).m, m);
    assert.equal(c.calls.at(-1).p.ws, WS);
  }
  assert.ok(!c.calls.some((x) => x.m === 'vsc.call'));
});

test('conn-ws: workspace.info is mapped to the extension shape {name, folders}', async () => {
  const c = stubbedConn({
    'workspace.info': { ws: WS, name: 'proj', roots: ['C:\\Users\\me\\proj'], folders: [{ name: 'proj', path: 'C:\\Users\\me\\proj' }], isGit: true },
  });
  const info = await c.vsc(`ws:${WS}`, 'workspace.info');
  assert.deepEqual(c.calls[0].p, { ws: WS });
  assert.equal(info.name, 'proj');
  assert.deepEqual(info.folders, [{ name: 'proj', path: 'C:\\Users\\me\\proj' }]);
});

test('conn-ws: editor.tabs and friends are answered locally; VS Code-only methods are refused', async () => {
  const c = stubbedConn({});
  assert.deepEqual(await c.vsc(`ws:${WS}`, 'editor.tabs'), []);
  assert.equal(await c.vsc(`ws:${WS}`, 'editor.active'), null);
  assert.deepEqual(await c.vsc(`ws:${WS}`, 'diagnostics.list', {}), []);
  assert.deepEqual(await c.vsc(`ws:${WS}`, 'commands.list'), []);
  for (const m of ['editor.open', 'editor.close', 'editor.save', 'commands.run']) {
    await assert.rejects(c.vsc(`ws:${WS}`, m, {}), (err) => err instanceof RpcError && err.code === 'E_UNSUPPORTED' && err.method === m);
  }
  assert.equal(c.calls.length, 0, 'nothing sent to the PC');
});

test('conn-ws: a normal window id still goes through vsc.call', async () => {
  const c = stubbedConn({ 'vsc.call': 'ok' });
  await c.vsc('w-1', 'fs.read', { path: 'a' });
  assert.deepEqual(c.calls[0], { m: 'vsc.call', p: { windowId: 'w-1', m: 'fs.read', p: { path: 'a' } }, opts: { timeout: 35000 } });
});

test('conn-ws: auth carries device; error frames keep code/data; features.changed updates info', async () => {
  const c = new Conn({ getToken: () => 'tok', url: 'ws://127.0.0.1:1/ws', device: 'Phone' });
  clearInterval(c._livenessTimer);
  try {
    let ready = null;
    c.on('ready', (r) => { ready = r; });
    c.start();
    const sock = FakeSocket.last;
    sock.onopen();
    const auth = sock.sent[0];
    assert.equal(auth.m, 'auth');
    assert.deepEqual(auth.p, { token: 'tok', client: 'pwa', device: 'Phone' });
    sock.onmessage({ data: JSON.stringify({ t: 'res', id: auth.id, ok: true, r: { hostname: 'PC', features: ['pty'], clientId: 'c7' } }) });
    await new Promise((resolve) => { setImmediate(resolve); });
    assert.ok(ready, 'ready emitted');
    assert.equal(c.info.clientId, 'c7');

    const pending = c.request('fs.write', { ws: WS, path: 'a', content: 'x', baseHash: 'h0' });
    const frame = sock.sent.at(-1);
    sock.onmessage({ data: JSON.stringify({ t: 'res', id: frame.id, ok: false, e: 'a was changed on disk since it was read', code: 'E_CONFLICT', data: { hash: 'h1', mtime: 5, exists: true } }) });
    await assert.rejects(pending, (err) => err instanceof RpcError && err.code === 'E_CONFLICT' && err.data.hash === 'h1' && err.method === 'fs.write');

    const plain = c.request('pty.kill', { id: 'x' });
    const f2 = sock.sent.at(-1);
    sock.onmessage({ data: JSON.stringify({ t: 'res', id: f2.id, ok: false, e: 'no such session: x' }) });
    await assert.rejects(plain, (err) => err instanceof RpcError && err.code === undefined && err.data === undefined && /no such session/.test(err.message));

    const seen = [];
    c.on('features.changed', (p) => seen.push(p.features));
    sock.onmessage({ data: JSON.stringify({ t: 'evt', ev: 'features.changed', p: { features: ['pty', 'fs', 'workspace'] } }) });
    assert.deepEqual(c.info.features, ['pty', 'fs', 'workspace']);
    assert.equal(seen.length, 1);
  } finally {
    c.stop();
  }
});

test('conn-ws: without a device, auth is unchanged', () => {
  const c = new Conn({ getToken: () => 'tok', url: 'ws://127.0.0.1:1/ws' });
  clearInterval(c._livenessTimer);
  try {
    c.start();
    FakeSocket.last.onopen();
    assert.deepEqual(FakeSocket.last.sent[0].p, { token: 'tok', client: 'pwa' });
  } finally {
    c.stop();
  }
});

test('conn-ws: originId is a stable 16-character id kept in localStorage', () => {
  const a = newOriginId();
  assert.match(a, /^[A-Za-z0-9_-]{16}$/);
  assert.notEqual(newOriginId(), a);
  store.delete('termpocket.origin');
  const id = originId();
  assert.match(id, /^[A-Za-z0-9_-]{16}$/);
  assert.equal(store.get('termpocket.origin'), id);
  assert.equal(originId(), id);
  store.set('termpocket.origin', 'bad id!');
  const fresh = originId();
  assert.match(fresh, /^[A-Za-z0-9_-]{16}$/);
});
