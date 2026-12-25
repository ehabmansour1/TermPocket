// The server copy (always-on step 3, web/js/wb/srvcopy.js), run in Node with fakes for package W's
// modules: `fmt` (syncfmt-web.js: "sealed" is plain JSON here), `net` (vaultnet.js: an in-memory
// relay with vers, ETag, 304, have/E_MISSING/E_STALE), `db` (vaultdb.js stores) and `keys`
// (vaultkey.js), and a hand-driven clock. Covers the grouping, the dev and n checks, the working
// view, the edit shapes and caps, the seq rule, the 2 s / 10 s upload timing, E_STALE ver 0,
// E_MISSING, 507/429, the acks and the 2 min fallback, 304, polling and an epoch change.
// The last test reads the shared vectors (agent/test/vectors/srv-format.json, also read by the Rust
// tests) with the real syncfmt-web.js: what the computers write, and the webedits body this writes.
// No DOM, no relay, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import crypto, { createHash } from 'node:crypto';

import { RpcError } from '../../web/js/conn.js';
import * as realFmt from '../../web/js/wb/syncfmt-web.js';
import {
  openSrvCopy, groupProjects, validPath, isGitName, globMatch, searchPaths, chunksOf, SRV_LIMITS,
} from '../../web/js/wb/srvcopy.js';
import {
  srvFlagText, srvStatusText, srvWaitText, SRV_TOOBIG_TEXT, SRV_TOOMANY_TEXT, SRV_CASE_TEXT, SRV_HELD_TEXT, SRV_WAIT_WHY,
  SRV_WAIT_OTHER,
} from '../../web/js/wb/alwayson.js';

const K = 'K1';
const CHUNK = 65536;
const WS = '0123456789abcdef';
const enc = new TextEncoder();
const dec = new TextDecoder();
const sha256 = (b) => createHash('sha256').update(b).digest('hex');
const tag32 = (s) => sha256(s).slice(0, 32);
const gitOid = (bytes) => createHash('sha1').update(`blob ${bytes.length}\0`).update(bytes).digest('hex');
const T1 = tag32('tree one');
const T2 = tag32('tree two');

/* ------------------------------------------------------------------ fakes */

const fmt = {
  async vaultTag(k, label) { return tag32(`${k}\n${label}`); },
  parseRef(tag, raw) { return { ...raw, body: new Uint8Array(Buffer.from(raw.body, 'base64url')) }; },
  async openVaultJson(k, ref) {
    if (k !== K) throw Object.assign(new Error('wrong key'), { code: 'E_SYNC_KEY' });
    return JSON.parse(dec.decode(ref.body));
  },
  async planBlob(k, o, size, chunk) {
    const n = Math.max(1, Math.ceil(size / chunk));
    return { o, size, chunk, ids: Array.from({ length: n }, (_, i) => tag32(`obj\n${o}\n${i}`)) };
  },
  async openBlob(k, plan, get) {
    const parts = [];
    for (let i = 0; i < plan.ids.length; i++) parts.push(Buffer.from(await get(i)));
    return new Uint8Array(Buffer.concat(parts));
  },
  async sealChunk(k, plan, i, raw) { return new Uint8Array(raw); },
  async blobOid(bytes) { return gitOid(bytes); },
  async sha256hex(bytes) { return sha256(bytes); },
  async sealVault(k, tag, bytes) {
    if (bytes.length > 65536) throw Object.assign(new Error('too big'), { code: 'E_TOOBIG' });
    return new Uint8Array(bytes);
  },
  b64urlEncode(b) { return Buffer.from(b).toString('base64url'); },
};

function makeClock(start = Date.UTC(2026, 11, 25, 10, 0, 0)) {
  let t = start;
  const timers = [];
  const clock = {
    now: () => t,
    setTimer(fn, ms) { const x = { at: t + Math.max(0, ms), fn, off: false }; timers.push(x); return () => { x.off = true; }; },
    async advance(ms) {
      const end = t + ms;
      for (;;) {
        const due = timers.filter((x) => !x.off && x.at <= end).sort((a, b) => a.at - b.at)[0];
        if (!due) break;
        t = Math.max(t, due.at);
        due.off = true;
        due.fn();
        await settle();
      }
      t = end;
      await settle();
    },
  };
  return clock;
}
const settle = async () => { for (let i = 0; i < 30; i++) await new Promise((resolve) => { setImmediate(resolve); }); };

function makeRelay(clock) {
  const refs = new Map();
  const objs = new Map();
  const calls = [];
  const st = { epoch: 'E1', gen: 1, machines: [], failPut: null, lieHave: false, bodies: [] };
  const etagNow = () => `"${st.epoch}.${st.gen}"`;
  const err = (code, data) => new RpcError(code, 'sync', code, data);
  function put(tag, bytes, dev, ids = []) {
    const cur = refs.get(tag);
    refs.set(tag, { tag, ver: (cur ? cur.ver : 0) + 1, at: clock.now(), dev, body: bytes, objs: ids });
    st.gen++;
  }
  const net = {
    async vault({ etag } = {}) {
      calls.push('vault');
      if (etag && etag === etagNow()) return { status: 304, etag };
      return {
        status: 200, etag: etagNow(),
        body: {
          ok: true, epoch: st.epoch, gen: st.gen, web: 1,
          refs: [...refs.values()].map((r) => ({ tag: r.tag, ver: r.ver, at: r.at, dev: r.dev, bytes: r.body.length })),
          machines: st.machines.map((m) => ({ ...m })),
        },
      };
    },
    async ref(tag) {
      calls.push('ref');
      const r = refs.get(tag);
      if (!r) throw err('E_NOREF');
      return { tag: r.tag, ver: r.ver, at: r.at, dev: r.dev, body: new Uint8Array(r.body), objs: r.objs };
    },
    async putRef(tag, { expect, body, objs: ids }) {
      calls.push(`putRef:${expect}`);
      if (st.failPut) { const f = st.failPut; st.failPut = null; throw f; }
      const cur = refs.get(tag);
      const ver = cur ? cur.ver : 0;
      if (expect !== ver) throw err('E_STALE', { ver });
      const missing = ids.filter((id) => !objs.has(id));
      if (missing.length) throw err('E_MISSING', { missing });
      const bytes = new Uint8Array(Buffer.from(body, 'base64url'));
      put(tag, bytes, 'WEBDEV', ids);
      st.bodies.push(JSON.parse(dec.decode(bytes)));
      return { ver: ver + 1 };
    },
    async obj(id) {
      calls.push('obj');
      const b = objs.get(id);
      if (!b) throw err('E_NOREF');
      return new Uint8Array(b);
    },
    async putObj(id, bytes) { calls.push('putObj'); objs.set(id, new Uint8Array(bytes)); },
    async have(ids) { calls.push('have'); return { missing: st.lieHave ? [] : ids.filter((id) => !objs.has(id)) }; },
  };
  return { refs, objs, calls, st, net, put, del(tag) { refs.delete(tag); st.gen++; } };
}

function memDb() {
  const KP = { key: 'slot', cred: 'origin', meta: 'k', seen: 'tag', refs: 'tag', objs: 'id', edits: ['tree', 'path'], buffers: ['wk', 'path'] };
  const stores = new Map(Object.keys(KP).map((k) => [k, new Map()]));
  const norm = (k) => (Array.isArray(k) ? JSON.stringify(k) : k);
  const keyOf = (s, v) => (Array.isArray(KP[s]) ? JSON.stringify(KP[s].map((p) => v[p])) : v[KP[s]]);
  return {
    stores,
    async get(s, k) { const v = stores.get(s).get(norm(k)); return v === undefined ? null : structuredClone(v); },
    async put(s, v) { stores.get(s).set(keyOf(s, v), structuredClone(v)); },
    async del(s, k) { stores.get(s).delete(norm(k)); },
    async all(s) { return [...stores.get(s).values()].map((v) => structuredClone(v)); },
    async clear(list) { for (const s of list) stores.get(s).clear(); },
  };
}

