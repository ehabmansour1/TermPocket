// Conformance 90: Upload → Get between two computers through the relay (m4-spec §14.5). One test relay 1.2
// (relay/server.js on 127.0.0.1 with a temp RELAY_DATA, SYNC_QUOTA_MB=8) and two full stacks (front doors,
// temp homes and data folders, port 0, unique pipes), each with the same sync key in a --sync-key-file (never
// the keychain). PC A uploads changes of a clone; PC B, a clone of the same bare repository, hears about it
// through the relay push and gets them: one file, Get all, commits with a fast-forward, Undo get, retract.
// Then a second repository opened late (no false "older upload"), a different key, and revoking B.
// Skipped without TERMPOCKET_TEST_ENGINE_BIN, relay/node_modules (npm ci in relay/) or git. Never the user's
// relay, install or keychain.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

import {
  closeAll,
  delay,
  git,
  gitAvailable,
  makeClones,
  randomHex,
  REAL_TMP,
  RELAY_AVAILABLE,
  rejectsWith,
  rpc,
  samePath,
  SKIP,
  startRelay,
  startStack,
  syncStoredForm,
  waitEvent,
  waitFor,
  writeSyncKeyFile,
} from './lib.mjs';

const A_ID = '01SYNCPC00000000000000000A';
const B_ID = '01SYNCPC00000000000000000B';
const STEP = { timeout: 30_000 };
const LONG_STEP = { timeout: 60_000 };
/** sync.upload / apply / undo take up to 150 s in the engine; the client waits a little longer. */
const SLOW = 160_000;

const SEED = {
  'README.md': '# Sync test\n\nA small project.\n',
  'src/app.js': 'export function app() {\n  return 1;\n}\n',
  'src/util.js': 'export const util = () => "seed";\n',
};
const APP_V1 = 'export function app() {\n  return 2; // changed on A\n}\n';
const NEW_MD = '# New page\n\nWritten on A.\n';
const README_V2 = '# Sync test\n\nA small project, tidied on A.\n';
const UTIL_V2 = 'export const util = () => "changed on A after two commits";\n';

const skip =
  SKIP || (!RELAY_AVAILABLE && 'relay/node_modules is missing (npm ci in relay/)') || (!gitAvailable() && 'git is not installed');

/** Text with "\r\n" as "\n" (the repository has no eol attributes; this keeps the compare OS-neutral). */
const lf = (s) => String(s).replace(/\r\n/g, '\n');
const read = (dir, rel) => lf(fs.readFileSync(path.join(dir, ...rel.split('/')), 'utf8'));
const write = (dir, rel, content) => {
  const file = path.join(dir, ...rel.split('/'));
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, content);
};
/** A path from a result (top-relative or absolute, either separator) as "src/app.js". */
const relOf = (p, top) => {
  const s = String(p);
  const r = path.isAbsolute(s) ? path.relative(top, s) : s;
  return r.split(path.sep).join('/').replace(/\\/g, '/');
};

