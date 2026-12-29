// Conformance 12 (M7, m67-spec §11.4): the front door's HTTP side and the first-message auth of its WebSockets,
// black-box: /healthz, static files (types, cache rules, ETag/304, no listing, no traversal, no dotfiles,
// Service-Worker-Allowed), base headers, the order 400/421/405/404, Host and Origin (DNS rebinding, the desktop
// app's origins), /pair (this PC only, CSP), the auth texts and close codes (4401, 4429, auth timeout,
// "first message must be …"), malformed and binary frames, re-auth, the limiter's per-kind keys,
// permessage-deflate on /ws but not on /vscode, and the 16 MiB frame limit (1009).
// The front door serves the fixture through --web-root (a release flag).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

import {
  authPeer,
  closeAll,
  delay,
  httpReq,
  MACHINE_ID,
  rawHttp,
  REAL_TMP,
  requireCap,
  SKIP,
  startStack,
  SVC_FEATURES,
  upgradeRequest,
  wsPeer,
} from './lib.mjs';

const FILE = '12-http-auth.test.mjs';
const MISDIRECTED = 'Misdirected Request: unknown Host. If this is a name you use for this PC, add it to "allowedHosts" in config.json.';
const PAIR_CSP = "default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const CODE_RE = /[0-9A-HJKMNP-TV-Z]{5}-[0-9A-HJKMNP-TV-Z]{5}/;

function assertBase(h, what) {
  assert.equal(h['x-content-type-options'], 'nosniff', `${what}: X-Content-Type-Options`);
  assert.equal(h['referrer-policy'], 'no-referrer', `${what}: Referrer-Policy`);
  assert.equal(h['x-frame-options'], 'DENY', `${what}: X-Frame-Options`);
}

/** A plain-text answer of the front door: status, exact body, base headers, no-store, Content-Length. */
function assertText(r, status, body, what = `${status}`) {
  assert.equal(r.status, status, `${what}: status (${r.body.slice(0, 200)})`);
  assert.equal(r.body, body, `${what}: body`);
  assert.equal(r.headers['content-type'], 'text/plain; charset=utf-8', `${what}: Content-Type`);
  assert.equal(r.headers['cache-control'], 'no-store', `${what}: Cache-Control`);
  assert.equal(Number(r.headers['content-length']), Buffer.byteLength(body), `${what}: Content-Length`);
  assertBase(r.headers, what);
}

/** The fixture web root (and a secret next to it that must never be served). */
function makeFixture() {
  const base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-conf-web-'));
  const web = path.join(base, 'web');
  const files = {
    'index.html': '<!doctype html><title>fixture</title>\n',
    'app.js': 'console.log("app");\n',
    'sw.js': '// sw\n',
    'manifest.webmanifest': '{"name":"TermPocket"}\n',
    'styles.css': 'body{margin:0}\n',
    'data.bin': 'binary?\n',
    'vendor/xterm.js': '// xterm\n',
    'vendor/index.html': '<!doctype html><title>vendor index</title>\n',
    'icons/a.png': 'not really a png\n',
    'js/mod.mjs': 'export const x = 1;\n',
    '.secret': 'DOTFILE-SECRET\n',
    'vendor/.hidden.js': 'DOTFILE-SECRET\n',
  };
  for (const [rel, text] of Object.entries(files)) {
    fs.mkdirSync(path.dirname(path.join(web, rel)), { recursive: true });
    fs.writeFileSync(path.join(web, rel), text);
  }
  fs.writeFileSync(path.join(base, 'secret.txt'), 'TOP-SECRET\n');
  return { base, web, file: (rel) => path.join(web, rel) };
}