/** A computer writing its tree and webidx refs, as C3/C4 describe them. */
function makePc(relay, clock, { id = 'PC1', name = 'WINDOWS-PC', dev = 'DEVPC' } = {}) {
  const pc = { id, name, dev, idxN: 0 };
  relay.st.machines.push({ machineId: id, online: false, lastSeen: clock.now() - 60000, dev });
  async function putBlob(o, bytes) {
    const plan = await fmt.planBlob(K, o, bytes.length, CHUNK);
    plan.ids.forEach((oid, i) => relay.objs.set(oid, bytes.subarray(i * CHUNK, (i + 1) * CHUNK)));
  }
  pc.tree = async (tag, files, { n = 1, overlay = [], at = clock.now(), name: pname = 'app', top = 'C:\\src\\app' } = {}) => {
    const man = [];
    for (const [p, v] of Object.entries(files)) {
      if (typeof v === 'string') {
        const b = enc.encode(v);
        const oid = gitOid(b);
        await putBlob(oid, b);
        man.push([p, '100644', oid, b.length, 'k']);
      } else man.push([p, '100644', 'f'.repeat(40), 5000000, v.flag]);
    }
    const mb = enc.encode(JSON.stringify({ v: 1, files: man }));
    const mo = `manifest:${sha256(mb)}`;
    await putBlob(mo, mb);
    const root = {
      v: 1, kind: 'tree', n, at, changed: at, machine: { id, name },
      repo: { name: pname, hash: 'sha1', tags: ['rt1'], remote: '', top, ws: WS, key: 'k1' },
      branch: 'main', head: '1'.repeat(40), treeOid: '2'.repeat(40), chunk: CHUNK,
      base: { o: mo, size: mb.length, files: man.length, kept: man.length, bytes: 0 }, overlay: { files: overlay }, state: 'ok',
    };
    relay.put(tag, enc.encode(JSON.stringify(root)), dev);
  };
  pc.index = async ({ projects = [], acks = [], on = true, n = null, devOf = dev, machineId = id } = {}) => {
    pc.idxN = n === null ? pc.idxN + 1 : n;
    const body = { v: 1, kind: 'webidx', n: pc.idxN, at: clock.now(), on, machine: { id: machineId, name, os: 'win32' }, budget: {}, projects, acks };
    relay.put(await fmt.vaultTag(K, `webidx\n${id}`), enc.encode(JSON.stringify(body)), devOf);
  };
  pc.project = (tag, extra = {}) => ({
    key: 'k1', tag, name: 'app', remote: '', tags: ['rt1'], ws: WS, top: 'C:\\src\\app', branch: 'main', head: '1'.repeat(40),
    changed: clock.now(), at: clock.now(), ver: relay.refs.has(tag) ? relay.refs.get(tag).ver : 0, n: 1, files: 3, kept: 2, bytes: 0, state: 'ok', links: [], ...extra,
  });
  return pc;
}

const FILES = { 'a.txt': 'hello\n', 'src/b.js': 'let b = 1;\n', 'big.bin': { flag: 'binary' } };

async function setup({ visible = () => true, files = FILES } = {}) {
  const clock = makeClock();
  const relay = makeRelay(clock);
  const db = memDb();
  const pc = makePc(relay, clock);
  await pc.tree(T1, files);
  await pc.index({ projects: [pc.project(T1)] });
  const keys = {
    key: async () => K,
    credential: async () => ({ machineId: 'web_1', name: 'Test browser' }),
    state: () => ({ state: 'ready', machineId: 'web_1' }),
    observe: async () => {},
    onChange: () => () => {},
  };
  const copy = openSrvCopy({ keys, db, fmt, net: relay.net, now: clock.now, setTimer: clock.setTimer, visible });
  const wtag = await fmt.vaultTag(K, `webedits\nweb_1\n${T1}`);
  return { clock, relay, db, pc, keys, copy, wtag };
}
const text = (r) => dec.decode(r.bytes);
const code = (c, msg) => (err) => { assert.equal(err.code, c); if (msg) assert.equal(err.message, msg); return true; };

/* ------------------------------------------------------------------ pure helpers */

test('srvcopy: paths, globs and object counts', () => {
  assert.ok(validPath('src/a.js'));
  for (const p of ['', '/a', 'a\\b', 'a//b', './a', 'a/../b', '.git/config', 'x/.GIT/y', 'a\u0001b']) assert.equal(validPath(p), false, p);
  // syncfmt::is_git_name (the computers refuse the whole webedits body for one such path).
  for (const p of ['.git.', '.git ', '.GIT. .', 'git~1', 'GIT~12', 'a/git~3/b', '.g\u200cit', '\ufeff.git', '.gi\u202et/x', `a/${'x'.repeat(4095)}`]) {
    assert.equal(validPath(p), false, JSON.stringify(p));
  }
  for (const p of ['.gitignore', 'x.git', 'git~', 'git~a', 'git~1a', '...', '.github/workflows/ci.yml', 'my.git.d/a']) assert.ok(validPath(p), p);
  assert.ok(isGitName('.Git..') && !isGitName('git'));
  assert.ok(globMatch('*.js', 'a.js'));
  assert.equal(globMatch('*.js', 'src/a.js'), false, '* never crosses /');
  assert.ok(globMatch('a?c', 'abc'));
  assert.ok(globMatch('[a-c]x', 'bx'));
  assert.equal(globMatch('[!a-c]x', 'bx'), false);
  assert.deepEqual(searchPaths(['src/app.js', 'src/lib/util.js', 'node_modules/x/app.js', 'README.md'], 'app'), ['src/app.js']);
  assert.deepEqual(searchPaths(['a/src/lib.js', 'lib.js'], 'src/lib'), ['a/src/lib.js'], 'with a /: trailing whole segments');
  assert.equal(chunksOf(0, CHUNK), 1);
  assert.equal(chunksOf(CHUNK + 1, CHUNK), 2);
});

test('srvcopy: projects are grouped by links, else by tags[0] and name; never two of one machine', () => {
  const e = (tag, machine, extra = {}) => ({ tag: tag32(tag), machine: { id: machine }, name: 'app', tags: ['rt1'], ws: `${machine}ws`, changed: 1, links: [], ...extra });
  const groups = groupProjects([
    e('pc-app', 'PC', { changed: 10, links: [{ machine: 'MAC', ws: 'MACws' }] }),
    e('mac-app', 'MAC', { changed: 20, name: 'renamed', tags: ['other'] }),
    e('pc-app2', 'PC', { changed: 5, ws: 'PCws2' }), // same name and tag, same machine: its own group
    e('lib', 'PC', { changed: 30, name: 'lib', tags: ['rt9'], ws: 'PCws3' }),
  ]);
  assert.equal(groups.length, 3);
  assert.deepEqual(groups.map((g) => g.name), ['lib', 'renamed', 'app']);
  const linked = groups[1];
  assert.deepEqual(linked.members.map((m) => m.machine.id), ['MAC', 'PC'], 'newest first in the group');
  assert.equal(linked.id, `g:${[tag32('pc-app'), tag32('mac-app')].sort()[0]}`);
  const byName = groupProjects([e('x1', 'PC'), e('x2', 'MAC')]);
  assert.equal(byName.length, 1, 'same tags[0] and name across machines');
});

/* ------------------------------------------------------------------ reading */

test('srvcopy: the webidx of a machine counts only with its dev and its own machine id', async () => {
  const { copy, pc, relay } = await setup();
  await copy.refresh();
  assert.equal(copy.web, true);
  assert.equal(copy.projects().length, 1);
  assert.equal(copy.projects()[0].members[0].machine.name, 'WINDOWS-PC');
  await pc.index({ projects: [pc.project(T1)], devOf: 'SOMEONE-ELSE' });
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'a ref written by another device is ignored');
  await pc.index({ projects: [pc.project(T1)], machineId: 'PC2' });
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'a body that names another machine is ignored');
  await pc.index({ projects: [pc.project(T1)] });
  relay.st.machines[0].dev = 'NEWDEV';
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'the machine has another device now');
});

test('srvcopy: GET /vault 304 makes no other request', async () => {
  const { copy, relay } = await setup();
  await copy.refresh();
  await copy.open(copy.projects()[0].id);
  assert.equal((await copy.read(T1, 'a.txt')).bytes.length, 6);
  const before = relay.calls.length;
  await copy.refresh();
  assert.deepEqual(relay.calls.slice(before), ['vault']);
  assert.equal((await copy.read(T1, 'a.txt')).bytes.length, 6);
  assert.deepEqual(relay.calls.slice(before), ['vault'], 'cached refs and objects are used again');
});

test('srvcopy: the working view reads the manifest, the overlay and placeholders', async () => {
  const { copy, pc } = await setup();
  const b = enc.encode('saved on disk\n');
  await pc.tree(T1, FILES, { overlay: [['a.txt', 'put', '100644', gitOid(b), b.length, 'k'], ['src/b.js', 'delete']] });
  await pc.index({ projects: [pc.project(T1)] });
  await copy.refresh();
  const g = copy.projects()[0];
  const o = await copy.open(g.id);
  assert.equal(o.tag, T1);
  assert.equal(o.tree.top, 'C:\\src\\app');
  assert.equal(o.tree.name, 'app');
  const v = await copy.view(T1);
  assert.deepEqual([...v.files.keys()].sort(), ['a.txt', 'big.bin']);
  assert.deepEqual([...v.dirs.get('').entries()].sort(), [['a.txt', 'file'], ['big.bin', 'file']]);
  await assert.rejects(copy.read(T1, 'big.bin'), code('E_NOTTEXT', srvFlagText('binary')));
  await assert.rejects(copy.read(T1, 'nope.txt'), code('E_NOTFOUND'));
  assert.equal(text(await copy.readHead(T1, 'a.txt')), 'hello\n', 'HEAD is the manifest');
  assert.equal((await copy.head(T1)).has('src/b.js'), true);
});

