// Conformance 45: Get over the live path between two PCs, without a relay (m4-spec §14.4). Two full stacks
// (the front door, temp homes and data folders, port 0, unique pipes) with the same sync key in a
// --sync-key-file (never the keychain), and a third one without a key. A temp bare repository is cloned into
// A.work and B.work (same root commit, so the same root tag). The test plays the part of B's engine: it asks
// A for `sync.export` with B's tags and hands the pages to B's `sync.import`. Then merge, conflict markers,
// Undo get, a stale `expect` and a workspace on a subfolder. Skipped without TERMPOCKET_TEST_ENGINE_BIN or git.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
  git,
  gitAvailable,
  kidOfStored,
  makeClones,
  randomHex,
  REAL_TMP,
  rejectsWith,
  rpc,
  samePath,
  SKIP,
  startStack,
  syncStoredForm,
  waitFor,
  writeSyncKeyFile,
} from './lib.mjs';

const A_ID = '01LIVEPC00000000000000000A';
const B_ID = '01LIVEPC00000000000000000B';
const C_ID = '01LIVEPC00000000000000000C';
const STEP = { timeout: 60_000 };
/** sync.export / import / apply / undo take up to 150 s in the engine; the client waits a little longer. */
const SLOW = 160_000;

/** Ten CRLF lines ("line 1" … "line 10"), with the lines in `edits` ({n: text}) replaced. */
const lines = (edits = {}) =>
  Array.from({ length: 10 }, (_, i) => `${edits[i + 1] ?? `line ${i + 1}`}\r\n`).join('');
const R1 = Array.from({ length: 12 }, (_, i) => `a line that stays the same through the rename ${i}\r\n`).join('');

const SEED = {
  '.gitattributes': '* text eol=crlf\n',
  'app.txt': lines(),
  'old.txt': 'deleted on A\r\n',
  'r1.txt': R1,
  'src/inside.txt': 'in the subfolder\r\n',
};
const A_EDITS = { 4: 'four on A', 5: 'five on A', 6: 'six on A' };

const skip = SKIP || (!gitAvailable() && 'git is not installed');

const fileOf = (dir, rel) => path.join(dir, ...rel.split('/'));
const readRaw = (dir, rel) => fs.readFileSync(fileOf(dir, rel), 'utf8');
const write = (dir, rel, content) => {
  const file = fileOf(dir, rel);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
};
const sha = (dir, rel) => crypto.createHash('sha256').update(fs.readFileSync(fileOf(dir, rel))).digest('hex');
/** A path from a result (top-relative or absolute, either separator) as "src/app.txt". */
const relOf = (p, top) => {
  const s = String(p);
  const r = path.isAbsolute(s) ? path.relative(top, s) : s;
  return r.split(path.sep).join('/').replace(/\\/g, '/');
};
/** An object keyed by absolute paths, keyed by top-relative ones. */
const byRel = (obj, top) => Object.fromEntries(Object.entries(obj ?? {}).map(([p, v]) => [relOf(p, top), v]));