describe('90 Upload → Get between two PCs through the relay', { skip, timeout: 240_000 }, () => {
  let base;
  let relay;
  let keyA;
  let keyB;
  let A;
  let B;
  let localA;
  let localB;
  let r1;
  let r2;
  let wsA;
  let wsB;
  let wsA2;
  let wsB2;
  let headB0;

  const dirA = () => r1.dirs[0];
  const dirB = () => r1.dirs[1];
  const dirA2 = () => r2.dirs[0];
  const dirB2 = () => r2.dirs[1];

  /** A stack's relay sync credential (the engine's <config>/sync.json, D14). */
  const credOf = (stack) => JSON.parse(fs.readFileSync(path.join(stack.home, 'sync.json'), 'utf8').replace(/^\uFEFF/, ''));
  /** GET /sync/v1/usage on the test relay with that stack's own credential. */
  async function relayUsage(stack) {
    const cred = credOf(stack);
    const res = await fetch(`${relay.http}/sync/v1/usage`, { headers: { Authorization: `TP-Sync ${cred.id}.${cred.secret}` } });
    assert.equal(res.status, 200);
    return res.json();
  }

  const status = (client, ws, refresh = false) => client.call('sync.status', { ws, ...(refresh ? { refresh: true } : {}) }, 70_000);
  const repoOf = (st, dir) => {
    const repo = st.repos.find((r) => samePath(r.root, dir)) ?? (st.repos.length === 1 ? st.repos[0] : null);
    assert.ok(repo, `no repository for ${dir} in ${JSON.stringify(st.repos.map((r) => r.root))}`);
    return repo;
  };
  /** A's server stream in this repository status, or null. */
  const streamFromA = (repo) => repo.streams.find((s) => s.source === 'server' && s.machine.id === A_ID) ?? null;
  const fileOf = (stream, rel) => stream.files.find((f) => f.rel === rel) ?? null;
  const expectOf = (stream) => Object.fromEntries(stream.files.map((f) => [f.rel, f.local]));

  /**
   * Polls sync.status {refresh:true} (a fetch when the last one is older than 15 s; push-driven fetches land
   * meanwhile) until A's stream satisfies `pred`. → {st, repo, stream}
   */
  async function waitStream(client, ws, dir, pred, ms = 25_000, what = "A's upload") {
    const end = Date.now() + ms;
    let last = null;
    for (;;) {
      const st = await status(client, ws, true);
      const repo = repoOf(st, dir);
      const stream = streamFromA(repo);
      last = { server: st.server, streams: repo.streams };
      if (stream && pred(stream, repo, st)) return { st, repo, stream };
      if (Date.now() > end) throw new Error(`timed out after ${ms} ms waiting for ${what}; last status: ${JSON.stringify(last).slice(0, 3000)}`);
      await delay(400);
    }
  }

  before(async () => {
    base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-sync90-'));
    const stored = syncStoredForm();
    keyA = writeSyncKeyFile(path.join(base, 'keys', 'a.key'), stored);
    keyB = writeSyncKeyFile(path.join(base, 'keys', 'b.key'), stored);
    relay = await startRelay({ env: { SYNC_QUOTA_MB: '8' } });
  });
  after(async () => {
    await closeAll();
    if (base) fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  test('1 both PCs register with the relay key: syncnet.status ok on both', { timeout: 90_000 }, async () => {
    A = await startStack({ machineId: A_ID, relay: { url: relay.url, key: relay.key }, syncKeyFile: keyA });
    await A.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'A: relay connected');
    B = await startStack({ machineId: B_ID, relay: { url: relay.url, key: relay.key, mayDefault: false }, syncKeyFile: keyB });
    await B.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'B: relay connected');
    localA = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    localB = await rpc(B.port, B.token, { device: 'LAPTOP-B' });
    for (const [c, name] of [[localA, 'A'], [localB, 'B']]) {
      assert.ok(c.info.features.includes('sync'), `${name} advertises sync: ${c.info.features}`);
      const st = await waitFor(
        async () => {
          const s = await c.call('syncnet.status', {});
          return s.state === 'ok' ? s : null;
        },
        30_000,
        `${name}: syncnet.status ok`,
      );
      assert.equal(st.how, 'relay-key');
      assert.equal(typeof st.id6, 'string');
    }
    // Target-neutral (m67 §11.3): on the door stack the relay client runs in tp-door, so check every process.
    const keys = [fs.readFileSync(keyA, 'utf8').trim(), fs.readFileSync(keyB, 'utf8').trim()];
    for (const s of [A, B]) {
      assert.ok(!s.log.includes(relay.key), 'the relay key never reaches stack.log');
      for (const k of keys) {
        assert.ok(!s.log.includes(k), 'the sync key K (stored form) never reaches stack.log');
        assert.ok(!s.log.includes(k.split('.')[2]), 'nor K itself');
      }
    }
  });

  test('2 both open a clone; A also opens a second repository and uploads one file there', STEP, async () => {
    const reposDir = path.join(base, 'repos');
    r1 = makeClones(reposDir, A.gitEnv, { name: 'r1', into: [path.join(A.work, 'r1'), path.join(B.work, 'r1')], files: SEED });
    r2 = makeClones(reposDir, A.gitEnv, { name: 'r2', into: [path.join(A.work, 'r2'), path.join(B.work, 'r2')], files: { 'notes.txt': 'r2 seed\n' } });
    headB0 = r1.head;
    wsA = (await localA.call('workspace.open', { path: dirA() })).ws;
    wsB = (await localB.call('workspace.open', { path: dirB() })).ws;
    wsA2 = (await localA.call('workspace.open', { path: dirA2() })).ws;
    // Opening Source Control asks for the status once (this is also how the front door learns the repository).
    for (const [c, ws, dir] of [[localA, wsA, dirA()], [localB, wsB, dirB()], [localA, wsA2, dirA2()]]) {
      const st = await status(c, ws);
      assert.equal(st.available, true);
      assert.equal(st.key.state, 'set');
      const repo = repoOf(st, dir);
      assert.equal(repo.ok, true, repo.reason);
      assert.ok(repo.tags.length >= 1 && repo.tags.every((t) => /^[0-9a-f]{32}$/.test(t)), JSON.stringify(repo.tags));
      assert.equal(repo.up, 0);
    }
    write(dirA2(), 'notes.txt', 'r2 changed on A\n');
    const up = await localA.call('sync.upload', { ws: wsA2, paths: ['notes.txt'] }, SLOW);
    assert.deepEqual(up.uploaded.map((u) => relOf(u.path, dirA2())), ['notes.txt']);
  });

  let markB = 0;

  test('3 A uploads one changed file (not the new one): the relay stores it', STEP, async () => {
    write(dirA(), 'src/app.js', APP_V1);
    write(dirA(), 'docs/new.md', NEW_MD);
    const st = await status(localA, wsA);
    assert.equal(repoOf(st, dirA()).up, 2, 'app.js and docs/new.md are not uploaded yet');
    markB = localB.events.length;
    const up = await localA.call('sync.upload', { ws: wsA, paths: ['src/app.js'] }, SLOW);
    assert.equal(up.uploaded.length, 1);
    assert.equal(relOf(up.uploaded[0].path, dirA()), 'src/app.js');
    assert.equal(up.uploaded[0].op, 'put');
    assert.ok(up.records >= 1);
    const after = repoOf(await status(localA, wsA), dirA());
    assert.equal(after.up, 1, 'only docs/new.md is left');
    const mine = Object.entries(after.uploaded).find(([p]) => relOf(p, dirA()) === 'src/app.js');
    assert.equal(mine?.[1].current, true, JSON.stringify(after.uploaded));
    // syncnet.status reports the `used` of the last /usage answer, which the front door asks for at most once a minute
    // (§7.2), so it may still show the value from before this upload: ask the relay itself, as A.
    assert.equal((await localA.call('syncnet.status', {})).state, 'ok');
    const u = await relayUsage(A);
    assert.ok(u.used > 0, JSON.stringify(u));
  });

  // The name keeps the M4 path (relay push → engine → tp-svc fetch): it is the test's id; today all one process.
  test('4 B hears about it without asking (relay push → engine → tp-svc fetch) and shows the file as clean', { timeout: 45_000 }, async (t) => {
    let pushed = true;
    try {
      await waitEvent(localB, 'sync.changed', (p) => p.ws === wsB && p.reason === 'incoming', 10_000, markB);
    } catch {
      pushed = false;
    }
    const { stream } = await waitStream(localB, wsB, dirB(), (s) => fileOf(s, 'src/app.js')?.state === 'clean');
    if (!pushed) {
      const msg = 'the push did not arrive within 10 s, but sync.status {refresh:true} found the upload: the relay push → fetch path of the front door is broken';
      if (process.platform === 'darwin') t.diagnostic(`informational on macOS (m4-spec R13): ${msg}`);
      else assert.fail(msg);
    }
    assert.equal(stream.machine.id, A_ID);
    assert.equal(stream.branch, 'main');
    assert.equal(stream.otherBranch, false);
    assert.equal(fileOf(stream, 'docs/new.md'), null, 'the file A did not upload is not offered');
    const f = fileOf(stream, 'src/app.js');
    assert.equal(f.op, 'put');
    assert.equal(f.binary, false);
    assert.match(f.oid, /^[0-9a-f]{40}$/);
    assert.ok(stream.down >= 1);
  });

  test('5 B gets that file: A\'s bytes, undoable', STEP, async () => {
    const { stream } = await waitStream(localB, wsB, dirB(), (s) => fileOf(s, 'src/app.js')?.state === 'clean');
    const f = fileOf(stream, 'src/app.js');
    const res = await localB.call('sync.apply', { ws: wsB, stream: stream.id, paths: ['src/app.js'], expect: { 'src/app.js': f.local } }, SLOW);
    assert.deepEqual(res.conflicts, []);
    assert.ok(res.applied.some((a) => relOf(a.path, dirB()) === 'src/app.js'), JSON.stringify(res));
    assert.match(res.batch, /^b_[0-9a-f]{16}$/);
    assert.equal(read(dirB(), 'src/app.js'), APP_V1);
    const repo = repoOf(await status(localB, wsB), dirB());
    assert.equal(repo.lastGet?.undoable, true, JSON.stringify(repo.lastGet));
    assert.equal(fileOf(streamFromA(repo), 'src/app.js')?.state, 'have');
  });

  test('6 A uploads all: B gets the new file too (Get all)', STEP, async () => {
    const up = await localA.call('sync.upload', { ws: wsA, all: true }, SLOW);
    assert.ok(up.uploaded.some((u) => relOf(u.path, dirA()) === 'docs/new.md'), JSON.stringify(up.uploaded));
    const { stream } = await waitStream(localB, wsB, dirB(), (s) => fileOf(s, 'docs/new.md')?.state === 'clean');
    assert.equal(fileOf(stream, 'src/app.js')?.state, 'have');
    const res = await localB.call('sync.apply', { ws: wsB, stream: stream.id, expect: expectOf(stream) }, SLOW);
    assert.deepEqual(res.conflicts, []);
    assert.ok(res.applied.some((a) => relOf(a.path, dirB()) === 'docs/new.md'), JSON.stringify(res.applied));
    assert.equal(read(dirB(), 'docs/new.md'), NEW_MD);
    assert.equal(read(dirB(), 'src/app.js'), APP_V1);
  });

  let tipA = '';

  test('7 A commits twice and changes one more file; Upload with commits fast-forwards B and gets the file', STEP, async () => {
    // B drops what it got so far (a fast-forward never runs over local changes in the files it touches; that
    // refusal is unit-tested in tp-services). B is back at the clone's commit, with a clean working tree.
    git(dirB(), B.gitEnv, 'checkout', '-q', '--', '.');
    git(dirB(), B.gitEnv, 'clean', '-fdq');
    assert.equal(git(dirB(), B.gitEnv, 'status', '--porcelain'), '');

    git(dirA(), A.gitEnv, 'add', '-A');
    git(dirA(), A.gitEnv, 'commit', '-q', '-m', 'Fix app');
    write(dirA(), 'README.md', README_V2);
    git(dirA(), A.gitEnv, 'commit', '-q', '-am', 'Tidy readme');
    tipA = git(dirA(), A.gitEnv, 'rev-parse', 'HEAD');
    write(dirA(), 'src/util.js', UTIL_V2);

    const up = await localA.call('sync.upload', { ws: wsA, all: true, commits: true }, SLOW);
    assert.equal(up.commits?.count, 2, JSON.stringify(up));
    assert.equal(up.commits.tip, tipA);
    assert.ok(up.uploaded.some((u) => relOf(u.path, dirA()) === 'src/util.js'), JSON.stringify(up.uploaded));

    const { stream } = await waitStream(
      localB,
      wsB,
      dirB(),
      (s) => s.commits?.count === 2 && s.commits.state === 'ff' && fileOf(s, 'src/util.js') !== null,
      25_000,
      "A's commits (state ff)",
    );
    assert.equal(stream.commits.tip, tipA);
    assert.deepEqual([...stream.commits.subjects].sort(), ['Fix app', 'Tidy readme']);
    const res = await localB.call('sync.apply', { ws: wsB, stream: stream.id, commits: true, expect: expectOf(stream) }, SLOW);
    assert.equal(res.commits?.how, 'ff', JSON.stringify(res));
    assert.equal(res.commits.tip, tipA);
    assert.equal(git(dirB(), B.gitEnv, 'rev-parse', 'HEAD'), tipA, "B's main is at A's tip");
    assert.deepEqual(res.conflicts, []);
    assert.ok(res.applied.some((a) => relOf(a.path, dirB()) === 'src/util.js'), JSON.stringify(res));
    assert.equal(read(dirB(), 'src/util.js'), UTIL_V2);
    assert.equal(read(dirB(), 'src/app.js'), APP_V1, 'from the commits');
    assert.equal(read(dirB(), 'docs/new.md'), NEW_MD, 'from the commits');
    assert.equal(read(dirB(), 'README.md'), README_V2, 'from the commits');
  });

  test('8 B undoes that Get: its branch and the file are back', STEP, async () => {
    const res = await localB.call('sync.undo', { ws: wsB }, SLOW);
    assert.ok(res.restored.some((p) => relOf(p, dirB()) === 'src/util.js'), JSON.stringify(res));
    assert.ok(res.refs.length >= 1, JSON.stringify(res.refs));
    assert.equal(git(dirB(), B.gitEnv, 'rev-parse', 'HEAD'), headB0);
    assert.equal(read(dirB(), 'src/util.js'), SEED['src/util.js']);
    assert.equal(read(dirB(), 'src/app.js'), SEED['src/app.js']);
    assert.equal(read(dirB(), 'README.md'), SEED['README.md']);
    assert.equal(fs.existsSync(path.join(dirB(), 'docs', 'new.md')), false);
  });

  test('9 A removes its upload of a file: B\'s stream loses it', STEP, async () => {
    const res = await localA.call('sync.retract', { ws: wsA, paths: ['src/util.js'] }, SLOW);
    assert.deepEqual(res.retracted.map((p) => relOf(p, dirA())), ['src/util.js']);
    await waitFor(
      async () => {
        const repo = repoOf(await status(localB, wsB, true), dirB());
        const s = streamFromA(repo);
        if (s && fileOf(s, 'src/util.js')) {
          await delay(400);
          return false;
        }
        return true;
      },
      25_000,
      "B's stream to lose src/util.js",
    );
  });

  test('9a B opens the second repository only now: A\'s older upload there is shown, with no rollback warning', LONG_STEP, async () => {
    wsB2 = (await localB.call('workspace.open', { path: dirB2() })).ws;
    const { st, stream } = await waitStream(localB, wsB2, dirB2(), (s) => fileOf(s, 'notes.txt') !== null, 45_000, "A's upload in the second repository");
    assert.equal(fileOf(stream, 'notes.txt').state, 'clean');
    assert.doesNotMatch(String(st.server.warning ?? ''), /older upload/);
    const first = repoOf(await status(localB, wsB), dirB());
    assert.ok(first.ok);
  });

  test('11 A restarts with another sync key: its upload is not offered; B counts A\'s foreign-key record under otherKey; A refuses an export for B\'s key', LONG_STEP, async () => {
    const kidB = (await status(localB, wsB)).key.kid;
    writeSyncKeyFile(keyA, syncStoredForm());
    await A.restartAll();
    await A.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'A: relay connected again');
    localA = await rpc(A.port, A.token, { device: 'DESKTOP-A' });
    await waitFor(async () => (await localA.call('syncnet.status', {})).state === 'ok', 30_000, 'A: syncnet.status ok after the restart');
    wsA = (await localA.call('workspace.open', { path: dirA() })).ws;
    const stA = await status(localA, wsA);
    assert.equal(stA.key.state, 'set');
    const kidA2 = stA.key.kid;
    assert.match(kidA2, /^[0-9a-f]{16}$/);
    assert.notEqual(kidA2, kidB);
    write(dirA(), 'src/other.js', 'export const other = "new key";\n');
    const up = await localA.call('sync.upload', { ws: wsA, paths: ['src/other.js'] }, SLOW);
    assert.equal(up.uploaded.length, 1);

    // Repository tags are derived from the key (§2.2), so that upload went under tags B never asks for and B
    // cannot see it at all. For the otherKey count, B needs a record of A's device under B's tags whose envelope
    // carries another kid: the test posts one with A's own relay credential (<config>/sync.json, D14) and A's
    // new kid in the header (§3.4); B stops at the kid, so the rest of the envelope does not matter.
    const tagsB = repoOf(await status(localB, wsB), dirB()).tags;
    const cred = credOf(A);
    const envelope = Buffer.concat([Buffer.from('TPR1'), Buffer.from([0, 0, 0, 0]), Buffer.from(kidA2, 'hex'), crypto.randomBytes(16), crypto.randomBytes(48)]);
    let dseq = Date.now();
    for (let attempt = 0; ; attempt++) {
      const res = await fetch(`${relay.http}/sync/v1/log`, {
        method: 'POST',
        headers: { Authorization: `TP-Sync ${cred.id}.${cred.secret}`, 'Content-Type': 'application/json' },
        body: JSON.stringify({ records: [{ dseq, tags: tagsB, objs: [], body: envelope.toString('base64url') }] }),
      });
      const j = await res.json();
      if (res.status === 200) break;
      assert.ok(res.status === 409 && j.code === 'E_STALE' && attempt < 3, `POST /sync/v1/log: ${res.status} ${JSON.stringify(j)}`);
      dseq = j.lastDseq + 1;
    }

    const deadline = Date.now() + 40_000;
    let stB;
    for (;;) {
      stB = await status(localB, wsB, true);
      if ((stB.server.otherKey ?? []).some((o) => o.count >= 1 && typeof o.name === 'string' && o.name !== '')) break;
      if (Date.now() > deadline) throw new Error(`B never counted the foreign-key record: ${JSON.stringify(stB.server)}`);
      await delay(500);
    }
    const s2 = streamFromA(repoOf(stB, dirB()));
    assert.ok(!s2 || !fileOf(s2, 'src/other.js'), 'nothing of the other key is offered');

    await rejectsWith(localA.call('sync.export', { tags: tagsB, kid: kidB, nonce: randomHex(16) }, 70_000), 'E_SYNC_KEY');
  });

  test('10 A removes B\'s sync device: B\'s next upload is refused and B shows revoked', STEP, async () => {
    const { devices } = await localA.call('syncnet.devices', {});
    const devB = devices.find((d) => d.machineId === B_ID);
    assert.ok(devB, JSON.stringify(devices));
    assert.equal(devices.find((d) => d.machineId === A_ID)?.you, true);
    assert.deepEqual(await localA.call('syncnet.remove', { id: devB.id }), { removed: true });
    write(dirB(), 'README.md', '# changed on B\n');
    await rejectsWith(localB.call('sync.upload', { ws: wsB, paths: ['README.md'] }, SLOW), 'E_SYNC_OFFLINE', /removed/);
    await waitFor(async () => (await localB.call('syncnet.status', {})).state === 'revoked', 10_000, 'B: syncnet.status revoked');
    // A is unaffected.
    assert.equal((await localA.call('syncnet.status', {})).state, 'ok');
    const relayDevices = JSON.parse(fs.readFileSync(path.join(relay.data, 'sync', 'devices.json'), 'utf8')).devices;
    assert.ok(!relayDevices.some((d) => d.id === devB.id), "the relay no longer has B's credential");
  });
});