test('srvcopy: a tree older than its webidx entry, or a webidx lower than one seen, is "old"', async () => {
  const { copy, pc } = await setup();
  await pc.index({ projects: [pc.project(T1, { n: 2 })] });
  await copy.refresh();
  assert.equal((await copy.tree(T1)).old, true, 'root n 1 < entry n 2');
  const s2 = await setup();
  await s2.pc.index({ projects: [s2.pc.project(T1)], n: 5 });
  await s2.copy.refresh();
  assert.equal((await s2.copy.tree(T1)).old, false);
  await s2.pc.index({ projects: [s2.pc.project(T1)], n: 3 });
  await s2.copy.refresh();
  assert.equal((await s2.copy.tree(T1)).old, true, 'the server sent a lower n than seen');
});

/* ------------------------------------------------------------------ edits */

test('srvcopy: a save goes up 2 s after the last one, as one webedits body (C5)', async () => {
  const { copy, relay, clock, wtag } = await setup();
  await copy.refresh();
  await copy.open(copy.projects()[0].id);
  const nb = enc.encode('hello world\n');
  await copy.edits.put(T1, 'a.txt', nb);
  assert.equal(copy.edits.status(T1).state, 'uploading');
  assert.equal(copy.edits.pending(T1), 1);
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello world\n', 'the view has the edit at once');
  await clock.advance(1999);
  assert.ok(!relay.calls.some((c) => c.startsWith('putRef')), 'not before 2 s');
  const t0 = clock.now() + 1;
  await clock.advance(1);
  assert.deepEqual(relay.calls.filter((c) => c === 'have' || c === 'putObj' || c.startsWith('putRef')), ['have', 'putObj', 'putRef:0']);
  const body = relay.st.bodies[0];
  assert.equal(body.v, 1);
  assert.equal(body.kind, 'webedits');
  assert.ok(body.seq >= t0, 'seq = max(last + 1, now)');
  assert.deepEqual(body.stream, { machine: 'web_1', name: 'Test browser', wt: T1.slice(0, 16), branch: 'main', head: '1'.repeat(40) });
  assert.deepEqual(body.repo, { hash: 'sha1' });
  assert.deepEqual(body.target, { tree: T1, machine: 'PC1', ws: WS, tags: ['rt1'], key: 'k1', n: 1 });
  const ob = enc.encode('hello\n');
  const plan = await fmt.planBlob(K, gitOid(nb), nb.length, CHUNK);
  const bplan = await fmt.planBlob(K, gitOid(ob), ob.length, CHUNK);
  assert.deepEqual(body.files, [{
    path: 'a.txt', op: 'put', mode: '100644', oid: gitOid(nb), size: nb.length, chunk: CHUNK, objs: plan.ids,
    base: { oid: gitOid(ob), size: ob.length, objs: bplan.ids },
  }]);
  assert.ok(relay.refs.has(wtag), 'one ref per tree: webedits\\n<web id>\\n<tree>');
  const st = copy.edits.status(T1);
  assert.equal(st.state, 'waiting');
  assert.deepEqual(st.waitFor, ['WINDOWS-PC']);
});

test('srvcopy: at least 10 s between PUTs; seq never goes back', async () => {
  const { copy, relay, clock, db, wtag } = await setup();
  await copy.refresh();
  await copy.edits.put(T1, 'a.txt', enc.encode('one\n'));
  await clock.advance(2000);
  assert.equal(relay.st.bodies.length, 1);
  const seq1 = relay.st.bodies[0].seq;
  assert.equal((await db.get('meta', `seq\n${wtag}`)).v, seq1);
  await db.put('meta', { k: `seq\n${wtag}`, v: clock.now() + 500000 });
  await copy.edits.put(T1, 'a.txt', enc.encode('two\n'));
  await clock.advance(5000);
  assert.equal(relay.st.bodies.length, 1, 'not within 10 s of the last PUT');
  await clock.advance(5100);
  assert.equal(relay.st.bodies.length, 2);
  assert.ok(relay.calls.includes('putRef:1'), 'expect = the last ver');
  const b2 = relay.st.bodies[1];
  assert.ok(b2.seq > seq1);
  assert.equal(b2.seq, (await db.get('meta', `seq\n${wtag}`)).v);
  assert.ok(b2.seq >= clock.now() + 500000 - 10100, 'last + 1 when it is ahead of the clock');
});

test('srvcopy: E_STALE ver 0 (the computer took it): read the acks, then PUT with expect 0', async () => {
  const { copy, relay, clock, wtag } = await setup();
  await copy.refresh();
  await copy.edits.put(T1, 'a.txt', enc.encode('one\n'));
  await clock.advance(2000);
  relay.del(wtag);
  await copy.edits.put(T1, 'src/b.js', enc.encode('let b = 2;\n'));
  await clock.advance(10000);
  const puts = relay.calls.filter((c) => c.startsWith('putRef') || c === 'vault');
  assert.deepEqual(puts.slice(-3), ['putRef:1', 'vault', 'putRef:0']);
  assert.equal(relay.st.bodies.length, 2);
  assert.deepEqual(relay.st.bodies[1].files.map((f) => f.path).sort(), ['a.txt', 'src/b.js'], 'what was sent and not acked goes again');
});

test('srvcopy: E_MISSING uploads those objects and tries once more', async () => {
  const { copy, relay, clock } = await setup();
  await copy.refresh();
  relay.st.lieHave = true;
  await copy.edits.put(T1, 'a.txt', enc.encode('new text\n'));
  await clock.advance(2000);
  assert.deepEqual(relay.calls.filter((c) => c === 'have' || c === 'putObj' || c.startsWith('putRef')), ['have', 'putRef:0', 'putObj', 'have', 'putRef:0']);
  assert.equal(copy.edits.status(T1).state, 'waiting');
});

test('srvcopy: 507 and 429 keep the edits in this browser and try later', async () => {
  const { copy, relay, clock } = await setup();
  await copy.refresh();
  relay.st.failPut = new RpcError('full', 'sync', 'E_FULL', { web: true });
  await copy.edits.put(T1, 'a.txt', enc.encode('x\n'));
  await clock.advance(2000);
  let st = copy.edits.status(T1);
  assert.equal(st.state, 'full');
  assert.equal(st.local, 1);
  await clock.advance(SRV_LIMITS.FULL_RETRY_MS);
  assert.equal(copy.edits.status(T1).state, 'waiting', 'sent on the next try');
  relay.st.failPut = new RpcError('slow down', 'sync', 'E_RATE');
  await copy.edits.put(T1, 'src/b.js', enc.encode('y\n'));
  await clock.advance(10000);
  st = copy.edits.status(T1);
  assert.equal(st.state, 'local');
  assert.equal(st.local, 1);
});

test('srvcopy: edit shapes: delete, rename, empty folders, placeholders, case and caps', async () => {
  const { copy, relay, clock } = await setup();
  await copy.refresh();
  await copy.edits.rename(T1, 'src/b.js', 'src/c.js');
  await copy.edits.del(T1, 'a.txt');
  await copy.edits.mkdir(T1, 'empty');
  let v = await copy.view(T1);
  assert.deepEqual([...v.files.keys()].sort(), ['big.bin', 'src/c.js']);
  assert.equal(v.dirs.has('empty'), true);
  await assert.rejects(copy.edits.put(T1, 'big.bin', enc.encode('x')), code('E_NOTTEXT', srvFlagText('binary')));
  await assert.rejects(copy.edits.rename(T1, 'big.bin', 'b2.bin'), code('E_NOTTEXT'));
  await assert.rejects(copy.edits.del(T1, 'big.bin'), code('E_NOTTEXT'));
  await assert.rejects(copy.edits.put(T1, 'SRC/C.js', enc.encode('x')), code('E_EXISTS', SRV_CASE_TEXT));
  await assert.rejects(copy.edits.rename(T1, 'src/c.js', 'src/C.js'), code('E_EXISTS', SRV_CASE_TEXT));
  await assert.rejects(copy.edits.put(T1, 'huge.txt', new Uint8Array(SRV_LIMITS.MAX_TEXT + 1)), code('E_TOOBIG', SRV_TOOBIG_TEXT));
  await assert.rejects(copy.edits.put(T1, '.git/config', enc.encode('x')), code('E_BADPATH'));
  await clock.advance(2000);
  const body = relay.st.bodies[0];
  const ob = enc.encode('hello\n');
  const bb = enc.encode('let b = 1;\n');
  const del = body.files.find((f) => f.op === 'delete');
  assert.deepEqual(del, { path: 'a.txt', op: 'delete', chunk: CHUNK, base: { oid: gitOid(ob), size: ob.length, objs: (await fmt.planBlob(K, gitOid(ob), ob.length, CHUNK)).ids } });
  const ren = body.files.find((f) => f.op === 'rename');
  const bids = (await fmt.planBlob(K, gitOid(bb), bb.length, CHUNK)).ids;
  assert.deepEqual(ren, {
    path: 'src/c.js', op: 'rename', orig: 'src/b.js', mode: '100644', oid: gitOid(bb), size: bb.length, chunk: CHUNK, objs: bids,
    base: { oid: gitOid(bb), size: bb.length, objs: bids },
  });
  assert.equal(body.files.length, 2, 'an empty folder stays in this browser');
  // A new file saved back to nothing before it was sent: nothing to send.
  await copy.edits.put(T1, 'tmp.txt', enc.encode('t'));
  await copy.edits.del(T1, 'tmp.txt');
  assert.equal((await copy.edits.list(T1)).some((r) => r.path === 'tmp.txt'), false);
  // At most 128 unsent changes in one project.
  const s2 = await setup();
  await s2.copy.refresh();
  for (let i = 0; i < SRV_LIMITS.MAX_FILES; i++) await s2.copy.edits.put(T1, `n/f${i}.txt`, enc.encode(String(i)));
  await assert.rejects(s2.copy.edits.put(T1, 'n/one-more.txt', enc.encode('x')), code('E_TOOMANY', SRV_TOOMANY_TEXT));
  await s2.copy.edits.put(T1, 'n/f1.txt', enc.encode('changed again'));
  assert.equal(s2.copy.edits.pending(T1), SRV_LIMITS.MAX_FILES, 'a file already pending can change');
  await s2.clock.advance(2000);
  assert.ok(s2.relay.st.bodies[0].files.length <= SRV_LIMITS.MAX_FILES);
  v = null;
});