describe('12 http and auth', { skip: SKIP }, () => {
  let stack;
  let fx;
  let port;
  let version;
  before(async () => {
    fx = makeFixture();
    stack = await startStack({ webRoot: fx.web, config: { publicUrl: 'https://pc.example.org', allowedHosts: ['lan-box.home:8765'] } });
    port = stack.port;
    version = JSON.parse((await httpReq(port, '/healthz')).body).version;
  });
  after(async () => {
    await closeAll();
    fs.rmSync(fx.base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  test('/healthz: GET and HEAD answer {ok, version}; other methods 405 with Allow', async () => {
    const r = await httpReq(port, '/healthz');
    assert.equal(r.status, 200);
    assert.equal(r.headers['content-type'], 'application/json; charset=utf-8');
    assert.equal(r.headers['cache-control'], 'no-store');
    assertBase(r.headers, '/healthz');
    assert.deepEqual(JSON.parse(r.body), { ok: true, version });
    assert.equal(r.body, JSON.stringify({ ok: true, version }), 'compact JSON, these two keys in this order');
    assert.match(version, /^\d+\.\d+\.\d+/);
    const head = await httpReq(port, '/healthz', { method: 'HEAD' });
    assert.equal(head.status, 200);
    assert.equal(head.body, '');
    assert.equal(Number(head.headers['content-length']), Buffer.byteLength(r.body));
    for (const method of ['POST', 'PUT', 'DELETE', 'OPTIONS']) {
      const x = await httpReq(port, '/healthz', { method });
      assertText(x, 405, 'Method Not Allowed', `${method} /healthz`);
      assert.equal(x.headers.allow, 'GET, HEAD');
    }
  });

  test('static files: types, cache rules, ETag / Last-Modified / 304, HEAD, Service-Worker-Allowed', async () => {
    const cases = [
      ['/', 'index.html', 'text/html; charset=utf-8', 'no-cache'],
      ['/index.html', 'index.html', 'text/html; charset=utf-8', 'no-cache'],
      ['/app.js', 'app.js', 'text/javascript; charset=utf-8', 'no-cache'],
      ['/js/mod.mjs', 'js/mod.mjs', 'text/javascript; charset=utf-8', 'no-cache'],
      ['/styles.css', 'styles.css', 'text/css; charset=utf-8', 'no-cache'],
      ['/manifest.webmanifest', 'manifest.webmanifest', 'application/manifest+json; charset=utf-8', 'no-cache'],
      ['/sw.js', 'sw.js', 'text/javascript; charset=utf-8', 'no-cache'],
      ['/data.bin', 'data.bin', 'application/octet-stream', 'no-cache'],
      ['/vendor/xterm.js', 'vendor/xterm.js', 'text/javascript; charset=utf-8', 'public, max-age=86400'],
      ['/vendor/index.html', 'vendor/index.html', 'text/html; charset=utf-8', 'no-cache'],
      ['/vendor/', 'vendor/index.html', 'text/html; charset=utf-8', 'no-cache'],
      ['/icons/a.png', 'icons/a.png', 'image/png', 'public, max-age=86400'],
    ];
    for (const [url, rel, type, cache] of cases) {
      const r = await httpReq(port, url);
      const st = fs.statSync(fx.file(rel));
      assert.equal(r.status, 200, url);
      assert.equal(r.headers['content-type'], type, `${url}: Content-Type`);
      assert.equal(r.headers['cache-control'], cache, `${url}: Cache-Control`);
      assert.equal(r.headers.etag, `W/"${st.size.toString(16)}-${Math.floor(st.mtimeMs).toString(16)}"`, `${url}: ETag`);
      // Whole seconds, cut off as the server does: st.mtime rounds 08.9997 s up to 09.
      assert.equal(r.headers['last-modified'], new Date(Math.floor(st.mtimeMs)).toUTCString(), `${url}: Last-Modified`);
      assert.equal(Number(r.headers['content-length']), st.size, `${url}: Content-Length`);
      assert.ok(r.buf.equals(fs.readFileSync(fx.file(rel))), `${url}: the file's bytes`);
      assertBase(r.headers, url);
      assert.equal(r.headers['service-worker-allowed'], rel === 'sw.js' ? '/' : undefined, `${url}: Service-Worker-Allowed`);
    }
    const app = await httpReq(port, '/app.js');
    const again = await httpReq(port, '/app.js', { headers: { 'If-None-Match': app.headers.etag } });
    assert.equal(again.status, 304);
    assert.equal(again.body, '');
    assert.equal(again.headers.etag, app.headers.etag);
    assert.equal(again.headers['cache-control'], 'no-cache');
    assertBase(again.headers, '304');
    const other = await httpReq(port, '/app.js', { headers: { 'If-None-Match': 'W/"0-0"' } });
    assert.equal(other.status, 200, 'another ETag: the file');
    const head = await httpReq(port, '/app.js', { method: 'HEAD' });
    assert.equal(head.status, 200);
    assert.equal(head.body, '');
    assert.equal(Number(head.headers['content-length']), fs.statSync(fx.file('app.js')).size);
    for (const method of ['POST', 'PUT', 'DELETE', 'PATCH']) {
      const x = await httpReq(port, '/app.js', { method });
      assertText(x, 405, 'Method Not Allowed', `${method} /app.js`);
      assert.equal(x.headers.allow, 'GET, HEAD');
    }
  });

  test('no listing, no traversal, no dotfiles; bad escapes and NUL are 400', async () => {
    for (const p of ['/js', '/js/', '/icons', '/missing.js', '/.secret', '/vendor/.hidden.js', '/a:b.js', '/vendor/..%2f..%2fsecret.txt', '/..%5csecret.txt', '/vendor/..%5c..%5csecret.txt', '/%2e%2e%5csecret.txt']) {
      assertText(await httpReq(port, p), 404, 'Not Found', p);
    }
    for (const p of ['/%00index.html', '/app.js%00', '/%E0%A4%A', '/%']) {
      assertText(await httpReq(port, p), 400, 'Bad Request', p);
    }
    // Spellings the URL parser may already resolve: never anything outside the root.
    for (const p of ['/../secret.txt', '/%2e%2e/secret.txt', '/%2e%2e%2fsecret.txt', '/vendor/../../secret.txt', '/C:%5cWindows%5cwin.ini']) {
      const r = await rawHttp(port, `GET ${p} HTTP/1.1\r\nHost: 127.0.0.1:${port}\r\nConnection: close\r\n\r\n`);
      assert.ok([400, 404].includes(r.status), `${p} → ${r.statusLine}`);
      assert.ok(!r.text.includes('TOP-SECRET') && !r.text.includes('DOTFILE-SECRET'), `${p} leaked`);
    }
    // A request the HTTP parser refuses: a bare 400.
    const garbage = await rawHttp(port, 'GARBAGE\r\n\r\n');
    assert.equal(garbage.statusLine, 'HTTP/1.1 400 Bad Request');
  });

  test('Host: names of this PC pass, any other name is 421 before anything else (DNS rebinding)', async () => {
    const own = os.hostname().toLowerCase();
    for (const host of [`127.0.0.1:${port}`, `localhost:${port}`, `[::1]:${port}`, '10.0.0.5:8765', 'app.localhost', 'pc.tailnet.ts.net', own, `${own}.local:${port}`, `${own.toUpperCase()}:${port}`, 'lan-box.home', 'pc.example.org', 'localhost.']) {
      const r = await httpReq(port, '/healthz', { headers: { Host: host } });
      assert.equal(r.status, 200, `Host ${host}`);
    }
    for (const host of ['attacker.example', `attacker.example:${port}`, 'pc.example.org.evil.example', 'localhost:99999999', 'a b', 'user@localhost']) {
      const r = await httpReq(port, '/healthz', { headers: { Host: host } });
      assertText(r, 421, MISDIRECTED, `Host ${JSON.stringify(host)}`);
    }
    const empty = await rawHttp(port, 'GET /healthz HTTP/1.1\r\nHost: \r\nConnection: close\r\n\r\n');
    assert.equal(empty.status, 421, `an empty Host: ${empty.statusLine}`);
    assert.ok(empty.text.endsWith(MISDIRECTED), 'an empty Host: the text');
    // HTTP/1.1 without any Host header is refused by the HTTP layer itself (RFC 9112 §3.2): a bare 400.
    assert.equal((await httpReq(port, '/healthz', { noHost: true })).status, 400, 'no Host header');
    // 421 comes first: before 405, before /pair's 404, before the monitor's 404, before a missing file.
    const bad = { Host: 'attacker.example' };
    assertText(await httpReq(port, '/app.js', { method: 'POST', headers: bad }), 421, MISDIRECTED, 'POST with a bad Host');
    assertText(await httpReq(port, '/pair', { headers: bad }), 421, MISDIRECTED, '/pair with a bad Host');
    assertText(await httpReq(port, '/status', { headers: bad }), 421, MISDIRECTED, '/status with a bad Host');
    assertText(await httpReq(port, '/missing', { headers: bad }), 421, MISDIRECTED, 'missing with a bad Host');
    // 405 comes before a missing file.
    assertText(await httpReq(port, '/missing', { method: 'POST' }), 405, 'Method Not Allowed', 'POST /missing');
  });

  test('upgrades: 421 (Host) → 403 (Origin) → 404 (path); exact refusals; Origin rules incl. the desktop app', async () => {
    const refusal = async (pathname, headers, status, text, what) => {
      const r = await rawHttp(port, upgradeRequest(port, pathname, headers));
      assert.equal(r.statusLine, `HTTP/1.1 ${status} ${text}`, what);
      assert.equal(r.headers.connection, 'close', `${what}: Connection`);
      assert.equal(r.headers['content-length'], '0', `${what}: Content-Length`);
      assert.equal(r.body, '', `${what}: no body`);
    };
    const accepted = async (pathname, headers, what) => {
      const r = await rawHttp(port, upgradeRequest(port, pathname, headers), { untilHead: true });
      assert.equal(r.status, 101, `${what}: ${r.statusLine}`);
    };
    await refusal('/ws', { Host: 'attacker.example', Origin: 'http://evil.example' }, 421, 'Misdirected Request', 'bad Host and bad Origin');
    await refusal('/nope', { Host: 'attacker.example' }, 421, 'Misdirected Request', 'bad Host, unknown path');
    await refusal('/ws', { Host: null }, 421, 'Misdirected Request', 'no Host');
    await refusal('/nope', { Origin: 'http://evil.example' }, 403, 'Forbidden', 'bad Origin, unknown path');
    await refusal('/ws', { Origin: 'http://evil.example' }, 403, 'Forbidden', 'cross-site /ws');
    await refusal('/vscode', { Origin: 'http://evil.example' }, 403, 'Forbidden', 'cross-site /vscode');
    await refusal('/nope', {}, 404, 'Not Found', 'unknown path');
    await refusal('/ws/x', {}, 404, 'Not Found', '/ws/x');
    // Same origin, a configured public name, a local proxy's X-Forwarded-Host, no Origin at all: accepted.
    await accepted('/ws', {}, 'no Origin');
    await accepted('/ws?m=x', {}, 'a query');
    await accepted('/ws', { Origin: `http://127.0.0.1:${port}` }, 'same origin');
    await accepted('/ws', { Host: 'pc.example.org', Origin: 'https://pc.example.org' }, 'the public URL');
    await accepted('/ws', { Origin: 'https://pc.example.org' }, 'a configured public name');
    await accepted('/ws', { Origin: 'https://pc.tailnet.ts.net', 'X-Forwarded-Host': 'pc.tailnet.ts.net' }, 'a local proxy');
    await refusal('/ws', { Origin: 'https://other.ts.net', 'X-Forwarded-Host': 'pc.tailnet.ts.net' }, 403, 'Forbidden', 'X-Forwarded-Host of another name');
    await refusal('/ws', { Origin: `ws://127.0.0.1:${port}` }, 403, 'Forbidden', 'a ws: Origin');
    await refusal('/ws', { Origin: 'null' }, 403, 'Forbidden', 'Origin null');
    // The desktop app (Tauri): exactly these three origins, on /ws only.
    for (const origin of ['tauri://localhost', 'http://tauri.localhost', 'https://tauri.localhost']) {
      await accepted('/ws', { Origin: origin }, `desktop app ${origin}`);
      await refusal('/vscode', { Origin: origin }, 403, 'Forbidden', `desktop app ${origin} on /vscode`);
    }
    for (const origin of ['tauri://localhost/', 'TAURI://localhost', 'tauri://localhost:1', 'http://tauri.localhost:80', 'https://tauri.localhost.evil.example', 'tauri://evil']) {
      await refusal('/ws', { Origin: origin }, 403, 'Forbidden', `near miss ${origin}`);
    }
  });

  test('/pair: this PC only (direct loopback, loopback Host), code page with CSP; ?new=1 not from other sites', async () => {
    const page = await httpReq(port, '/pair');
    assert.equal(page.status, 200);
    assert.equal(page.headers['content-type'], 'text/html; charset=utf-8');
    assert.equal(page.headers['cache-control'], 'no-store');
    assert.equal(page.headers['content-security-policy'], PAIR_CSP);
    assertBase(page.headers, '/pair');
    const code = page.body.match(CODE_RE)?.[0];
    assert.ok(code, 'a pairing code on the page');
    assert.ok(!page.body.includes(stack.token), 'never the master token');
    assert.ok(!/#token=/.test(page.body));
    assert.ok(!/<script/i.test(page.body));
    assert.match(page.body, /Pair a device/);
    assert.equal((await httpReq(port, '/pair')).body.match(CODE_RE)?.[0], code, 'a reload shows the same code');
    for (const host of [`localhost:${port}`, `[::1]:${port}`, 'localhost']) {
      assert.equal((await httpReq(port, '/pair/', { headers: { Host: host } })).status, 200, `Host ${host}`);
    }
    for (const headers of [{ 'X-Forwarded-For': '203.0.113.80' }, { 'Tailscale-User-Login': 'someone@example.com' }, { Host: 'pc.tailnet.ts.net' }, { Host: `10.0.0.5:${port}` }, { Host: 'pc.example.org' }]) {
      assertText(await httpReq(port, '/pair', { headers }), 404, 'Not Found', `/pair with ${JSON.stringify(headers)}`);
    }
    assertText(await httpReq(port, '/pair', { method: 'POST' }), 405, 'Method Not Allowed', 'POST /pair');
    assertText(await httpReq(port, '/pair?new=1', { headers: { 'Sec-Fetch-Site': 'cross-site' } }), 403, 'Forbidden', 'cross-site ?new=1');
    assertText(await httpReq(port, '/pair', { headers: { 'Sec-Fetch-Site': 'same-site' } }), 403, 'Forbidden', 'same-site');
    assert.equal((await httpReq(port, '/pair')).body.match(CODE_RE)?.[0], code, 'the code on screen stays');
    assert.equal((await httpReq(port, '/pair', { headers: { 'Sec-Fetch-Site': 'none' } })).status, 200);
    const fresh = await httpReq(port, '/pair?new=1', { headers: { 'Sec-Fetch-Site': 'same-origin' } });
    assert.equal(fresh.status, 200);
    assert.notEqual(fresh.body.match(CODE_RE)?.[0], code, 'New code from the page itself');
  });

  test('auth: the result; bad token 4401; first message must be auth or pair.exchange; malformed and binary frames', async () => {
    const { peer, res } = await authPeer(port, stack.token, { device: 'Conformance 12' });
    assert.equal(res.ok, true, JSON.stringify(res));
    const r = res.r;
    for (const k of ['version', 'protocol', 'machineId', 'hostname', 'platform', 'user', 'features', 'clientId', 'deviceId', 'scope', 'routes']) assert.ok(k in r, `auth result .${k}`);
    assert.equal(r.version, version);
    assert.equal(r.protocol, 2);
    assert.equal(r.machineId, MACHINE_ID);
    assert.equal(r.hostname, os.hostname());
    assert.equal(r.platform, process.platform);
    assert.equal(r.user, os.userInfo().username);
    assert.match(r.clientId, /^c\d+$/);
    assert.equal(r.deviceId, 'local');
    assert.equal(r.scope, 'full');
    assert.ok(Array.isArray(r.routes));
    for (const f of ['pty', 'vscode', 'devices', ...SVC_FEATURES]) assert.ok(r.features.includes(f), `feature ${f}`);
    assert.deepEqual(r.features.slice(0, 2), ['pty', 'vscode'], 'the base features first');

    // After auth: malformed, envelope-less and binary frames are ignored; the socket keeps serving.
    peer.send('not json');
    peer.send('{"t":"req"}');
    peer.send('[1,2,3]');
    peer.send(Buffer.from([1, 2, 3]), { binary: true });
    const again = await peer.req('auth', { token: stack.token });
    assert.equal(again.ok, true);
    assert.equal(again.r.clientId, r.clientId, 're-auth: the same client');
    const wrong = await peer.req('auth', { token: 'wrong-token' });
    assert.deepEqual({ ok: wrong.ok, e: wrong.e }, { ok: false, e: 'bad token' });
    const unknown = await peer.req('nope.nope', {});
    assert.equal(unknown.ok, false);
    assert.equal(unknown.e, 'unknown method: nope.nope');
    const idStr = await peer.req('auth', { token: stack.token });
    assert.equal(idStr.ok, true, 'still open after a refused re-auth');
    await peer.close();

    // A wrong token: `bad token`, close 4401 "bad token" (from another IP: the limiter key of this test only).
    const bad = await authPeer(port, 'wrong-token', { headers: { 'X-Forwarded-For': '198.51.100.20' } });
    assert.deepEqual({ ok: bad.res.ok, e: bad.res.e }, { ok: false, e: 'bad token' });
    assert.deepEqual(await bad.peer.closed, { code: 4401, reason: 'bad token' });

    // A first frame that is not auth / pair.exchange.
    const first = await wsPeer(port);
    first.send(JSON.stringify({ t: 'req', id: 'x-7', m: 'pty.list', p: {} }));
    assert.deepEqual(await first.closed, { code: 4401, reason: 'unauthorized' });
    const answer = first.frames.find((f) => f.t === 'res');
    assert.deepEqual(answer, { t: 'res', id: 'x-7', ok: false, e: 'first message must be auth or pair.exchange' });
    // Not a request at all (an event, malformed JSON, a binary frame): no answer, 4401 "unauthorized".
    for (const send of [(p) => p.send('{"t":"evt","ev":"x"}'), (p) => p.send('{oops'), (p) => p.send(Buffer.from('{"t":"req","id":1,"m":"auth"}'), { binary: true })]) {
      const p = await wsPeer(port);
      send(p);
      assert.deepEqual(await p.closed, { code: 4401, reason: 'unauthorized' });
      assert.deepEqual(p.frames, [], 'no answer');
    }
    // /vscode: "first message must be hello".
    const vs = await wsPeer(port, { path: '/vscode' });
    vs.send(JSON.stringify({ t: 'req', id: 1, m: 'auth', p: { token: stack.token } }));
    assert.deepEqual(await vs.closed, { code: 4401, reason: 'unauthorized' });
    assert.deepEqual(vs.frames, [{ t: 'res', id: 1, ok: false, e: 'first message must be hello' }]);
  });

  test('permessage-deflate is negotiated on /ws, never on /vscode', async () => {
    const ws = await wsPeer(port, { perMessageDeflate: true });
    assert.match(ws.extensions, /^permessage-deflate/, `/ws extensions: ${JSON.stringify(ws.extensions)}`);
    const auth = await ws.req('auth', { token: stack.token });
    assert.equal(auth.ok, true, 'a compressed session works');
    // A large, compressible answer comes back intact.
    const big = await ws.req('nope.' + 'x'.repeat(4000), {});
    assert.equal(big.e, `unknown method: nope.${'x'.repeat(4000)}`);
    await ws.close();
    const vs = await wsPeer(port, { path: '/vscode', perMessageDeflate: true });
    assert.equal(vs.extensions, '', `/vscode extensions: ${JSON.stringify(vs.extensions)}`);
    await vs.close();
    const raw = await rawHttp(port, upgradeRequest(port, '/vscode', { 'Sec-WebSocket-Extensions': 'permessage-deflate; client_max_window_bits' }), { untilHead: true });
    assert.equal(raw.status, 101);
    assert.equal(raw.headers['sec-websocket-extensions'], undefined);
    const rawWs = await rawHttp(port, upgradeRequest(port, '/ws', { 'Sec-WebSocket-Extensions': 'permessage-deflate; client_max_window_bits' }), { untilHead: true });
    assert.equal(rawWs.status, 101);
    assert.match(rawWs.headers['sec-websocket-extensions'] ?? '', /^permessage-deflate/);
  });

  test('a frame over 16 MiB closes the socket with 1009 (before and after auth)', async () => {
    const big = 'x'.repeat(16 * 1024 * 1024 + 1);
    const pre = await wsPeer(port);
    pre.send(big);
    assert.equal((await pre.closed).code, 1009);
    const { peer } = await authPeer(port, stack.token);
    peer.send(big);
    assert.equal((await peer.closed).code, 1009);
    // The front door still serves.
    assert.equal((await authPeer(port, stack.token)).res.ok, true);
  });

  test('failed auth is rate limited per key: 10 failures → 4429; other keys unaffected', async () => {
    const ip = '198.51.100.7';
    for (let i = 0; i < 10; i++) {
      const { peer, res } = await authPeer(port, `wrong-${i}`, { headers: { 'X-Forwarded-For': ip } });
      assert.equal(res.e, 'bad token');
      assert.equal((await peer.closed).code, 4401);
    }
    const blocked = await wsPeer(port, { headers: { 'X-Forwarded-For': ip } });
    assert.deepEqual(await blocked.closed, { code: 4429, reason: 'too many failed auth attempts' });
    // Refused even with the right token, and on /vscode from the same forwarded IP.
    const blocked2 = await wsPeer(port, { headers: { 'X-Forwarded-For': ip } });
    blocked2.send(JSON.stringify({ t: 'req', id: 1, m: 'auth', p: { token: stack.token } }));
    assert.equal((await blocked2.closed).code, 4429);
    // Another forwarded IP and this PC itself are other keys.
    const other = await authPeer(port, stack.token, { headers: { 'X-Forwarded-For': '198.51.100.8' } });
    assert.equal(other.res.ok, true, JSON.stringify(other.res));
    assert.equal((await authPeer(port, stack.token)).res.ok, true);
  });
});

describe('12 http and auth: limiter keys of this PC', { skip: SKIP }, () => {
  after(closeAll);

  test('direct loopback phones and local /vscode windows are separate limiter keys', async () => {
    const stack = await startStack();
    const port = stack.port;
    for (let i = 0; i < 10; i++) {
      const { peer } = await authPeer(port, `wrong-${i}`);
      assert.equal((await peer.closed).code, 4401);
    }
    const blocked = await wsPeer(port);
    assert.deepEqual(await blocked.closed, { code: 4429, reason: 'too many failed auth attempts' });
    // The local VS Code windows have their own key: still fine.
    const vs = await wsPeer(port, { path: '/vscode' });
    const hello = await vs.req('hello', { token: stack.token, windowId: 'w-limiter', name: 'limiter' });
    assert.equal(hello.ok, true, JSON.stringify(hello));
    assert.deepEqual(hello.r, { version: JSON.parse((await httpReq(port, '/healthz')).body).version });
    await vs.close();
    // A proxied client is keyed by its forwarded IP.
    assert.equal((await authPeer(port, stack.token, { headers: { 'X-Forwarded-For': '198.51.100.30' } })).res.ok, true);
    // Bad /vscode hellos lock /vscode only.
    for (let i = 0; i < 10; i++) {
      const p = await wsPeer(port, { path: '/vscode' });
      const r = await p.req('hello', { token: `wrong-${i}`, windowId: 'w-bad' });
      assert.deepEqual({ ok: r.ok, e: r.e }, { ok: false, e: 'bad token' });
      assert.deepEqual(await p.closed, { code: 4401, reason: 'bad token' });
    }
    const vsBlocked = await wsPeer(port, { path: '/vscode' });
    assert.deepEqual(await vsBlocked.closed, { code: 4429, reason: 'too many failed auth attempts' });
    await stack.close();
  });
});

describe('12 http and auth: knobs', { skip: SKIP }, () => {
  after(closeAll);

  test('auth timeout (knob 400 ms): 4401 "auth timeout"; the /vscode challenge does not extend it', async (t) => {
    if (requireCap(t, 'knobs', `${FILE}::auth timeout (knob 400 ms): 4401 "auth timeout"; the /vscode challenge does not extend it`)) return;
    const stack = await startStack({ knobs: ['--test-auth-timeout-ms', '400'] });
    const silent = await wsPeer(stack.port);
    assert.deepEqual(await silent.closed, { code: 4401, reason: 'auth timeout' });
    const vs = await wsPeer(stack.port, { path: '/vscode' });
    const ch = await vs.req('hello.challenge', { nonce: 'n'.repeat(43) });
    assert.equal(ch.ok, true);
    assert.deepEqual(await vs.closed, { code: 4401, reason: 'auth timeout' });
    // A client that authenticates in time is not affected later.
    const { peer, res } = await authPeer(stack.port, stack.token);
    assert.equal(res.ok, true);
    await delay(800);
    assert.equal((await peer.req('auth', { token: stack.token })).ok, true, 'still open after the deadline');
    await stack.close();
  });

  test('rate limit (knob 3 per minute): the 4th connection of that key is refused at once', async (t) => {
    if (requireCap(t, 'knobs', `${FILE}::rate limit (knob 3 per minute): the 4th connection of that key is refused at once`)) return;
    const stack = await startStack({ knobs: ['--test-rate-limit', '3,60000'] });
    for (let i = 0; i < 3; i++) {
      const { peer } = await authPeer(stack.port, 'wrong', { headers: { 'X-Forwarded-For': '198.51.100.40' } });
      assert.equal((await peer.closed).code, 4401);
    }
    const blocked = await wsPeer(stack.port, { headers: { 'X-Forwarded-For': '198.51.100.40' } });
    assert.deepEqual(await blocked.closed, { code: 4429, reason: 'too many failed auth attempts' });
    assert.equal((await authPeer(stack.port, stack.token, { headers: { 'X-Forwarded-For': '198.51.100.41' } })).res.ok, true);
    await stack.close();
  });
});