describe('45 Get over the live path (no relay)', { skip, timeout: 300_000 }, () => {
  let base;
  let stored;
  let kid;
  let A;
  let B;
  let C;
  let localA;
  let localB;
  let localC;
  let clones;
  let wsA;
  let wsB;

  const dirA = () => clones.dirs[0];
  const dirB = () => clones.dirs[1];

  const status = (client, ws) => client.call('sync.status', { ws }, 70_000);
  const repoOf = (st, dir) => {
    const repo = st.repos.find((r) => samePath(r.root, dir)) ?? (st.repos.length === 1 ? st.repos[0] : null);
    assert.ok(repo, `no repository for ${dir} in ${JSON.stringify(st.repos.map((r) => r.root))}`);
    return repo;
  };
  /** A's live stream in B's status of `ws` (the repository at `top`), or null. */
  const liveOf = (repo) => repo.streams.find((s) => s.source === 'live' && s.machine.id === A_ID) ?? null;
  const stateOf = (stream, rel) => stream.files.find((f) => f.rel === rel)?.state ?? null;

  /** The test as B's engine: every page of A's export for B's tags, then each page into B's sync.import. */
  async function transfer() {
    const nonce = randomHex(16);
    const { tags } = repoOf(await status(localB, wsB), dirB());
    const pages = [];
    let page = await localA.call('sync.export', { tags, kid, nonce }, SLOW);
    pages.push(page);
    while (page.next) {
      page = await localA.call('sync.export', { tags, kid, nonce, cursor: page.next }, SLOW);
      pages.push(page);
    }
    return { nonce, pages };
  }
  async function importAll({ nonce, pages }) {
    let last = null;
    for (const page of pages) last = await localB.call('sync.import', { ws: wsB, page, nonce }, SLOW);
    assert.equal(last.done, true, JSON.stringify(last));
    return last;
  }
  /** B's status until A's live stream satisfies `pred(stream)`. → the stream */
  function waitLive(ws, dir, pred, what) {
    return waitFor(
      async () => {
        const stream = liveOf(repoOf(await status(localB, ws), dir));
        return stream && pred(stream) ? stream : null;
      },
      30_000,
      what,
    );
  }

  before(() => {
    base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-sync45-'));
    stored = syncStoredForm();
    kid = kidOfStored(stored);
  });
  after(async () => {
    await closeAll();
    if (base) fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  test('0 three stacks: A and B share a key, C has none; A and B open a clone', { timeout: 90_000 }, async () => {
    const keyA = writeSyncKeyFile(path.join(base, 'keys', 'a.key'), stored);
    const keyB = writeSyncKeyFile(path.join(base, 'keys', 'b.key'), stored);
    A = await startStack({ machineId: A_ID, syncKeyFile: keyA });
    B = await startStack({ machineId: B_ID, syncKeyFile: keyB });
    // A key file that does not exist: no key, and never the keychain.
    C = await startStack({ machineId: C_ID, syncKeyFile: path.join(base, 'keys', 'none.key') });
    localA = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    localB = await rpc(B.port, B.token, { device: 'LAPTOP-B' });
    localC = await rpc(C.port, C.token, { device: 'OTHER-C' });
    const repos = path.join(base, 'repos');
    const into = [path.join(A.work, 'proj'), path.join(B.work, 'proj'), path.join(C.work, 'proj')];
    clones = makeClones(repos, A.gitEnv, { name: 'proj', into, files: SEED });
    wsA = (await localA.call('workspace.open', { path: dirA() })).ws;
    wsB = (await localB.call('workspace.open', { path: dirB() })).ws;
    assert.equal(readRaw(dirB(), 'app.txt'), lines(), 'the clone is checked out with CRLF');
  });

  test('1 without a key: key.state "none", and Upload is refused with E_SYNC_NOKEY', STEP, async () => {
    const dirC = clones.dirs[2];
    const wsC = (await localC.call('workspace.open', { path: dirC })).ws;
    const st = await status(localC, wsC);
    assert.equal(st.key.state, 'none');
    const repo = repoOf(st, dirC);
    assert.deepEqual(repo.tags, []);
    assert.deepEqual(repo.streams, []);
    write(dirC, 'app.txt', lines({ 1: 'one on C' }));
    await rejectsWith(localC.call('sync.upload', { ws: wsC, all: true }, SLOW), 'E_SYNC_NOKEY');
  });

  test('2 A changes four files and adds a secret: up = 4, .env skipped as a secret', STEP, async () => {
    write(dirA(), 'app.txt', lines(A_EDITS));
    write(dirA(), 'new.txt', 'new on A\r\n');
    fs.rmSync(fileOf(dirA(), 'old.txt'));
    git(dirA(), A.gitEnv, 'mv', 'r1.txt', 'r2.txt');
    write(dirA(), '.env', 'SECRET=never-uploaded\n');
    const st = await status(localA, wsA);
    assert.equal(st.key.state, 'set');
    const repo = repoOf(st, dirA());
    assert.equal(repo.ok, true, repo.reason);
    assert.equal(repo.up, 4, JSON.stringify(repo));
    assert.equal(byRel(repo.skipped, dirA())['.env'], 'secret', JSON.stringify(repo.skipped));
  });

  test('3 B imports A export: a damaged answer is refused, then one live stream, every file clean', STEP, async () => {
    const t = await transfer();
    assert.ok(t.pages.length >= 1);
    assert.equal(t.pages[0].nonce, t.nonce);
    // An answer to another request (another nonce) is refused.
    const other = { ws: wsB, page: t.pages[0], nonce: randomHex(16) };
    await rejectsWith(localB.call('sync.import', other, SLOW), 'E_SYNC_DAMAGED');
    await importAll(t);
    const files = ['app.txt', 'new.txt', 'old.txt', 'r2.txt'];
    const stream = await waitLive(wsB, dirB(), (s) => files.every((f) => stateOf(s, f) === 'clean'), 'clean files');
    assert.deepEqual(stream.files.map((f) => f.rel).sort(), files, JSON.stringify(stream.files));
    assert.equal(stream.files.find((f) => f.rel === 'r2.txt').orig, 'r1.txt');
    const st = await status(localB, wsB);
    const live = repoOf(st, dirB()).streams.filter((s) => s.source === 'live');
    assert.equal(live.length, 1, JSON.stringify(live));
  });

  test('4 B edits another line: merge, then Get all writes both changes with CRLF', STEP, async () => {
    write(dirB(), 'app.txt', lines({ 9: 'nine on B' }));
    await importAll(await transfer());
    const stream = await waitLive(wsB, dirB(), (s) => stateOf(s, 'app.txt') === 'merge', 'app.txt: merge');
    const r = await localB.call('sync.apply', { ws: wsB, stream: stream.id }, SLOW);
    const how = Object.fromEntries(r.applied.map((a) => [relOf(a.path, dirB()), a.how]));
    assert.equal(how['app.txt'], 'merge', JSON.stringify(r));
    assert.deepEqual(r.conflicts, []);
    assert.equal(readRaw(dirB(), 'app.txt'), lines({ ...A_EDITS, 9: 'nine on B' }));
    assert.equal(readRaw(dirB(), 'new.txt'), 'new on A\r\n');
    assert.equal(readRaw(dirB(), 'r2.txt'), R1);
    assert.ok(!fs.existsSync(fileOf(dirB(), 'old.txt')));
    assert.ok(!fs.existsSync(fileOf(dirB(), 'r1.txt')));
    assert.ok(!fs.existsSync(fileOf(dirB(), '.env')), 'the secret never left A');
  });

  let streamId;
  let theirName;
  let beforeMarkers;

  test('5 the same line on both: no choice leaves the file alone; markers name A', STEP, async () => {
    write(dirA(), 'app.txt', lines({ ...A_EDITS, 2: 'two on A' }));
    write(dirB(), 'app.txt', lines({ ...A_EDITS, 2: 'two on B', 9: 'nine on B' }));
    await importAll(await transfer());
    const stream = await waitLive(wsB, dirB(), (s) => stateOf(s, 'app.txt') === 'conflict', 'app.txt: conflict');
    streamId = stream.id;
    theirName = stream.machine.name;
    beforeMarkers = sha(dirB(), 'app.txt');
    const r = await localB.call('sync.apply', { ws: wsB, stream: streamId, paths: ['app.txt'] }, SLOW);
    assert.deepEqual(r.conflicts.map((c) => relOf(c.path, dirB())), ['app.txt'], JSON.stringify(r));
    assert.deepEqual(r.applied, []);
    assert.equal(r.batch, null);
    assert.equal(sha(dirB(), 'app.txt'), beforeMarkers, 'nothing written');
    const p = { ws: wsB, stream: streamId, paths: ['app.txt'], choices: { 'app.txt': 'markers' } };
    const m = await localB.call('sync.apply', p, SLOW);
    assert.equal(m.applied[0]?.how, 'markers', JSON.stringify(m));
    const text = readRaw(dirB(), 'app.txt');
    assert.ok(text.includes('<<<<<<< '), text);
    assert.ok(text.includes('||||||| original'), text);
    assert.ok(text.includes(`>>>>>>> ${theirName}`), text);
  });

  test('6 Undo get restores the bytes; once only; an edit since needs force', STEP, async () => {
    const u = await localB.call('sync.undo', { ws: wsB }, SLOW);
    assert.deepEqual(u.restored.map((p) => relOf(p, dirB())), ['app.txt'], JSON.stringify(u));
    assert.equal(sha(dirB(), 'app.txt'), beforeMarkers);
    await rejectsWith(localB.call('sync.undo', { ws: wsB }, SLOW), 'E_NOTFOUND');
    // Another Get with markers, then an edit by hand.
    const p = { ws: wsB, stream: streamId, paths: ['app.txt'], choices: { 'app.txt': 'markers' } };
    await localB.call('sync.apply', p, SLOW);
    fs.appendFileSync(fileOf(dirB(), 'app.txt'), 'edited by hand\r\n');
    const e = await rejectsWith(localB.call('sync.undo', { ws: wsB }, SLOW), 'E_CONFLICT');
    assert.deepEqual((e.data?.paths ?? []).map((x) => relOf(x, dirB())), ['app.txt'], JSON.stringify(e.data));
    await localB.call('sync.undo', { ws: wsB, force: true }, SLOW);
    assert.equal(sha(dirB(), 'app.txt'), beforeMarkers);
  });

  test('7 a stale expect: E_CONFLICT and nothing written', STEP, async () => {
    const p = {
      ws: wsB,
      stream: streamId,
      paths: ['app.txt'],
      choices: { 'app.txt': 'theirs' },
      expect: { 'app.txt': '0'.repeat(40) },
    };
    await rejectsWith(localB.call('sync.apply', p, SLOW), 'E_CONFLICT');
    assert.equal(sha(dirB(), 'app.txt'), beforeMarkers);
    const repo = repoOf(await status(localB, wsB), dirB());
    assert.equal(repo.lastGet, undefined, JSON.stringify(repo.lastGet));
  });

  test('8 a workspace on a subfolder: the files out of it are outside, and Get leaves them', STEP, async () => {
    const sub = path.join(dirB(), 'src');
    const wsSub = (await localB.call('workspace.open', { path: sub })).ws;
    const stream = await waitLive(wsSub, dirB(), (s) => stateOf(s, 'app.txt') === 'outside', 'app.txt: outside');
    const before = sha(dirB(), 'app.txt');
    const r = await localB.call('sync.apply', { ws: wsSub, stream: stream.id }, SLOW);
    const skipped = Object.fromEntries(r.skipped.map((s) => [relOf(s.path, dirB()), s.reason]));
    assert.equal(skipped['app.txt'], 'outside', JSON.stringify(r));
    assert.deepEqual(r.applied, []);
    assert.equal(sha(dirB(), 'app.txt'), before);
  });
});