/* ------------------------------------------------------------------ acks */

test('srvcopy: an ack with the same oid and a final how marks the edit done; the view keeps it', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  await copy.open(copy.projects()[0].id);
  const nb = enc.encode('hello world\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await clock.advance(2000);
  const seq = relay.st.bodies[0].seq;
  const events = [];
  copy.on('edits', (p) => events.push(p));
  await clock.advance(1000);
  // A "waiting" ack keeps it pending, with its reason.
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq, at: clock.now(), done: false, files: [{ path: 'a.txt', how: 'waiting', why: 'missing' }] }] });
  await copy.refresh();
  let st = copy.edits.status(T1);
  assert.equal(st.state, 'waiting');
  assert.equal(st.waiting, 1);
  await clock.advance(1000);
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq, at: clock.now(), done: true, files: [{ path: 'a.txt', how: 'saved', oid: gitOid(nb) }] }] });
  await copy.refresh();
  st = copy.edits.status(T1);
  assert.equal(st.state, 'applied');
  assert.equal(st.by, 'WINDOWS-PC');
  assert.equal(copy.edits.pending(T1), 0);
  const ev = events.find((e) => e.done);
  assert.deepEqual(ev.done.map((d) => [d.path, d.how, d.by]), [['a.txt', 'saved', 'WINDOWS-PC']]);
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello world\n', 'shown until the computer puts the tree again');
  // The computer puts the tree with the change: it comes from the tree now.
  await clock.advance(1000);
  await pc.tree(T1, { ...FILES, 'a.txt': 'hello world\n' });
  await pc.index({ projects: [pc.project(T1)] });
  await copy.refresh();
  const r = await copy.read(T1, 'a.txt');
  assert.equal(text(r), 'hello world\n');
  assert.equal(r.layer, 'tree');
  // An ack of another oid (an older text) does not finish a newer one.
  await copy.edits.put(T1, 'src/b.js', enc.encode('v1'));
  await clock.advance(10000);
  const seq2 = relay.st.bodies.at(-1).seq;
  await copy.edits.put(T1, 'src/b.js', enc.encode('v2'));
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq: seq2, at: clock.now() + 1, done: true, files: [{ path: 'src/b.js', how: 'saved', oid: gitOid(enc.encode('v1')) }] }] });
  await copy.refresh();
  assert.equal(copy.edits.pending(T1), 1, 'v2 is still to be sent');
  await clock.advance(10000);
  const last = relay.st.bodies.at(-1).files.find((f) => f.path === 'src/b.js');
  assert.equal(last.oid, gitOid(enc.encode('v2')));
  assert.equal(last.base.oid, gitOid(enc.encode('v1')), 'the computer has v1 now: it is the base');
});

test('srvcopy: "kept both" puts this browser\'s text in the copy file of the view', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  const nb = enc.encode('mine\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await clock.advance(2000);
  await clock.advance(1000);
  const cp = 'a (website 2026-12-25 1000).txt';
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq: relay.st.bodies[0].seq, at: clock.now(), done: true, files: [{ path: 'a.txt', how: 'copy', oid: gitOid(nb), copy: cp }] }] });
  await copy.refresh();
  assert.equal(copy.edits.status(T1).state, 'applied');
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello\n', 'theirs stays');
  assert.equal(text(await copy.read(T1, cp)), 'mine\n');
});

test('srvcopy: the ref is gone with no ack: after 2 min, done when the tree has the same oid, else sent again', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  const nb = enc.encode('applied\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await copy.edits.put(T1, 'src/b.js', enc.encode('lost\n'));
  await clock.advance(2000);
  relay.del(wtag);
  await clock.advance(1000);
  await pc.tree(T1, { ...FILES, 'a.txt': 'applied\n' });
  await pc.index({ projects: [pc.project(T1)] });
  await copy.refresh();
  assert.equal(copy.edits.status(T1).state, 'waiting', 'not before 2 min');
  await clock.advance(SRV_LIMITS.FALLBACK_MS + 1000);
  await copy.refresh();
  const recs = await copy.edits.list(T1);
  assert.equal(recs.find((r) => r.path === 'a.txt').state, 'done');
  const b = recs.find((r) => r.path === 'src/b.js');
  assert.ok(b.state === 'local' || b.state === 'sent', 'the other one is sent again');
  await clock.advance(10000);
  assert.ok(relay.st.bodies.at(-1).files.some((f) => f.path === 'src/b.js'));
});

test('srvcopy: a ref gone long after its body went up was applied (its ack is gone too): done, never sent twice', async () => {
  for (const reset of [false, true]) {
    const { copy, relay, clock, db, keys, wtag } = await setup();
    await copy.refresh();
    await copy.edits.put(T1, 'a.txt', enc.encode('mine\n'));
    await clock.advance(2000);
    assert.equal(relay.st.bodies.length, 1);
    // The tab is closed. Weeks later the computer applies it (a copy file, say), acks it, deletes the ref,
    // and drops the ack after 30 days; then the website is opened again.
    copy.dispose();
    relay.del(wtag);
    if (reset) relay.st.epoch = 'E2'; // the vault was reset instead: the ref went unread
    await clock.advance(SRV_LIMITS.SENT_OLD_MS + 1000);
    const again = openSrvCopy({ keys, db, fmt, net: relay.net, now: clock.now, setTimer: clock.setTimer, visible: () => true });
    await again.refresh();
    await clock.advance(SRV_LIMITS.FALLBACK_MS + 1000);
    await again.refresh();
    await clock.advance(20000);
    const r = (await again.edits.list(T1)).find((x) => x.path === 'a.txt');
    if (reset) {
      assert.equal(relay.st.bodies.length, 2, 'a new epoch: sent again');
      assert.equal(r.state, 'sent');
    } else {
      assert.equal(r.state, 'done');
      assert.equal(relay.st.bodies.length, 1, 'not sent a second time');
    }
    again.dispose();
  }
});

test('srvcopy: a record left out of the newest body is sent again when the ref goes, however long ago it went up', async () => {
  const { copy, relay, clock, db, keys, wtag } = await setup();
  await copy.refresh();
  await copy.edits.put(T1, 'a.txt', enc.encode('mine\n'));
  await clock.advance(2000);
  await copy.edits.put(T1, 'src/b.js', enc.encode('two\n'));
  await clock.advance(10000);
  assert.equal(relay.st.bodies.length, 2);
  const first = relay.st.bodies[0].seq;
  copy.dispose();
  // a.txt did not fit in the second body (256 ids, say): its record is still of the first one, and the ref
  // the computer applied and deleted (the second body) never had it.
  const k = JSON.stringify([T1, 'a.txt']);
  const rec = db.stores.get('edits').get(k);
  db.stores.get('edits').set(k, { ...rec, sentSeq: first });
  relay.del(wtag);
  await clock.advance(SRV_LIMITS.SENT_OLD_MS + 1000);
  const again = openSrvCopy({ keys, db, fmt, net: relay.net, now: clock.now, setTimer: clock.setTimer, visible: () => true });
  await again.refresh();
  await clock.advance(SRV_LIMITS.FALLBACK_MS + 1000);
  await again.refresh();
  await clock.advance(20000);
  const recs = await again.edits.list(T1);
  assert.equal(recs.find((x) => x.path === 'src/b.js').state, 'done', 'in the newest body: applied');
  assert.equal(recs.find((x) => x.path === 'a.txt').state, 'sent', 'left out of it: sent again');
  assert.equal(relay.st.bodies.length, 3);
  assert.deepEqual(relay.st.bodies[2].files.map((f) => f.path), ['a.txt']);
  again.dispose();
});