// Handoff (2.4, handoff-spec §7 "Integration"): one PC alone with the test relay. Handoff on and a project opened:
// its publish link uploads the change to the relay though no other computer is linked; sync.handoff.flush
// answers {done, left}. Never the user's relay, install or keychain.
describe('90 Handoff: a publish link uploads with no peer', { skip, timeout: 200_000 }, () => {
  const C_ID = '01SYNCPC00000000000000000C';
  let base;
  let relay;
  let C;
  let localC;

  before(async () => {
    base = fs.mkdtempSync(path.join(REAL_TMP, 'tp-sync90h-'));
    const keyC = writeSyncKeyFile(path.join(base, 'keys', 'c.key'), syncStoredForm());
    relay = await startRelay({ env: { SYNC_QUOTA_MB: '8' } });
    C = await startStack({ machineId: C_ID, relay: { url: relay.url, key: relay.key }, syncKeyFile: keyC });
    await C.nextLine((l) => l.t === 'relay' && l.state === 'connected', 'C: relay connected');
    localC = await rpc(C.port, C.token, { device: 'DESKTOP-C' });
  });
  after(async () => {
    await closeAll();
    if (base) fs.rmSync(base, { recursive: true, force: true, maxRetries: 3, retryDelay: 200 });
  });

  /** GET /sync/v1/usage on the test relay with C's own credential (<config>/sync.json). */
  async function usedOnRelay() {
    const cred = JSON.parse(fs.readFileSync(path.join(C.home, 'sync.json'), 'utf8').replace(/^\uFEFF/, ''));
    const res = await fetch(`${relay.http}/sync/v1/usage`, { headers: { Authorization: `TP-Sync ${cred.id}.${cred.secret}` } });
    assert.equal(res.status, 200);
    return (await res.json()).used;
  }

  test('1 sync.handoff.set {on:true}, then a project with a change: its publish link uploads to the relay', { timeout: 150_000 }, async () => {
    assert.ok(localC.info.features.includes('handoff'), `C advertises handoff: ${localC.info.features}`);
    await waitFor(async () => (await localC.call('syncnet.status', {})).state === 'ok', 30_000, 'C: syncnet.status ok');
    assert.equal(await usedOnRelay(), 0, 'nothing is on the relay yet');
    const { dirs } = makeClones(path.join(base, 'repos'), C.gitEnv, { name: 'h1', into: [path.join(C.work, 'h1')], files: SEED });
    const dir = dirs[0];
    write(dir, 'src/app.js', APP_V1);
    await localC.call('workspace.open', { path: dir });
    const set = await localC.call('sync.handoff.set', { on: true });
    assert.equal(set.configured, true);
    assert.equal(set.on, true);
    // The publisher finds the project (Recent), makes its publish link, and the link uploads within a tick or two.
    const end = Date.now() + 120_000;
    let last = null;
    for (;;) {
      last = await localC.call('sync.handoff.get', {});
      if (typeof last.publish?.lastUp === 'number') break;
      if (Date.now() > end) throw new Error(`no upload of the publish link; last: ${JSON.stringify(last.publish)}`);
      await delay(1_000);
    }
    assert.ok(last.publish.checkouts >= 1, JSON.stringify(last.publish));
    assert.equal(last.publish.linked, 0, 'no other computer is linked');
    assert.deepEqual((await localC.call('sync.links', {})).links, [], 'a publish link is not a pair link');
    assert.ok((await usedOnRelay()) > 0, 'the relay stores the upload');
  });

  test('2 sync.handoff.flush returns {done, left}', STEP, async () => {
    const r = await localC.call('sync.handoff.flush', { budgetMs: 5_000 }, 20_000);
    assert.equal(typeof r.done, 'number', JSON.stringify(r));
    assert.equal(typeof r.left, 'number', JSON.stringify(r));
  });
});
