// Conformance 00: the services pipe of tp-svc itself (PROTOCOL.md §10.12), spoken directly with `net`.
// Architecture, not behaviour: the pipe exists only while Node is the front door (the node target). On the rust
// target every test skips through requireCap(t, 'svcPipe'), listed in node-only.json as "00-pipe.test.mjs::*"
// (each test still reports its id, so parity.mjs sees the whole file).

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import net from 'node:net';
import os from 'node:os';

import { svcClientProof, svcProof } from '../../src/svcClient.js';
import { closeAll, ENGINE, requireCap, samePath, SKIP, startSvcOnly, SVC_FEATURES, waitFor } from './lib.mjs';

const NODE_ONLY_KEY = '00-pipe.test.mjs::*';
/** `test` that needs the services pipe (skips on the rust target, see the header). */
function pipeTest(name, opts, fn) {
  if (typeof opts === 'function') {
    fn = opts;
    opts = {};
  }
  return test(name, opts, async (t) => {
    if (requireCap(t, 'svcPipe', NODE_ONLY_KEY)) return;
    await fn(t);
  });
}

/** A raw pipe connection: JSON lines in `lines`, `closed` resolves on close. */
function connectPipe(pipe) {
  return new Promise((resolve, reject) => {
    const sock = net.connect(pipe);
    const c = { sock, lines: [], raw: '', isClosed: false };
    c.closed = new Promise((r) => sock.once('close', () => {
      c.isClosed = true;
      r();
    }));
    sock.setEncoding('utf8');
    let buf = '';
    sock.on('data', (d) => {
      c.raw += d;
      buf += d;
      let i;
      while ((i = buf.indexOf('\n')) >= 0) {
        const line = buf.slice(0, i);
        buf = buf.slice(i + 1);
        try {
          c.lines.push(JSON.parse(line));
        } catch {
          c.lines.push({ unparsed: line });
        }
      }
    });
    sock.on('error', () => {});
    c.send = (obj) => sock.write(`${typeof obj === 'string' ? obj : JSON.stringify(obj)}\n`);
    c.next = (pred, what, ms = 10_000) => waitFor(() => c.lines.find(pred) ?? (c.isClosed ? Promise.reject(new Error(`closed before ${what}`)) : null), ms, what);
    sock.once('connect', () => resolve(c));
    sock.once('error', reject);
  });
}

const nonce = () => crypto.randomBytes(32).toString('base64url');
const closedWithin = (c, ms) => Promise.race([c.closed.then(() => true), new Promise((r) => setTimeout(() => r(false), ms))]);

describe('00 services pipe (tp-svc)', { skip: SKIP }, () => {
  let svc;
  before(async () => {
    if (ENGINE.caps.svcPipe) svc = await startSvcOnly();
  });
  after(closeAll);

  pipeTest('the correct handshake: the host proves the secret first, then ready with the features', async () => {
    const c = await connectPipe(svc.pipe);
    const cn = nonce();
    c.send({ op: 'hello', nonce: cn });
    const hello = await c.next((l) => l.t === 'hello', 'hello');
    assert.match(hello.nonce, /^[A-Za-z0-9_-]{22,128}$/);
    assert.equal(hello.protocol, 1);
    assert.ok(Number.isInteger(hello.pid) && hello.pid > 0);
    assert.equal(hello.proof, svcProof(svc.secret, cn, hello.nonce), 'HMAC(secret, "termpocket-svc\\n" + cn + "\\n" + sn)');
    c.send({ op: 'auth', proof: svcClientProof(svc.secret, cn, hello.nonce) });
    const ready = await c.next((l) => l.t === 'ready', 'ready');
    assert.equal(ready.protocol, 1);
    assert.deepEqual(ready.features, SVC_FEATURES);
    // M5: the services keep the terminals' workspaces themselves (no ptyWs); `pty` describes the host.
    assert.equal(ready.ptyWs, undefined);
    assert.equal(typeof ready.pty, 'object');
    assert.equal(typeof ready.version, 'string');

    // A call after auth: fs.roots answers, with the home folder first.
    c.send({ id: 1, op: 'call', m: 'fs.roots', p: {}, client: { id: 'c1', via: 'direct', name: 'conformance', device: 'Conformance', local: true } });
    const res = await c.next((l) => l.t === 'res' && l.id === 1, 'fs.roots result');
    assert.equal(res.ok, true, res.e);
    assert.ok(Array.isArray(res.r) && res.r.length > 0);
    assert.equal(res.r[0].kind, 'home');
    assert.ok(samePath(res.r[0].path, os.homedir()), `${res.r[0].path} vs ${os.homedir()}`);

    // An unknown method: E_NOMETHOD with the phrase clients match.
    c.send({ id: 'two', op: 'call', m: 'fs.nope', p: {}, client: { id: 'c1', via: 'direct', name: 'x', device: '', local: true } });
    const nope = await c.next((l) => l.t === 'res' && l.id === 'two', 'fs.nope result');
    assert.equal(nope.ok, false);
    assert.equal(nope.code, 'E_NOMETHOD');
    assert.match(nope.e, /unknown method: fs\.nope/);
    c.sock.destroy();
  });

  pipeTest('a wrong auth proof: closed, no ready', async () => {
    const c = await connectPipe(svc.pipe);
    const cn = nonce();
    c.send({ op: 'hello', nonce: cn });
    const hello = await c.next((l) => l.t === 'hello', 'hello');
    c.send({ op: 'auth', proof: svcClientProof(`${svc.secret}x`, cn, hello.nonce) });
    assert.equal(await closedWithin(c, 8000), true, 'the host closed the connection');
    assert.ok(!c.lines.some((l) => l.t === 'ready'));
  });

  pipeTest('the client proof must not be the server proof (labels and argument order differ)', async () => {
    const c = await connectPipe(svc.pipe);
    const cn = nonce();
    c.send({ op: 'hello', nonce: cn });
    const hello = await c.next((l) => l.t === 'hello', 'hello');
    c.send({ op: 'auth', proof: hello.proof }); // reflecting the host's own proof
    assert.equal(await closedWithin(c, 8000), true);
    assert.ok(!c.lines.some((l) => l.t === 'ready'));
  });

  pipeTest('a 5000-byte line before auth: closed without a reply', async () => {
    const c = await connectPipe(svc.pipe);
    c.send(`{"op":"hello","nonce":"${'a'.repeat(5000)}"}`);
    assert.equal(await closedWithin(c, 8000), true);
    assert.ok(!c.lines.some((l) => l.t === 'hello'));
  });

  pipeTest('an invalid nonce: closed without a reply', async () => {
    const c = await connectPipe(svc.pipe);
    c.send({ op: 'hello', nonce: 'short' });
    assert.equal(await closedWithin(c, 8000), true);
    assert.ok(!c.lines.some((l) => l.t === 'hello'));
  });

  pipeTest('no hello within 5 s: closed', { timeout: 20_000 }, async () => {
    const c = await connectPipe(svc.pipe);
    const t0 = Date.now();
    assert.equal(await closedWithin(c, 9000), true, 'closed by the 5 s handshake deadline');
    assert.ok(Date.now() - t0 >= 3000, 'not before the deadline');
    assert.equal(c.raw, '');
  });

  pipeTest('the host keeps serving after bad clients', async () => {
    const c = await connectPipe(svc.pipe);
    const cn = nonce();
    c.send({ op: 'hello', nonce: cn });
    const hello = await c.next((l) => l.t === 'hello', 'hello');
    assert.equal(hello.proof, svcProof(svc.secret, cn, hello.nonce));
    c.sock.destroy();
  });
});