test('srvcopy: a rename keeps the text, so it can go up after the relay lost the tree\'s objects of the file', async () => {
  const { copy, relay, clock } = await setup();
  await copy.refresh();
  await copy.edits.rename(T1, 'src/b.js', 'src/c.js');
  const bb = enc.encode('let b = 1;\n');
  const ids = (await fmt.planBlob(K, gitOid(bb), bb.length, CHUNK)).ids;
  for (const id of ids) relay.objs.delete(id); // swept: the computer wrote 10 newer trees meanwhile
  await clock.advance(2000);
  assert.equal(relay.st.bodies.length, 1);
  assert.deepEqual(relay.st.bodies[0].files.find((f) => f.op === 'rename').objs, ids);
  assert.ok(ids.every((id) => relay.objs.has(id)), 'put again from the text kept with the rename');
  assert.equal(copy.edits.status(T1).state, 'waiting');
  // Without the text here (the objects were gone before the rename): that rename waits, the other edits go.
  const s2 = await setup();
  await s2.copy.refresh();
  for (const id of ids) s2.relay.objs.delete(id);
  await s2.copy.edits.rename(T1, 'src/b.js', 'src/c.js');
  await s2.copy.edits.put(T1, 'a.txt', enc.encode('new\n'));
  await s2.clock.advance(2000);
  assert.deepEqual(s2.relay.st.bodies.map((b) => b.files.map((f) => f.path)), [['a.txt']]);
  assert.equal((await s2.copy.edits.list(T1)).find((x) => x.path === 'src/c.js').state, 'local');
  await s2.clock.advance(20000);
  assert.equal(s2.relay.st.bodies.length, 1, 'no body every 10 s for it');
  // A folder: only the texts this browser holds go with it (up to 128 files are not downloaded for that).
  const s3 = await setup({ files: { ...FILES, 'src/d.js': 'let d = 2;\n' } });
  await s3.copy.refresh();
  await s3.copy.read(T1, 'a.txt'); // the tree is read
  const gets = () => s3.relay.calls.filter((c) => c === 'obj').length;
  const before = gets();
  await s3.copy.edits.rename(T1, 'src', 'lib');
  assert.equal(gets(), before, 'nothing fetched');
  assert.equal((await s3.copy.edits.list(T1)).find((x) => x.path === 'lib/b.js').op, 'rename');
});

test('srvcopy: a save waiting for its send is unsent; a hidden page sends it at once, 10 s after the last PUT at the earliest', async () => {
  const { copy, relay, clock } = await setup();
  await copy.refresh();
  assert.equal(copy.edits.unsent(), false);
  await copy.edits.put(T1, 'a.txt', enc.encode('one\n'));
  assert.equal(copy.edits.unsent(), true, 'it waits 2 s');
  copy.edits.hurry();
  await clock.advance(0);
  assert.equal(relay.st.bodies.length, 1, 'hidden: sent at once');
  assert.equal(copy.edits.unsent(), false);
  await copy.edits.put(T1, 'a.txt', enc.encode('two\n'));
  copy.edits.hurry();
  await clock.advance(5000);
  assert.equal(relay.st.bodies.length, 1, 'not within 10 s of the last PUT');
  assert.equal(copy.edits.unsent(), true);
  await clock.advance(5000);
  assert.equal(relay.st.bodies.length, 2);
  // A retry after a failure is not hurried and does not hold the page.
  relay.st.failPut = new RpcError('full', 'sync', 'E_FULL', { web: true });
  await copy.edits.put(T1, 'a.txt', enc.encode('three\n'));
  await clock.advance(10000);
  assert.equal(copy.edits.status(T1).state, 'full');
  assert.equal(copy.edits.unsent(), false);
  copy.edits.hurry();
  await clock.advance(1000);
  assert.equal(relay.st.bodies.length, 2);
  // Nothing to send (a new text saved back to the tree's before it went): no reason to ask.
  const s2 = await setup();
  await s2.copy.refresh();
  await s2.copy.edits.put(T1, 'a.txt', enc.encode('new\n'));
  await s2.copy.edits.put(T1, 'a.txt', enc.encode('hello\n'));
  assert.equal(s2.copy.edits.pending(T1), 0);
  assert.equal(s2.copy.edits.unsent(), false, 'back to the tree\'s text');
  // Send Changes Now waits out the 10 s after the last PUT with no send timer: the change still counts.
  await s2.copy.edits.put(T1, 'a.txt', enc.encode('again\n'));
  await s2.clock.advance(2000);
  assert.equal(s2.relay.st.bodies.length, 1);
  await s2.clock.advance(6000);
  await s2.copy.edits.put(T1, 'a.txt', enc.encode('more\n'));
  const flushed = s2.copy.edits.flush(T1);
  await s2.clock.advance(0);
  assert.equal(s2.copy.edits.unsent(), true, 'while Send Changes Now waits');
  await s2.clock.advance(5000);
  await flushed;
  assert.equal(s2.relay.st.bodies.length, 2);
  assert.equal(s2.copy.edits.unsent(), false);
});

/* ------------------------------------------------------------------ polling, epoch */

test('srvcopy: polls every 30 s while watched and visible; none while hidden', async () => {
  let shown = true;
  const { copy, relay, clock } = await setup({ visible: () => shown });
  await copy.refresh();
  const off = copy.watch('open');
  const count = () => relay.calls.filter((c) => c === 'vault').length;
  const n0 = count();
  await clock.advance(30000);
  assert.equal(count(), n0 + 1);
  shown = false;
  await clock.advance(95000);
  assert.equal(count(), n0 + 1, 'nothing while the page is hidden');
  shown = true;
  await clock.advance(30000);
  assert.equal(count(), n0 + 2);
  off();
  await clock.advance(120000);
  assert.equal(count(), n0 + 2, 'nothing to wait for: no polling');
});

test('srvcopy: a new relay epoch drops every cached ref and object', async () => {
  const { copy, relay } = await setup();
  await copy.refresh();
  await copy.read(T1, 'a.txt');
  const refsBefore = relay.calls.filter((c) => c === 'ref').length;
  relay.st.epoch = 'E2';
  relay.st.gen++;
  await copy.refresh();
  assert.ok(relay.calls.filter((c) => c === 'ref').length > refsBefore, 'the webidx is read again');
  const objsBefore = relay.calls.filter((c) => c === 'obj').length;
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello\n');
  assert.ok(relay.calls.filter((c) => c === 'obj').length > objsBefore, 'objects are fetched again');
});

test('srvcopy: buffers are kept per window key; shelves need the machine dev', async () => {
  const { copy, relay, pc, clock } = await setup();
  await copy.buffers.put('srv:g1', { path: 'C:\\src\\app\\a.txt', baseHash: 'h1', content: 'unsaved', origin: 'o1', savedAt: 5 });
  assert.deepEqual((await copy.buffers.list('srv:g1')).map((b) => [b.path, b.baseHash, b.origin]), [['C:\\src\\app\\a.txt', 'h1', 'o1']]);
  assert.deepEqual(await copy.buffers.list('srv:other'), []);
  assert.equal((await copy.buffers.get('srv:g1', 'C:\\src\\app\\a.txt')).content, 'unsaved');
  await copy.buffers.drop('srv:g1', 'C:\\src\\app\\a.txt');
  assert.equal(await copy.buffers.get('srv:g1', 'C:\\src\\app\\a.txt'), null);
  const shelfTag = tag32('shelf one');
  relay.put(shelfTag, enc.encode(JSON.stringify({ v: 1, id: 't1', ws: WS, title: 'npm run dev', cwd: 'C:\\src\\app', cols: 80, rows: 24, at: clock.now(), vt: 'ok\r\n' })), pc.dev);
  const sidx = await fmt.vaultTag(K, `shelfidx\n${pc.id}`);
  relay.put(sidx, enc.encode(JSON.stringify({ v: 1, machine: pc.id, at: clock.now(), terms: [{ id: 't1', tag: shelfTag, ws: WS, title: 'npm run dev', cwd: 'C:\\src\\app', cols: 80, rows: 24, at: clock.now() }] })), pc.dev);
  await copy.refresh();
  const sh = await copy.shelves();
  assert.equal(sh.length, 1);
  assert.equal(sh[0].machine.name, 'WINDOWS-PC');
  assert.equal(sh[0].terms[0].title, 'npm run dev');
  assert.equal((await copy.shelfGet(pc.id, shelfTag)).vt, 'ok\r\n');
  relay.put(sidx, enc.encode(JSON.stringify({ v: 1, machine: pc.id, at: clock.now(), terms: [] })), 'ANOTHER');
  await copy.refresh();
  assert.deepEqual(await copy.shelves(), [], 'a shelf index from another device is ignored');
});

/* ------------------------------------------------------------------ review fixes */

test('srvcopy: a file deleted, sent, then made again is not finished by the ack of the delete', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  await copy.edits.del(T1, 'a.txt');
  await clock.advance(2000);
  const seq1 = relay.st.bodies[0].seq;
  assert.equal(relay.st.bodies[0].files[0].op, 'delete');
  const nb = enc.encode('made again\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await clock.advance(1000);
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq: seq1, at: clock.now(), done: true, files: [{ path: 'a.txt', how: 'saved' }] }] });
  await copy.refresh();
  const r = (await copy.edits.list(T1)).find((x) => x.path === 'a.txt');
  assert.equal(r.state, 'local', 'the new file is still to be sent');
  assert.equal(text(await copy.read(T1, 'a.txt')), 'made again\n');
  await clock.advance(10000);
  const last = relay.st.bodies.at(-1).files.find((f) => f.path === 'a.txt');
  assert.equal(last.op, 'put');
  assert.equal(last.oid, gitOid(nb));
  assert.equal(last.base, undefined, 'the computer deleted it: a new file there');
});

test('srvcopy: an ack of an older body with the same text does not finish a later change back to it', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  const A = enc.encode('A\n');
  await copy.edits.put(T1, 'a.txt', A);
  await clock.advance(2000);
  const seqA = relay.st.bodies[0].seq;
  await copy.edits.put(T1, 'a.txt', enc.encode('B\n'));
  await clock.advance(10000);
  await copy.edits.put(T1, 'a.txt', A);
  await clock.advance(10000);
  assert.equal(relay.st.bodies.length, 3);
  const seqA2 = relay.st.bodies[2].seq;
  const ack = (seq) => [{ tag: wtag, seq, at: clock.now(), done: true, files: [{ path: 'a.txt', how: 'saved', oid: gitOid(A) }] }];
  await pc.index({ projects: [pc.project(T1)], acks: ack(seqA) });
  await copy.refresh();
  assert.equal(copy.edits.pending(T1), 1, 'still waiting for the body that has the last A');
  await pc.index({ projects: [pc.project(T1)], acks: ack(seqA2) });
  await copy.refresh();
  assert.equal(copy.edits.pending(T1), 0);
});

test('srvcopy: what does not fit in one body (64 KiB) waits for room, with no PUT every 10 s', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  const names = Array.from({ length: 20 }, (_, i) => `n/${'x'.repeat(3990)}${String(i).padStart(2, '0')}.txt`);
  for (const [i, p] of names.entries()) await copy.edits.put(T1, p, enc.encode(`f${i}\n`));
  await clock.advance(2000);
  assert.equal(relay.st.bodies.length, 1);
  const first = relay.st.bodies[0];
  assert.ok(first.files.length > 0 && first.files.length < names.length, 'cut to fit');
  await clock.advance(60000);
  assert.equal(relay.st.bodies.length, 1, 'the same body is not sent again and again');
  assert.equal(copy.edits.status(T1).local, names.length - first.files.length);
  await pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq: first.seq, at: clock.now(), done: true, files: first.files.map((f) => ({ path: f.path, how: 'saved', oid: f.oid })) }] });
  await copy.refresh();
  await clock.advance(10000);
  assert.equal(relay.st.bodies.length, 2, 'an ack made room');
  assert.deepEqual(relay.st.bodies[1].files.map((f) => f.path), names.slice(first.files.length));
});

test('srvcopy: changes an earlier page kept but did not send go up after the next page reads the vault', async () => {
  const s = await setup();
  await s.copy.refresh();
  await s.copy.edits.put(T1, 'a.txt', enc.encode('typed, then the tab closed\n'));
  s.copy.dispose(); // before the 2 s
  await s.clock.advance(5000);
  assert.equal(s.relay.st.bodies.length, 0);
  const copy2 = openSrvCopy({ keys: s.keys, db: s.db, fmt, net: s.relay.net, now: s.clock.now, setTimer: s.clock.setTimer, visible: () => true });
  assert.equal(await copy2.resume(), true);
  await s.clock.advance(2000);
  assert.equal(s.relay.st.bodies.length, 1);
  assert.equal(s.relay.st.bodies[0].files[0].path, 'a.txt');
  const before = s.relay.calls.length;
  const copy3 = openSrvCopy({ keys: s.keys, db: memDb(), fmt, net: s.relay.net, now: s.clock.now, setTimer: s.clock.setTimer, visible: () => true });
  assert.equal(await copy3.resume(), false);
  assert.equal(s.relay.calls.length, before, 'nothing to send: no vault read');
});

test('srvcopy: a change this browser cannot store is refused (never kept in memory only); case on the way', async () => {
  const { copy, db } = await setup();
  await copy.refresh();
  const put = db.put;
  db.put = async (st, v) => { if (st === 'edits') throw new Error('QuotaExceededError'); return put(st, v); };
  await assert.rejects(copy.edits.put(T1, 'a.txt', enc.encode('kept?\n')), code('E_STORE'));
  assert.equal(copy.edits.pending(T1), 0);
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello\n');
  db.put = put;
  await assert.rejects(copy.edits.put(T1, 'SRC/new.js', enc.encode('x')), code('E_EXISTS', SRV_CASE_TEXT));
});
/* ------------------------------------------------------------------ seam fixes */

test('srvcopy: a project whose last put failed stays readable while its tree is there', async () => {
  const { copy, pc, relay, db } = await setup();
  await pc.index({ projects: [pc.project(T1, { state: 'error', why: 'its HEAD moved: the copy is put after the next start' })] });
  await copy.refresh();
  assert.equal(copy.projects().length, 1, 'state error with a tree (ver > 0) is still listed');
  assert.equal(text(await copy.read(T1, 'a.txt')), 'hello\n');
  assert.equal(db.stores.get('meta').has('objBytes'), false, 'vaultdb.js trims the object cache; no count of its own');
  await pc.index({ projects: [pc.project(T1, { state: 'error', ver: 0 })] });
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'no tree was ever put: hidden');
  await pc.index({ projects: [pc.project(T1, { state: 'error' })] });
  relay.del(T1);
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'the tree ref is gone: hidden');
});

test('srvcopy: a base the relay no longer has goes without its objects; 409 E_TOOMANY {web} stays local', async () => {
  const { copy, relay, clock, wtag } = await setup();
  await copy.refresh();
  const baseOid = gitOid(enc.encode('hello\n'));
  const baseIds = (await fmt.planBlob(K, baseOid, 6, CHUNK)).ids;
  for (const id of baseIds) relay.objs.delete(id); // the owner's sweep removed them
  const nb = enc.encode('new text\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await clock.advance(2000);
  assert.deepEqual(relay.calls.filter((c) => c === 'have' || c === 'putObj' || c.startsWith('putRef')), ['have', 'putObj', 'putRef:0', 'have', 'putRef:0']);
  const f = relay.st.bodies[0].files[0];
  assert.deepEqual(f.base, { oid: baseOid, size: 6 }, 'the base without objs (BaseRef objs: None)');
  assert.deepEqual(f.objs, (await fmt.planBlob(K, gitOid(nb), nb.length, CHUNK)).ids);
  assert.deepEqual(relay.refs.get(wtag).objs, f.objs, 'the ref lists only what the body names');
  assert.equal(copy.edits.status(T1).state, 'waiting');
  relay.st.failPut = new RpcError('too many', 'sync', 'E_TOOMANY', { web: true });
  await copy.edits.put(T1, 'src/b.js', enc.encode('y\n'));
  await clock.advance(10000);
  const st = copy.edits.status(T1);
  assert.equal(st.state, 'local', 'kept here, tried again later');
  assert.equal(st.error, undefined);
  await clock.advance(SRV_LIMITS.FULL_RETRY_MS);
  assert.equal(copy.edits.status(T1).local, 0, 'sent on the next try');
});

test('srvcopy: after a key rotation the new code reads the vault at once, and the edits move to the new tree', async () => {
  const clock = makeClock();
  const relay = makeRelay(clock);
  const db = memDb();
  const pc = makePc(relay, clock);
  await pc.tree(T1, FILES);
  await pc.index({ projects: [pc.project(T1)] });
  let k = K;
  let kid = 'kid1';
  const subs = new Set();
  const keys = {
    key: async () => k,
    credential: async () => ({ machineId: 'web_1', name: 'Test browser' }),
    state: () => ({ state: 'ready', machineId: 'web_1', kid }),
    observe: async () => {},
    onChange: (fn) => { subs.add(fn); return () => subs.delete(fn); },
  };
  const fmtAny = { ...fmt, async openVaultJson(kk, ref) { return JSON.parse(dec.decode(ref.body)); } }; // tags tell the keys apart
  const copy = openSrvCopy({ keys, db, fmt: fmtAny, net: relay.net, now: clock.now, setTimer: clock.setTimer, visible: () => true });
  await copy.refresh();
  await copy.edits.put(T1, 'a.txt', enc.encode('sent before the rotation\n'));
  await clock.advance(2000);
  assert.equal(relay.st.bodies.length, 1);
  await copy.edits.put(T1, 'src/b.js', enc.encode('typed after it\n'));
  await copy.edits.mkdir(T1, 'empty');
  // The computers rotate the key: the relay is reset, and every ref comes back under the new key's tags.
  relay.refs.clear();
  relay.st.epoch = 'E2';
  const T1b = tag32('tree one, new key');
  await pc.tree(T1b, FILES);
  const body = { v: 1, kind: 'webidx', n: 1, at: clock.now(), on: true, machine: { id: pc.id, name: pc.name, os: 'win32' }, budget: {}, projects: [pc.project(T1b)], acks: [] };
  relay.put(await fmt.vaultTag('K2', `webidx\n${pc.id}`), enc.encode(JSON.stringify(body)), pc.dev);
  await copy.refresh();
  assert.equal(copy.projects().length, 0, 'the old key finds no webidx');
  await copy.refresh();
  assert.equal(copy.projects().length, 0, '304: still nothing');
  const vaults = relay.calls.filter((c) => c === 'vault').length;
  k = 'K2';
  kid = 'kid2';
  for (const fn of subs) fn({ state: 'ready', kid: 'kid2', machineId: 'web_1' });
  await settle();
  assert.equal(relay.calls.filter((c) => c === 'vault').length, vaults + 1, 'the vault is read again at once');
  const g = copy.projects();
  assert.equal(g.length, 1, 'with no computer writing anything');
  assert.equal(g[0].members[0].tag, T1b);
  assert.equal(g[0].pending, 2, 'the sent edit and the local one moved to the new tree');
  assert.equal(copy.edits.pending(T1), 0);
  assert.ok((await copy.view(T1b)).dirs.has('empty'), 'the local folder moved too');
  assert.equal(db.stores.get('edits').size, 3);
  assert.ok([...db.stores.get('edits').values()].every((r) => r.tree === T1b && r.owner === pc.id && r.repoKey === 'k1'));
  await clock.advance(10000);
  const last = relay.st.bodies.at(-1);
  assert.equal(last.target.tree, T1b);
  assert.deepEqual(last.files.map((f) => f.path).sort(), ['a.txt', 'src/b.js'], 'sent again under the new tree');
  assert.ok(relay.refs.has(await fmt.vaultTag('K2', `webedits\nweb_1\n${T1b}`)), 'under the new key\'s webedits tag');
  copy.dispose();
  assert.equal(subs.size, 0, 'dispose drops the keys subscription');
});

test('srvcopy: dispose stops listening to the other tabs', async () => {
  const { relay, db, clock, keys } = await setup();
  const added = [];
  const removed = [];
  const channel = {
    postMessage() {},
    addEventListener: (ev, fn) => added.push([ev, fn]),
    removeEventListener: (ev, fn) => removed.push([ev, fn]),
  };
  const copy = openSrvCopy({ keys, db, fmt, net: relay.net, now: clock.now, setTimer: clock.setTimer, visible: () => true, channel });
  assert.equal(added.length, 1);
  copy.dispose();
  assert.deepEqual(removed, added);
});

test('srvcopy: 403 E_FORBIDDEN {web} (set up again: the earlier device still owns the ref) keeps the edits here and tries again', async () => {
  const { copy, relay, clock, wtag } = await setup();
  // The device this browser had before it was set up again made this tree's ref; no computer took it yet.
  relay.put(wtag, enc.encode(JSON.stringify({ v: 1, kind: 'webedits', seq: 1, at: clock.now(), files: [] })), 'OLDWEBDEV');
  await copy.refresh();
  const putRef = relay.net.putRef;
  let refused = 0;
  relay.net.putRef = async (tag, o) => {
    const cur = relay.refs.get(tag);
    if (cur && cur.dev !== 'WEBDEV') {
      refused++;
      throw new RpcError('a browser may not change a ref another device made', 'sync', 'E_FORBIDDEN', { web: true });
    }
    return putRef(tag, o);
  };
  await copy.edits.put(T1, 'a.txt', enc.encode('typed after the new setup\n'));
  await clock.advance(2000);
  assert.equal(refused, 1);
  let st = copy.edits.status(T1);
  assert.equal(st.state, 'local', 'not an error: kept in this browser');
  assert.equal(st.held, true);
  assert.equal(st.local, 1);
  assert.equal(st.error, undefined);
  assert.equal((await copy.edits.list(T1)).find((r) => r.path === 'a.txt').state, 'local');
  const info = { project: 'app', at: clock.now(), pc: 'WINDOWS-PC' };
  const shown = srvStatusText(st, info, clock.now());
  assert.equal(shown.text, '$(cloud-offline) Waiting for your PC or Mac to take your earlier changes');
  assert.equal(SRV_HELD_TEXT, 'Waiting for your PC or Mac to take your earlier changes.');
  assert.ok(shown.tooltip.endsWith(` ${SRV_HELD_TEXT} 1 change stays in this browser until then.`), shown.tooltip);
  // Tried again every 5 min (like E_TOOMANY {web}) while the earlier device's ref is there.
  await clock.advance(SRV_LIMITS.FULL_RETRY_MS - 1000);
  assert.equal(refused, 1, 'not before 5 min');
  await clock.advance(1000);
  assert.equal(refused, 2);
  assert.equal(copy.edits.status(T1).held, true);
  assert.equal(relay.st.bodies.length, 0);
  // A computer applies it and frees the ref: sent after the next vault read, not 5 min later.
  relay.del(wtag);
  await copy.refresh();
  await clock.advance(2000);
  assert.equal(refused, 2);
  assert.equal(relay.st.bodies.length, 1);
  assert.equal(relay.refs.get(wtag).dev, 'WEBDEV', 'the ref is this device\'s now');
  st = copy.edits.status(T1);
  assert.equal(st.state, 'waiting');
  assert.equal(st.held, false);
  // A 403 without {web}: an error, as before (no retry).
  relay.net.putRef = putRef;
  relay.st.failPut = new RpcError('forbidden', 'sync', 'E_FORBIDDEN');
  await copy.edits.put(T1, 'src/b.js', enc.encode('y\n'));
  await clock.advance(10000);
  st = copy.edits.status(T1);
  assert.equal(st.state, 'error');
  assert.equal(st.held, false);
  assert.equal(st.error, 'forbidden');
  await clock.advance(SRV_LIMITS.FULL_RETRY_MS);
  assert.equal(relay.st.bodies.length, 1, 'not sent again by itself');
});

test('srvcopy: a waiting ack shows its why: unreadable in the bar, every word the computers write in the tooltip', async () => {
  const { copy, relay, clock, pc, wtag } = await setup();
  await copy.refresh();
  const nb = enc.encode('one\n');
  await copy.edits.put(T1, 'a.txt', nb);
  await copy.edits.put(T1, 'src/b.js', enc.encode('two\n'));
  await clock.advance(2000);
  const seq = relay.st.bodies[0].seq;
  const ack = (files) => pc.index({ projects: [pc.project(T1)], acks: [{ tag: wtag, seq, at: clock.now(), done: false, files }] });
  const info = { project: 'app', at: clock.now(), pc: 'WINDOWS-PC' };
  // The computers could not read the body: the ref stays and so does each change of it.
  await clock.advance(1000);
  await ack([{ path: 'a.txt', how: 'waiting', why: 'unreadable' }, { path: 'src/b.js', how: 'waiting', why: 'unreadable' }]);
  await copy.refresh();
  let st = copy.edits.status(T1);
  assert.equal(st.state, 'waiting');
  assert.equal(st.waiting, 2);
  assert.deepEqual(st.reasons, ['unreadable']);
  assert.equal(copy.edits.pending(T1), 2, 'nothing was applied');
  let shown = srvStatusText(st, info, clock.now());
  assert.equal(shown.text, '$(warning) Your PC or Mac could not read these changes');
  assert.ok(shown.tooltip.endsWith(' 2 changes are not applied yet. Your PC or Mac could not read these changes.'), shown.tooltip);
  // Other words: the bar waits for the computer, the tooltip says why.
  await clock.advance(1000);
  await ack([{ path: 'a.txt', how: 'waiting', why: 'sparse' }, { path: 'src/b.js', how: 'waiting', why: 'orphan' }]);
  await copy.refresh();
  st = copy.edits.status(T1);
  assert.deepEqual([...st.reasons].sort(), ['orphan', 'sparse']);
  shown = srvStatusText(st, info, clock.now());
  assert.equal(shown.text, '$(cloud-upload) Saved to the server copy \u00b7 waiting for WINDOWS-PC');
  assert.ok(shown.tooltip.includes(' 2 changes are not applied yet. '), shown.tooltip);
  assert.ok(shown.tooltip.includes(SRV_WAIT_WHY.sparse) && shown.tooltip.includes(SRV_WAIT_WHY.orphan), shown.tooltip);
  await clock.advance(1000);
  await ack([{ path: 'a.txt', how: 'saved', oid: gitOid(nb) }, { path: 'src/b.js', how: 'waiting', why: 'missing' }]);
  await copy.refresh();
  st = copy.edits.status(T1);
  assert.deepEqual([st.waiting, st.reasons], [1, ['missing']]);
  assert.ok(srvStatusText(st, info, clock.now()).tooltip.endsWith(' 1 change is not applied yet. Your PC or Mac could not get these changes from your server.'));
  // The texts: C3's words, 'unreadable' first, each sentence once; a word from a newer computer.
  assert.deepEqual(Object.keys(SRV_WAIT_WHY).sort(), ['missing', 'odd', 'orphan', 'sparse', 'unreadable']);
  for (const [w, t] of Object.entries(SRV_WAIT_WHY)) assert.equal(srvWaitText(w), t);
  assert.equal(SRV_WAIT_WHY.unreadable, 'Your PC or Mac could not read these changes.');
  assert.equal(srvWaitText('later'), SRV_WAIT_OTHER);
  const mixed = srvStatusText({ state: 'waiting', waiting: 3, waitFor: ['WINDOWS-PC'], reasons: ['odd', 'later', 'unreadable', 'other'] }, info, clock.now());
  assert.equal(mixed.text, '$(warning) Your PC or Mac could not read these changes');
  assert.ok(mixed.tooltip.endsWith(` 3 changes are not applied yet. ${SRV_WAIT_WHY.unreadable} ${SRV_WAIT_WHY.odd} ${SRV_WAIT_OTHER}`), mixed.tooltip);
  assert.equal(srvStatusText({ state: 'waiting', waitFor: ['WINDOWS-PC'] }, info, clock.now()).tooltip.includes('not applied'), false);
  // Every why word the computers write (syncweb.rs: waiting(…, "<why>") and how_of) has a text here.
  const rs = new URL('../../crates/tp-services/src/syncweb.rs', import.meta.url);
  if (fs.existsSync(rs)) {
    const src = fs.readFileSync(rs, 'utf8');
    const words = new Set();
    for (const m of src.matchAll(/\bwaiting\((?:[^()]|\([^()]*\))*?"([a-z_]+)"\)/g)) words.add(m[1]);
    for (const m of src.matchAll(/"waiting",\s*Some\("([a-z_]+)"\)/g)) words.add(m[1]);
    assert.ok(words.size >= 4, [...words].join(' '));
    for (const w of words) assert.ok(Object.prototype.hasOwnProperty.call(SRV_WAIT_WHY, w), `a text for why '${w}' (syncweb.rs)`);
  }
});
/* ------------------------------------------------------------------ the shared vectors (Rust ↔ JS) */

test('srvcopy: the shared format vectors: tags, the C3/C4 bodies read, the C5 body written, the acks, bad paths', async () => {
  const fx = JSON.parse(fs.readFileSync(new URL('./vectors/srv-format.json', import.meta.url), 'utf8')).cases;
  const kIndex = Buffer.from(crypto.hkdfSync('sha256', Buffer.from(fx.k, 'hex'), Buffer.from('termpocket-sync v1'), 'index', 32));
  const hmac = (s) => crypto.createHmac('sha256', kIndex).update(s, 'utf8').digest('hex');
  const k = await realFmt.keyFromBytes(Uint8Array.from(Buffer.from(fx.k, 'hex')));
  for (const [name, label] of Object.entries(fx.labels)) {
    assert.equal(await realFmt.vaultTag(k, label), fx.tags[name], name);
    assert.equal(hmac(label).slice(0, 32), fx.tags[name], `${name} (node:crypto)`);
  }
  assert.equal(fx.manifestO, `manifest:${createHash('sha256').update(fx.manifest, 'utf8').digest('hex')}`);
  assert.equal(await realFmt.objId(k, fx.manifestO, fx.chunk, 0), fx.manifestObj);
  for (const p of fx.badPaths) assert.equal(validPath(p), false, JSON.stringify(p));
  for (const p of fx.goodPaths) assert.equal(validPath(p), true, JSON.stringify(p));

  // A relay holding what the computer wrote, sealed for real.
  const BROWSER_DEV = 's_00000000000000000000000b';
  let t = fx.clock;
  const clock = { now: () => t, setTimer: () => () => {} }; // moved by hand; timers never fire here
  const refs = new Map();
  const objs = new Map();
  let gen = 1;
  const err = (c, data) => new RpcError(c, 'sync', c, data);
  const putRaw = (tag, body, dev, ids = []) => {
    const cur = refs.get(tag);
    refs.set(tag, { tag, ver: (cur ? cur.ver : 0) + 1, prev: cur ? cur.ver : 0, at: t, dev, body, objs: ids });
    gen++;
  };
  const net = {
    async vault({ etag } = {}) {
      const e = `"${gen}"`;
      if (etag === e) return { status: 304, etag };
      return {
        status: 200, etag: e,
        body: { ok: true, epoch: 'E1', gen, web: 1, refs: [...refs.values()].map((r) => ({ tag: r.tag, ver: r.ver, at: r.at, dev: r.dev, bytes: r.body.length })), machines: [{ machineId: fx.machine, online: false, lastSeen: t - 60000, dev: fx.pcDev }] },
      };
    },
    async ref(tag) { const r = refs.get(tag); if (!r) throw err('E_NOREF'); return { ...r, objs: [...r.objs], pins: [] }; },
    async putRef(tag, { expect, body, objs: ids }) {
      const cur = refs.get(tag);
      if (expect !== (cur ? cur.ver : 0)) throw err('E_STALE', { ver: cur ? cur.ver : 0 });
      const missing = ids.filter((id) => !objs.has(id));
      if (missing.length) throw err('E_MISSING', { missing });
      putRaw(tag, body, BROWSER_DEV, ids);
      return { ver: refs.get(tag).ver };
    },
    async obj(id) { if (!objs.has(id)) throw err('E_NOREF'); return new Uint8Array(objs.get(id)); },
    async putObj(id, bytes) { objs.set(id, new Uint8Array(bytes)); },
    async have(ids) { return { missing: ids.filter((id) => !objs.has(id)) }; },
  };
  const putBlob = async (o, bytes) => {
    const plan = await realFmt.planBlob(k, o, bytes.length, fx.chunk);
    for (let i = 0; i < plan.ids.length; i++) objs.set(plan.ids[i], await realFmt.sealChunk(k, plan, i, bytes.subarray(i * fx.chunk, (i + 1) * fx.chunk)));
  };
  const putJson = async (tag, v) => putRaw(tag, realFmt.b64urlEncode(await realFmt.sealVault(k, tag, JSON.stringify(v))), fx.pcDev);
  for (const s of [...Object.values(fx.files), ...Object.values(fx.disk)]) { const b = enc.encode(s); await putBlob(await realFmt.blobOid(b), b); }
  await putBlob(fx.manifestO, enc.encode(fx.manifest));
  await putJson(fx.tags.tree, fx.root);
  await putJson(fx.tags.webidx, fx.webidx);

  const keys = {
    key: async () => k,
    credential: async () => ({ machineId: fx.web, name: fx.browserName }),
    state: () => ({ state: 'ready', machineId: fx.web, kid: k.kid }),
    observe: async () => {},
    onChange: () => () => {},
  };
  const copy = openSrvCopy({ keys, db: memDb(), fmt: realFmt, net, now: clock.now, setTimer: clock.setTimer, visible: () => true });
  await copy.refresh();
  const g = copy.projects();
  assert.equal(g.length, 1);
  assert.equal(g[0].members[0].tag, fx.tags.tree);
  const o = await copy.open(g[0].id);
  assert.deepEqual([o.tree.name, o.tree.branch, o.tree.head, o.tree.top, o.tree.old], ['app', 'main', fx.root.head, 'C:\\src\\app', false]);
  const v = await copy.view(fx.tags.tree);
  assert.deepEqual([...v.files.keys()].sort(), ['a.txt', 'old.txt', 'src/b.js'], 'the manifest and the overlay (a put and a delete with null fields)');
  assert.equal(text(await copy.read(fx.tags.tree, 'a.txt')), fx.disk['a.txt'], 'the overlay put');
  assert.equal(text(await copy.readHead(fx.tags.tree, 'a.txt')), fx.files['a.txt'], 'HEAD is the manifest');
  await assert.rejects(copy.edits.put(fx.tags.tree, 'git~1/x.txt', enc.encode('x')), code('E_BADPATH'));

  // The edits, 1 ms apart; the body goes up at clock + 2003.
  for (const e of fx.edits) {
    if (e.op === 'put') await copy.edits.put(fx.tags.tree, e.path, enc.encode(e.text));
    else if (e.op === 'rename') await copy.edits.rename(fx.tags.tree, e.from, e.to);
    else await copy.edits.del(fx.tags.tree, e.path);
    t += 1;
  }
  t = fx.clock + 2003;
  await copy.edits.flush(fx.tags.tree);
  const ref = refs.get(fx.tags.webedits);
  assert.ok(ref, 'under the webedits tag of the vectors');
  assert.deepEqual([...ref.objs].sort(), fx.webeditsObjs, 'the ref lists every content and base id of the body');
  const got = await realFmt.openVaultJson(k, { tag: fx.tags.webedits, body: ref.body });
  const { seq, at, ...rest } = got;
  const { seq: wantSeq, at: wantAt, ...want } = fx.webedits;
  assert.deepEqual(rest, want, 'the C5 body (put with base, rename with orig, delete with base, new file)');
  assert.deepEqual([seq, at], [wantSeq, wantAt]);

  // The computer's ack in its webidx (C3): saved, copy, kept (a delete: no oid), waiting.
  await putJson(fx.tags.webidx, { ...fx.webidx, n: fx.webidx.n + 1, acks: [fx.ack] });
  await copy.refresh();
  const list = await copy.edits.list(fx.tags.tree);
  const outcome = Object.fromEntries(list.filter((r) => r.op !== 'dir').map((r) => [r.path, [r.state, r.state === 'done' ? r.how : r.why]]));
  assert.deepEqual(outcome, fx.ackOutcome);
});
