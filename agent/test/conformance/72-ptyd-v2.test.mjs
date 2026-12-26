// termpocket-ptyd: pipe v2, storage, adopt, and the reboot simulation (m5 §3.2–§3.7, §4.3, §5, §6.4–§6.6,
// §11.4). Skipped unless TERMPOCKET_TEST_PTYD_BIN points at a built termpocket-ptyd.
//
// A "reboot" is simulated by hard-killing ptyd (the shells die with their pseudo consoles) and starting a
// new ptyd on the same --home/--data with another --test-boot-id. Every host runs with its own temp
// folders and a unique pipe; nothing here touches the user's real config, data, or live terminal host.

import { describe, test, after } from 'node:test';
import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { execFileSync, spawnSync } from 'node:child_process';

import { connectPtyHost, defaultPipeName } from '../legacy/ptyhostClient.js';
import {
  IS_WIN,
  IS_MAC,
  PTYD_BIN,
  SKIP_PTYD,
  TEST_SHELL,
  UUID_RE,
  startNodeHost,
  startPtyd,
  runPtydSync,
  newDir,
  cleanup,
  closesWithin,
  delay,
  waitFor,
  bytes,
  echoLine,
  sleepLine,
  nodeProgram,
  fakeClaudeDir,
  sessionDir,
  readMeta,
  listPtydInfo,
  readLogSegments,
} from './ptylib.mjs';

after(cleanup);

const META1_KEYS = ['id', 'title', 'shell', 'cwd', 'cols', 'rows', 'pid', 'createdAt', 'exited', 'exitCode', 'mirrorWindowId'];
const META2_KEYS = [...META1_KEYS, 'uid', 'startedAt', 'seq', 'dormant', 'restored', 'profile', 'cwdNow', 'attention', 'busy', 'claude', 'proxied', 'signal', 'titleSet', 'programTitle', 'conpty'];
const HOST_KEYS = ['kind', 'bootId', 'primary', 'draining', 'upstreams', 'legacy', 'features'];
/** The real path of an existing folder (macOS: /var → /private/var), else the text as given. */
const realOr = (p) => {
  try {
    return fs.realpathSync.native(p);
  } catch {
    return p;
  }
};
/** Same folder: Windows case-insensitively; elsewhere by string, else with both sides resolved (realpath). */
const SAME_PATH = (a, b) => {
  if (typeof a !== 'string' || typeof b !== 'string') return false;
  if (IS_WIN) return a.toLowerCase().replace(/[\\/]+$/, '') === b.toLowerCase().replace(/[\\/]+$/, '');
  const trim = (p) => p.replace(/\/+$/, '');
  return trim(a) === trim(b) || trim(realOr(a)) === trim(realOr(b));
};

const uuid = () => crypto.randomUUID();
const v2 = (host) => host.connect({ want: 2 });
const spawnShell = (c, cwd, extra = {}) => c.request('spawn', { shell: TEST_SHELL, args: [], cwd, cols: 200, rows: 30, ...extra });
const listOf = async (c) => (await c.request('list')).sessions;
const find = async (c, sid) => (await listOf(c)).find((s) => s.id === sid);

/** The text of an AttachR (snapshot VT, delta or raw text). */
const attachText = (r) => (r.snapshot ? r.snapshot.vt : '') + (typeof r.d === 'string' ? r.d : '');

/** Subscribe and wait until the screen (catch-up plus later data) matches `re`. */
async function waitScreen(c, sid, re, timeoutMs = 30_000) {
  let base = attachText(await c.request('sub', { sid }));
  let from = c.lastResAt;
  let refreshed = Date.now();
  return waitFor(
    async () => {
      const later = c.msgs.slice(from).filter((m) => m?.t === 'evt' && m.ev === 'data' && m.sid === sid).map((m) => m.d).join('');
      if (re.test(base + later)) return true;
      // The screen may have been redrawn (a restore, a clear); take a fresh catch-up every 3 s.
      if (Date.now() - refreshed > 3000) {
        base = attachText(await c.request('sub', { sid }));
        from = c.lastResAt;
        refreshed = Date.now();
      }
      return false;
    },
    timeoutMs,
    `screen ${re} of ${sid}`,
  );
}

/** Data events of `sid` on `c` after message index `from`. */
const dataAfter = (c, sid, from = 0) => c.msgs.slice(from).filter((m) => m?.t === 'evt' && m.ev === 'data' && m.sid === sid);

/** Assert contiguous seq on data events after an AttachR at `seq0` (I5). */
function assertContiguous(events, seq0) {
  let at = seq0;
  for (const e of events) {
    assert.equal(e.seq - bytes(e.d), at, `data event seq ${e.seq} (len ${bytes(e.d)}) follows ${at}`);
    at = e.seq;
  }
  return at;
}

/** The latest Meta2 of a session as seen by `c`, from list. */
async function waitMeta(c, sid, pred, timeoutMs = 30_000, what = 'meta') {
  return waitFor(async () => {
    const m = await find(c, sid);
    return m && pred(m) ? m : null;
  }, timeoutMs, `${what} of ${sid}`);
}

/** Kill a test shell and its children (taskkill /T, or pkill -P + kill). Only pids of sessions we spawned. */
function killTree(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return;
  if (IS_WIN) spawnSync('taskkill', ['/F', '/T', '/PID', String(pid)], { windowsHide: true });
  else {
    spawnSync('pkill', ['-KILL', '-P', String(pid)]);
    try {
      process.kill(pid, 'SIGKILL');
    } catch {
      /* gone */
    }
  }
}

/** The PowerShell / sh line that prints the current folder. */
const pwdLine = (shell) => (/powershell|pwsh/i.test(shell) ? '(Get-Location).Path\r' : IS_WIN ? 'cd\r' : 'pwd\r');

/** The folder from the cwd sources a restore uses (Windows: the PowerShell `cwd` file; else cwdNow). */
async function waitCwd(c, data, s, dir) {
  let seen = null;
  await waitFor(async () => {
    try {
      if (SAME_PATH(fs.readFileSync(path.join(sessionDir(data, s.uid), 'cwd'), 'utf8'), dir)) return true;
    } catch {
      /* no cwd file */
    }
    const m = await find(c, s.id);
    seen = m?.cwdNow ?? null;
    return m && SAME_PATH(m.cwdNow, dir);
  }, 30_000, `cwd ${dir}`).catch((e) => {
    throw new Error(`${e.message} (cwdNow ${JSON.stringify(seen)})`);
  });
}

describe('ptyd v2', { skip: SKIP_PTYD }, () => {
  // ---------------------------------------------------------------------------------------------
  // 1. v2 basics
  // ---------------------------------------------------------------------------------------------
  test('v2 basics: ready.host, Meta2 order, sub/seq (I5), v1 data, delta/snapshot/raw, unsub, echo latency', { timeout: 120_000 }, async () => {
    const host = await startPtyd();
    const a = await v2(host);
    assert.equal(a.hello.protocol, 2);
    assert.deepEqual(Object.keys(a.hello), ['t', 'nonce', 'proof', 'pid', 'protocol']);
    assert.deepEqual(Object.keys(a.ready), ['t', 'pid', 'version', 'protocol', 'startedAt', 'sessions', 'nextId', 'host']);
    assert.deepEqual(Object.keys(a.ready.host), HOST_KEYS);
    assert.equal(a.ready.host.kind, 'ptyd');
    assert.equal(a.ready.host.primary, true);
    assert.equal(a.ready.host.draining, false);
    for (const f of ['seq', 'snapshot', 'dormant', 'claude', 'procs', 'adopt']) assert.ok(a.ready.host.features.includes(f), f);
    const cwd = newDir('cwd');
    const s = await spawnShell(a, cwd);
    assert.deepEqual(Object.keys(s), META2_KEYS);
    assert.match(s.uid, /^[0-9a-f]{32}$/);
    assert.equal(s.profile, 'shell');
    assert.equal(s.dormant, null);
    assert.equal(s.proxied, null);
    // Windows: which ConPTY runs it (a debug build has no conpty.dll next to it: inbox).
    if (IS_WIN) assert.ok(['bundled', 'inbox'].includes(s.conpty), String(s.conpty));
    else assert.equal(s.conpty, null);
    // A v1 connection on the same host gets every data event.
    const v1 = await host.connect();
    assert.equal(v1.protocol, 1);
    // No data before sub on v2.
    await v1.request('input', { sid: s.id, d: echoLine('before-sub') });
    await v1.waitOutput(s.id, /before-sub/);
    await delay(300);
    assert.equal(dataAfter(a, s.id).length, 0, 'no data on v2 before sub');
    // sub → AttachR; later data is contiguous.
    const r = await a.request('sub', { sid: s.id });
    assert.deepEqual(Object.keys(r).slice(0, 3), ['session', 'seq', 'mode']);
    assert.ok(['snapshot', 'raw'].includes(r.mode));
    const from = a.lastResAt;
    await a.request('input', { sid: s.id, d: echoLine('after-sub') });
    await waitFor(() => /after-sub/.test(dataAfter(a, s.id, from).map((e) => e.d).join('')), 20_000, 'data after sub');
    const S = r.seq;
    const T = assertContiguous(dataAfter(a, s.id, from), S);
    // since within 256 KiB → delta with exactly the bytes in between.
    const b = await v2(host);
    const d = await b.request('sub', { sid: s.id, since: S });
    assert.equal(d.mode, 'delta');
    await waitFor(() => (dataAfter(a, s.id).at(-1)?.seq ?? 0) >= d.seq, 10_000, 'a caught up');
    const between = Buffer.concat(dataAfter(a, s.id, from).map((e) => Buffer.from(e.d, 'utf8'))).subarray(0, d.seq - S);
    assert.equal(d.d, between.toString('utf8'));
    assert.ok(d.seq >= T);
    const same = await b.request('sub', { sid: s.id, since: d.seq });
    assert.equal(same.mode, 'delta');
    assert.equal(same.d, '', 'since == seq → ""');
    // raw:true → raw.
    const raw = await b.request('sub', { sid: s.id, raw: true });
    assert.equal(raw.mode, 'raw');
    assert.match(raw.d, /after-sub/);
    // An old since (more than 256 KiB behind) → snapshot.
    const line = '0123456789'.repeat(9);
    await a.request('input', {
      sid: s.id,
      d: IS_WIN ? `for /L %i in (1,1,4000) do @echo ${line}\r` : `i=0; while [ $i -lt 4000 ]; do echo ${line}; i=$((i+1)); done\r`,
    });
    await waitFor(async () => (await find(a, s.id)).seq - S > 300 * 1024, 60_000, '300 KiB of output');
    const old = await b.request('sub', { sid: s.id, since: S });
    assert.equal(old.mode, 'snapshot');
    assert.deepEqual(Object.keys(old.snapshot).slice(0, 6), ['vt', 'cols', 'rows', 'alt', 'cursor', 'lines']);
    // unsub stops data.
    await waitFor(async () => {
      const n = dataAfter(b, s.id).length;
      await delay(500);
      return dataAfter(b, s.id).length === n;
    }, 60_000, 'output settled');
    assert.equal(await b.request('unsub', { sid: s.id }), true);
    const bFrom = b.msgs.length;
    await v1.request('input', { sid: s.id, d: echoLine('after-unsub') });
    await v1.waitOutput(s.id, /after-unsub/);
    await delay(300);
    assert.equal(dataAfter(b, s.id, bFrom).length, 0, 'no data after unsub');
    // Echo latency of the first chunk (leading edge).
    const lat = [];
    for (let i = 0; i < 6; i++) {
      const at = a.msgs.length;
      const t0 = performance.now();
      a.notify('input', { sid: s.id, d: i % 2 ? '\b' : 'a' });
      await a.next((m) => m?.t === 'evt' && m.ev === 'data' && m.sid === s.id, 5000, at);
      lat.push(performance.now() - t0);
      await delay(100);
    }
    assert.ok(Math.min(...lat) < 50, `echo latency ${lat.map((x) => x.toFixed(1)).join(', ')} ms`);
    await a.request('kill', { sid: s.id });
    for (const c of [a, b, v1]) c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 2. Backpressure
  // ---------------------------------------------------------------------------------------------
  test('backpressure: a subscriber that never reads is closed; another keeps receiving', { timeout: 240_000 }, async () => {
    const host = await startPtyd();
    const good = await v2(host);
    const prog =
      "setTimeout(()=>{let i=0;const f=()=>{while(i<4e6){const ok=process.stdout.write(String(i++).padStart(12,'0')+' '.repeat(80)+'\\n');if(!ok)return process.stdout.once('drain',f);}};f();},1500)";
    const s = await good.request('spawn', { ...nodeProgram(prog), cwd: newDir('cwd'), cols: 1000, rows: 500 });
    const slow = await v2(host);
    await slow.request('sub', { sid: s.id });
    slow.sock.pause();
    await good.request('sub', { sid: s.id });
    assert.equal((await good.request('status')).clients, 2);
    // A paused socket does not read the close, so watch the host's own client count.
    await waitFor(async () => (await good.request('status')).clients === 1, 180_000, 'the stalled connection closed by the host');
    slow.sock.resume();
    assert.ok(await closesWithin(slow, 30_000), 'the stalled connection is still open');
    const seqAtClose = dataAfter(good, s.id).at(-1)?.seq ?? 0;
    await waitFor(() => (dataAfter(good, s.id).at(-1)?.seq ?? 0) > seqAtClose, 30_000, 'the other connection keeps receiving');
    assert.equal(good.closedFlag, false);
    await good.request('kill', { sid: s.id });
    good.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 3. Storage
  // ---------------------------------------------------------------------------------------------
  test('storage: meta.json fields; the log decodes to the stream', { timeout: 120_000 }, async () => {
    const host = await startPtyd();
    const c = await v2(host);
    const s = await spawnShell(c, newDir('cwd'));
    const r0 = await c.request('sub', { sid: s.id, since: 0 });
    const from = c.lastResAt;
    for (let i = 0; i < 5; i++) await c.request('input', { sid: s.id, d: echoLine(`stored-${i}-${'é'.repeat(i)}`) });
    await waitFor(() => /stored-4/.test(dataAfter(c, s.id, from).map((e) => e.d).join('')), 20_000, 'output');
    await delay(500);
    assert.equal(await c.request('checkpoint'), true);
    const meta = readMeta(host.data, s.uid);
    for (const k of ['v', 'uid', 'id', 'createdAt', 'startedAt', 'title', 'titleSet', 'shell', 'args', 'cwd', 'cwdNow', 'cols', 'rows', 'profile', 'mirrorWindowId',
      'exited', 'exitCode', 'signal', 'endedAt', 'endReason', 'seq', 'lastOutputAt', 'checkpointAt', 'holder', 'proxyOf', 'claude', 'restoreCount', 'logs']) {
      assert.ok(k in meta, `meta.json has ${k}`);
    }
    assert.equal(meta.v, 1);
    assert.equal(meta.uid, s.uid);
    assert.equal(meta.id, s.id);
    assert.equal(meta.createdAt, s.createdAt);
    assert.deepEqual(meta.args, []);
    assert.equal(meta.exited, false);
    assert.equal(meta.endReason, null);
    assert.equal(meta.profile, 'shell');
    assert.equal(meta.holder.kind, 'ptyd');
    assert.equal(meta.holder.pid, host.pid);
    assert.equal(meta.holder.bootId, c.ready.host.bootId);
    assert.ok(!('env' in meta), 'env is never stored');
    // The log segments, decoded here, equal the stream.
    const stream = Buffer.from(attachText(r0) + dataAfter(c, s.id, from).map((e) => e.d).join(''), 'utf8');
    assert.equal(r0.mode, 'delta');
    const segs = await readLogSegments(sessionDir(host.data, s.uid));
    assert.ok(segs.length > 0, 'log segments');
    assert.equal(segs[0].startSeq, 0);
    let at = 0;
    for (const seg of segs) {
      assert.equal(seg.startSeq, at, 'contiguous segments');
      at += seg.raw.length;
    }
    const logged = Buffer.concat(segs.map((x) => x.raw));
    assert.ok(logged.length > 0 && logged.length <= stream.length, `logged ${logged.length} of ${stream.length} bytes`);
    assert.ok(logged.equals(stream.subarray(0, logged.length)), 'log == stream');
    await c.request('kill', { sid: s.id });
    c.close();
  });

  test('storage: --test-log-cap rotates (snapshot first); --test-total-cap evicts exited sessions first', { timeout: 180_000 }, async () => {
    const host = await startPtyd({ args: ['--test-log-cap', '65536', '--test-total-cap', String(400 * 1024)] });
    const c = await v2(host);
    // Random lines: the caps count the deflated files (§4.3), and repeated text would shrink to
    // nothing (108 bytes a line, as before). `stay` keeps the program running after its output
    // (with nothing left on the event loop Node would exit, and an exited session may be evicted).
    const print = (kb, stay) =>
      nodeProgram(`const r=require('crypto');let n=0;const t=setInterval(()=>{for(let i=0;i<40;i++)process.stdout.write(String(n++).padStart(8,'0')+r.randomBytes(75).toString('base64').slice(0,99)+'\\n');if(n*108>${kb}*1024){clearInterval(t);${stay ? 'setInterval(()=>{},1<<30)' : 'process.exit(0)'}}},5)`);
    const cwd = newDir('cwd');
    // An exited session with output on disk.
    const gone = await c.request('spawn', { ...print(150, false), cwd, cols: 120, rows: 30 });
    await c.waitEvent('exit', gone.id, () => true, 60_000);
    await delay(3500); // the exit is committed 3 s later
    // A live session that writes enough to rotate and to pass the total cap.
    const live = await c.request('spawn', { ...print(400, true), cwd, cols: 120, rows: 30 });
    await waitFor(async () => (await find(c, live.id)).seq > 380 * 1024, 90_000, 'live output');
    await c.request('checkpoint');
    const meta = readMeta(host.data, live.uid);
    assert.ok(meta.logs.some((l) => l.startSeq > 0), `rotated: ${JSON.stringify(meta.logs)}`);
    assert.ok(fs.existsSync(path.join(sessionDir(host.data, live.uid), 'snapshot.json')), 'snapshot written before rotation');
    for (const l of meta.logs) {
      const file = path.join(sessionDir(host.data, live.uid), l.file);
      if (!fs.existsSync(file)) continue; // GC may drop the inactive file of a live session
      const size = fs.statSync(file).size;
      assert.ok(size <= 65536 + 70 * 1024, `${l.file} is ${size} bytes`);
    }
    await c.waitEvent('removed', gone.id, () => true, 60_000);
    assert.ok(!fs.existsSync(sessionDir(host.data, gone.uid)), 'the exited session was evicted');
    assert.ok(fs.existsSync(sessionDir(host.data, live.uid)), 'live sessions are never removed');
    assert.equal(c.events('removed', live.id).length, 0);
    await c.request('kill', { sid: live.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 4. Reboot simulation
  // ---------------------------------------------------------------------------------------------

  /** ptyd A with S1 (default shell, cd'd into work/sub) and S2 (a shell running the fake Claude). */
  async function bootA({ home = newDir('home'), data = newDir('data'), bootId = 'b1', policy = null, args = [] } = {}) {
    const fake = fakeClaudeDir();
    const work = newDir('work');
    const sub = path.join(work, 'sub');
    fs.mkdirSync(sub);
    const A = await startPtyd({ home, data, args: ['--test-boot-id', bootId, '--test-path', fake, ...args] });
    const c = await v2(A);
    const s1Shell = IS_WIN ? 'powershell.exe' : 'sh';
    const s1 = await c.request('spawn', { shell: s1Shell, cwd: work, cols: 200, rows: 30 });
    await c.request('input', { sid: s1.id, d: 'cd sub\r' });
    await waitCwd(c, data, s1, sub);
    const s2 = await spawnShell(c, work);
    const id = uuid();
    await c.request('input', { sid: s2.id, d: `claude --session-id ${id}\r` });
    await waitScreen(c, s2.id, new RegExp(`FAKE CLAUDE --session-id ${id}`));
    const m2 = await waitMeta(c, s2.id, (m) => m.claude?.running === true, 30_000, 'claude.running');
    assert.equal(m2.claude.sessionId, id);
    assert.equal(m2.claude.source, 'argv');
    if (policy) assert.equal(await c.request('policy', { restoreAfterRestart: policy }), true);
    assert.equal(await c.request('checkpoint'), true);
    const before = await listOf(c);
    c.close();
    return { A, home, data, work, sub, fake, s1: before.find((x) => x.id === s1.id), s2: before.find((x) => x.id === s2.id), claudeId: id };
  }

  test('reboot simulation: shells come back in their folder, Claude is resumed', { timeout: 240_000 }, async () => {
    const r = await bootA();
    r.A.hardKill();
    await r.A.waitExit();
    const B = await startPtyd({ home: r.home, data: r.data, args: ['--test-boot-id', 'b2', '--test-path', r.fake] });
    const c = await v2(B);
    for (const old of [r.s1, r.s2]) {
      const m = await waitMeta(c, old.id, (x) => x.exited === false && x.restored, 60_000, 'restore');
      assert.equal(m.uid, old.uid);
      assert.equal(m.createdAt, old.createdAt);
      assert.ok(m.startedAt > old.startedAt);
      assert.notEqual(m.pid, old.pid);
      assert.equal(m.restored.reason, 'restart');
      assert.equal(m.dormant, null);
    }
    await waitScreen(c, r.s1.id, /Ended by restart \d\d:\d\d \u00b7 restarted \d\d:\d\d/);
    const from = c.msgs.length;
    await c.request('input', { sid: r.s1.id, d: pwdLine(r.s1.shell) });
    // Case-insensitive on Windows only: the temp folder names have upper-case letters.
    const s1Out = () => dataAfter(c, r.s1.id, from).map((e) => e.d).join('');
    const inSub = () => (IS_WIN ? s1Out().toLowerCase().includes(r.sub.toLowerCase()) : s1Out().includes(r.sub) || s1Out().includes(realOr(r.sub)));
    await waitFor(inSub, 20_000, 'S1 in work/sub').catch((e) => {
      throw new Error(`${e.message}; S1 printed ${JSON.stringify(s1Out().slice(-600))}`);
    });
    await waitScreen(c, r.s2.id, new RegExp(`FAKE CLAUDE --resume ${r.claudeId}`), 40_000);
    c.close();
  });

  test('reboot simulation, policy "ask": dormant sessions; input refused; restore; kill removes the folder', { timeout: 240_000 }, async () => {
    const r = await bootA({ policy: 'ask' });
    r.A.hardKill();
    await r.A.waitExit();
    const B = await startPtyd({ home: r.home, data: r.data, args: ['--test-boot-id', 'b2', '--test-path', r.fake] });
    const c = await v2(B);
    await delay(3000);
    for (const old of [r.s1, r.s2]) {
      const m = await find(c, old.id);
      assert.equal(m.exited, true);
      assert.equal(m.exitCode, null);
      assert.equal(m.dormant.reason, 'restart');
      assert.equal(m.dormant.restorable, true);
      assert.deepEqual(Object.keys(m.dormant), ['endedAt', 'reason', 'restorable', 'lastCwd', 'claude']);
      await assert.rejects(c.request('input', { sid: old.id, d: 'x' }), { message: 'session has exited' });
    }
    assert.equal((await find(c, r.s2.id)).dormant.claude, true);
    assert.ok(SAME_PATH((await find(c, r.s1.id)).dormant.lastCwd, r.sub));
    // A dormant session shows its last screen read-only.
    const snap = await c.request('snapshot', { sid: r.s2.id });
    assert.match(attachText(snap), /FAKE CLAUDE/);
    const m = await c.request('restore', { sid: r.s1.id });
    assert.equal(m.exited, false);
    assert.equal(m.restored.reason, 'restart');
    await assert.rejects(c.request('restore', { sid: r.s1.id }), { message: 'terminal is not dormant' });
    await assert.rejects(c.request('restore', { sid: 'p999' }), { message: 'no such session: p999' });
    assert.equal(await c.request('kill', { sid: r.s2.id }), true);
    await waitFor(() => !fs.existsSync(sessionDir(r.data, r.s2.uid)), 10_000, 'dormant folder deleted');
    c.close();
  });

  test('reboot simulation, crash: same boot → "crash", restored once; a second crash in the window stays dormant', { timeout: 240_000 }, async () => {
    const home = newDir('home');
    const data = newDir('data');
    const A = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const a = await v2(A);
    const s = await spawnShell(a, newDir('cwd'));
    await a.request('checkpoint');
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const b = await v2(B);
    const m = await waitMeta(b, s.id, (x) => x.exited === false && x.restored, 60_000, 'restore after a crash');
    assert.equal(m.restored.reason, 'crash');
    await b.request('checkpoint');
    b.close();
    B.hardKill();
    await B.waitExit();
    const C = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const c = await v2(C);
    await delay(4000);
    const d = await find(c, s.id);
    assert.equal(d.exited, true);
    assert.equal(d.dormant.reason, 'crash');
    assert.equal(d.dormant.restorable, true);
    c.close();
    C.hardKill(); // never shutdown here: without keepStore it deletes the session folders
    await C.waitExit();
    // Outside the guard window (the clock is moved 11 minutes on), a fresh crash is restored again.
    const D = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const dc = await v2(D);
    await dc.request('restore', { sid: s.id });
    await dc.request('checkpoint');
    dc.close();
    D.hardKill();
    await D.waitExit();
    const E = await startPtyd({ home, data, args: ['--test-boot-id', 'b1', '--test-now-offset', String(11 * 60 * 1000)] });
    const e = await v2(E);
    const back = await waitMeta(e, s.id, (x) => x.exited === false && x.restored, 60_000, 'restore after the guard window');
    assert.equal(back.restored.reason, 'crash');
    e.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 5. Adopt Node
  // ---------------------------------------------------------------------------------------------
  test('adopt a Node ptyhost: same ids, proxied, input/kill forwarded, drained, then the legacy face', { timeout: 240_000 }, async () => {
    const home = newDir('home');
    const node = await startNodeHost({ home });
    const nc = await node.connect();
    const cwd = newDir('cwd');
    const n1 = await nc.request('spawn', { shell: TEST_SHELL, args: [], cwd, cols: 120, rows: 30 });
    const n2 = await nc.request('spawn', { shell: TEST_SHELL, args: [], cwd, cols: 120, rows: 30 });
    await nc.request('input', { sid: n1.id, d: echoLine('before-adopt') });
    await nc.waitOutput(n1.id, /before-adopt/);
    const info0 = node.v1Info();
    const P = await startPtyd({ home, adopt: true, legacy: true });
    const c = await v2(P);
    for (const n of [n1, n2]) {
      const m = c.ready.sessions.find((x) => x.id === n.id);
      assert.ok(m, `${n.id} adopted`);
      assert.equal(m.createdAt, n.createdAt);
      assert.equal(m.proxied, 'node');
      assert.equal(m.conpty, null, 'the Node host does not report its ConPTY');
    }
    assert.deepEqual(c.ready.host.upstreams.map((u) => u.kind), ['node']);
    assert.match(attachText(await c.request('snapshot', { sid: n1.id })), /before-adopt/);
    const at = await c.request('sub', { sid: n2.id });
    const from = c.lastResAt;
    await c.request('input', { sid: n2.id, d: echoLine('via-ptyd') });
    await waitFor(() => /via-ptyd/.test(dataAfter(c, n2.id, from).map((e) => e.d).join('')), 20_000, 'echo through ptyd');
    assertContiguous(dataAfter(c, n2.id, from), at.seq);
    assert.ok(dataAfter(c, n2.id, from).at(-1).seq > at.seq, 'seq grows');
    assert.deepEqual(node.v1Info(), info0, 'ptyhost.json unchanged while Node lives');
    // kill through ptyd → exit.
    await c.request('kill', { sid: n1.id });
    await c.waitEvent('exit', n1.id);
    await nc.waitEvent('exit', n1.id);
    nc.close();
    // The last Node session ends → Node gets shutdown and exits; then ptyd holds the legacy face.
    await c.request('kill', { sid: n2.id });
    await node.waitExit(60_000);
    await waitFor(() => node.v1Info()?.pid === P.pid, 30_000, 'ptyd writes ptyhost.json');
    const legacy = node.v1Info();
    assert.equal(legacy.pipe, defaultPipeName(home));
    assert.equal(legacy.protocol, 1);
    const mine = await spawnShell(c, cwd);
    const t = await connectPtyHost({ pipe: legacy.pipe, configDir: home });
    assert.ok(t.hello.sessions.some((x) => x.id === mine.id), 'the legacy face lists ptyd sessions');
    t.close();
    const st = await c.request('status');
    assert.equal(st.legacy.on, true);
    await c.request('kill', { sid: mine.id });
    c.close();
    await P.shutdown();
    assert.equal(node.v1Info(), null, 'the legacy face removes ptyhost.json on exit');
  });

  // ---------------------------------------------------------------------------------------------
  // 6. Adopt an older ptyd
  // ---------------------------------------------------------------------------------------------
  test('adopt an older ptyd: same id, seq continues, old one drains and exits', { timeout: 180_000 }, async () => {
    const home = newDir('home');
    const data = newDir('data');
    const old = await startPtyd({ home, data, args: ['--test-version', '1.9.0'] });
    const oc = await v2(old);
    const x = await spawnShell(oc, newDir('cwd'));
    await oc.request('sub', { sid: x.id });
    await oc.request('input', { sid: x.id, d: echoLine('old-host') });
    await oc.waitOutput(x.id, /old-host/);
    await delay(500);
    const before = await find(oc, x.id);
    const s0 = before.seq;
    const neu = await startPtyd({ home, data, adopt: true });
    const c = await v2(neu);
    const m = c.ready.sessions.find((s) => s.id === x.id);
    assert.ok(m, 'X listed with the same id');
    assert.equal(m.createdAt, x.createdAt);
    assert.equal(m.proxied, 'ptyd:1.9.0');
    // The adopted terminal keeps the ConPTY it was started on, and reports it (inbox / bundled / null).
    assert.equal(m.conpty, before.conpty);
    const at = await c.request('sub', { sid: x.id });
    assert.ok(at.seq >= s0);
    const from = c.lastResAt;
    await c.request('input', { sid: x.id, d: echoLine('new-host') });
    await waitFor(() => /new-host/.test(dataAfter(c, x.id, from).map((e) => e.d).join('')), 20_000, 'echo through the new ptyd');
    const evs = dataAfter(c, x.id, from);
    assert.ok(evs[0].seq > s0);
    assertContiguous(evs, at.seq);
    const st = await oc.request('status');
    assert.equal(st.draining, true);
    await assert.rejects(spawnShell(oc, newDir('cwd')), { message: 'pty host is draining' });
    // The drain ends with shutdown {ifIdle}, which another client (this one) would block.
    oc.close();
    await c.request('kill', { sid: x.id });
    await old.waitExit(60_000);
    assert.ok(!listPtydInfo(data).some((i) => i.version === '1.9.0'), 'ptyd-1.9.0.json is gone');
    assert.ok(!fs.existsSync(path.join(data, 'ptyd', 'ptyd-1.9.0.json')));
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 7. procs and busy
  // ---------------------------------------------------------------------------------------------
  test('procs: busy false at the prompt, true while a program runs', { timeout: 90_000 }, async () => {
    const host = await startPtyd();
    const c = await v2(host);
    const s = await spawnShell(c, newDir('cwd'));
    await c.request('input', { sid: s.id, d: echoLine('prompt-ready') });
    await waitScreen(c, s.id, /prompt-ready/);
    await delay(500);
    const idle = await c.request('procs', { sid: s.id });
    assert.deepEqual(Object.keys(idle), ['busy', 'programs', 'claude']);
    assert.equal(idle.busy, false);
    assert.deepEqual(idle.programs, []);
    assert.equal(idle.claude, null);
    await c.request('input', { sid: s.id, d: sleepLine(5) });
    const busy = await waitFor(async () => {
      const p = await c.request('procs', { sid: s.id });
      return p.busy ? p : null;
    }, 5000, 'busy');
    assert.ok(busy.programs.includes(IS_WIN ? 'ping' : 'sleep'), JSON.stringify(busy.programs));
    assert.ok(busy.programs.length <= 5);
    await waitFor(async () => !(await c.request('procs', { sid: s.id })).busy, 15_000, 'idle again');
    await c.request('kill', { sid: s.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 8. Claude hook and the Claude profile
  // ---------------------------------------------------------------------------------------------
  test('hook claude writes claude.json (no stdout, exit 0); the scan reports source "hook"; profile settings shape', { timeout: 120_000 }, async () => {
    const fake = fakeClaudeDir();
    const host = await startPtyd({ args: ['--test-path', fake] });
    const c = await v2(host);
    const work = newDir('work');
    const s = await spawnShell(c, work);
    const first = uuid();
    await c.request('input', { sid: s.id, d: `claude --session-id ${first}\r` });
    await waitMeta(c, s.id, (m) => m.claude?.running === true, 30_000, 'claude.running');
    const dir = sessionDir(host.data, s.uid);
    const second = uuid();
    const input = JSON.stringify({ hook_event_name: 'SessionStart', session_id: second, transcript_path: path.join(work, 't.jsonl'), cwd: work, source: 'resume' });
    const r = runPtydSync(['hook', 'claude', '--dir', dir.replace(/\\/g, '/')], input);
    assert.equal(r.code, 0, r.stderr);
    assert.equal(r.stdout, '');
    const hook = JSON.parse(fs.readFileSync(path.join(dir, 'claude.json'), 'utf8'));
    assert.equal(hook.event, 'SessionStart');
    assert.equal(hook.sessionId, second);
    assert.ok(SAME_PATH(hook.cwd, work));
    assert.equal(typeof hook.at, 'number');
    // The hook file is read by the next scan (§4.8): every 2 s after input or output, else every
    // 30 s. The fake Claude is quiet now, so a keypress starts the fast ticks; waiting out the idle
    // tick would race this 30 s timeout.
    await c.request('input', { sid: s.id, d: ' ' });
    const m = await waitMeta(c, s.id, (x) => x.claude?.source === 'hook', 30_000, 'claude.source hook');
    assert.equal(m.claude.sessionId, second);
    // Not a TermPocket session folder → still exit 0, nothing written.
    const stray = newDir('stray');
    assert.equal(runPtydSync(['hook', 'claude', '--dir', stray], input).code, 0);
    assert.ok(!fs.existsSync(path.join(stray, 'claude.json')));
    // The Claude profile: settings with one command string, forward slashes, no args key.
    const p = await c.request('spawn', { profile: 'claude', cwd: work, cols: 200, rows: 30 });
    assert.equal(p.profile, 'claude');
    const settingsFile = path.join(sessionDir(host.data, p.uid), 'claude-settings.json');
    await waitFor(() => fs.existsSync(settingsFile), 10_000, 'claude-settings.json');
    const settings = JSON.parse(fs.readFileSync(settingsFile, 'utf8'));
    for (const ev of ['SessionStart', 'SessionEnd']) {
      const h = settings.hooks[ev][0].hooks[0];
      assert.deepEqual(Object.keys(h).sort(), ['command', 'type']);
      assert.equal(h.type, 'command');
      assert.equal(typeof h.command, 'string');
      assert.ok(!h.command.includes('\\'), h.command);
      assert.match(h.command, /^".+" hook claude --dir ".+"$/);
      const exe = h.command.slice(1, h.command.indexOf('"', 1));
      assert.ok(path.isAbsolute(exe) && exe.endsWith(`/${path.basename(PTYD_BIN)}`), h.command);
    }
    await waitScreen(c, p.id, /FAKE CLAUDE --session-id [0-9a-f-]{36} --settings /, 30_000);
    const pm = await waitMeta(c, p.id, (x) => x.claude?.running === true, 30_000, 'profile claude');
    assert.match(pm.claude.sessionId, UUID_RE);
    await c.request('kill', { sid: s.id });
    await c.request('kill', { sid: p.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 8b. Handoff (ptyd 2.2.0): restore {resume}, the resume op, the Claude gate, spawn seed and
  // claudeResume
  // ---------------------------------------------------------------------------------------------

  /** A rebooted host B over bootA's folders (policy "ask": every session stays dormant). */
  async function rebootAsk() {
    const r = await bootA({ policy: 'ask' });
    r.A.hardKill();
    await r.A.waitExit();
    const B = await startPtyd({ home: r.home, data: r.data, args: ['--test-boot-id', 'b2', '--test-path', r.fake] });
    const c = await v2(B);
    await waitMeta(c, r.s2.id, (m) => m.dormant?.claude === true, 30_000, 'dormant with Claude');
    return { ...r, B, c };
  }

  test('handoff: restore {resume:false} types no resume; the resume op does, once; its errors', { timeout: 240_000 }, async () => {
    const r = await rebootAsk();
    const { c } = r;
    assert.ok(c.ready.host.features.includes('claudeResume'));
    const m = await c.request('restore', { sid: r.s2.id, resume: false });
    assert.equal(m.exited, false);
    assert.equal(m.claude.sessionId, r.claudeId);
    assert.equal(m.claude.resumeWaiting, false);
    await waitScreen(c, r.s2.id, /Claude was running here/);
    await delay(3000);
    assert.doesNotMatch(attachText(await c.request('snapshot', { sid: r.s2.id })), /FAKE CLAUDE --resume/);
    // A terminal without a conversation, an unknown one.
    await c.request('restore', { sid: r.s1.id });
    await assert.rejects(c.request('resume', { sid: r.s1.id }), { message: 'no conversation' });
    await assert.rejects(c.request('resume', { sid: 'p999' }), { message: 'no such session: p999' });
    assert.equal(await c.request('resume', { sid: r.s2.id }), true);
    await waitScreen(c, r.s2.id, new RegExp(`FAKE CLAUDE --resume ${r.claudeId}`), 40_000);
    await assert.rejects(c.request('resume', { sid: r.s2.id }), { message: 'claude is running' });
    c.close();
  });

  test('handoff: with claudeGate a restore waits (resumeWaiting, no hint); resume {fromPath, fork}', { timeout: 240_000 }, async () => {
    const r = await rebootAsk();
    const { c } = r;
    assert.equal(await c.request('policy', { restoreAfterRestart: 'ask', historyOnDisk: true, claudeGate: true }), true);
    const stored = JSON.parse(fs.readFileSync(path.join(r.data, 'ptyd', 'policy.json'), 'utf8'));
    assert.equal(stored.claudeGate, true);
    assert.deepEqual(stored.claudeLaunch, {});
    const m = await c.request('restore', { sid: r.s2.id, resume: false });
    assert.equal(m.exited, false);
    assert.equal(m.claude.sessionId, r.claudeId);
    assert.equal(m.claude.running, false);
    assert.equal(m.claude.resumeWaiting, true);
    await delay(3000);
    assert.doesNotMatch(attachText(await c.request('snapshot', { sid: r.s2.id })), /FAKE CLAUDE --resume|Claude was running here/);
    assert.equal((await find(c, r.s2.id)).claude.resumeWaiting, true);
    // A transcript outside the allowed folders is refused; one under <data>/sync/claude/ is typed.
    const outside = path.join(newDir('elsewhere'), 'x.jsonl');
    fs.writeFileSync(outside, '{}\n');
    await assert.rejects(c.request('resume', { sid: r.s2.id, fromPath: outside }), { message: 'no conversation' });
    const synced = path.join(r.data, 'sync', 'claude', r.claudeId, 'x.jsonl');
    fs.mkdirSync(path.dirname(synced), { recursive: true });
    fs.writeFileSync(synced, '{}\n');
    assert.equal(await c.request('resume', { sid: r.s2.id, fromPath: synced, fork: true }), true);
    await waitScreen(c, r.s2.id, /FAKE CLAUDE --resume \S*x\.jsonl --fork-session/, 40_000);
    await waitMeta(c, r.s2.id, (x) => x.claude?.resumeWaiting === false, 30_000, 'resumeWaiting cleared');
    c.close();
  });

  test('handoff: spawn with a sanitized seed and its marker, and claudeResume through a launcher', { timeout: 180_000 }, async () => {
    const fake = fakeClaudeDir();
    // A launcher, as claudeLaunch names one: it prints a mark, then runs the fake Claude.
    if (IS_WIN) fs.writeFileSync(path.join(fake, 'claude-x.cmd'), '@ECHO off\r\nECHO LAUNCHER-X\r\nCALL "%~dp0claude.cmd" %*\r\n');
    else fs.writeFileSync(path.join(fake, 'claude-x'), '#!/bin/sh\necho LAUNCHER-X\nexec "$(dirname "$0")/claude" "$@"\n', { mode: 0o755 });
    const host = await startPtyd({ args: ['--test-path', fake] });
    const c = await v2(host);
    const work = newDir('work');
    const id = uuid();
    const seed = 'old screen\x1b[c\x1b]52;c;aGk=\x07\x1bP$qm\x1b\\\x1b[1mbold\x1b[0m\r\n';
    const marker = '-- from the Mac --';
    const s = await spawnShell(c, work, {
      seed,
      seedMarker: `${marker}\x1b[2J`,
      claudeResume: { sessionId: id, args: ['--model', 'opus', '--verbose'], cmd: 'claude-x' },
    });
    assert.equal(s.claude.running, true);
    assert.equal(s.claude.sessionId, id);
    assert.equal(s.claude.source, 'profile');
    assert.deepEqual(s.claude.args, ['--model', 'opus']);
    // The seed comes first, sanitized (no query, no clipboard, no DECRQSS; SGR kept), then the marker.
    const raw = attachText(await c.request('sub', { sid: s.id, raw: true }));
    const markerAt = raw.indexOf(`\x1b[2m${marker}[2J\x1b[22m`);
    assert.ok(markerAt > 0, JSON.stringify(raw.slice(0, 600)));
    const seeded = raw.slice(0, markerAt);
    assert.ok(seeded.startsWith('old screen'), JSON.stringify(seeded));
    assert.ok(seeded.includes('\x1b[1mbold\x1b[0m'), JSON.stringify(seeded));
    for (const gone of ['\x1b[c', ']52;', '\x1bP']) assert.ok(!seeded.includes(gone), JSON.stringify(gone));
    await waitScreen(c, s.id, /LAUNCHER-X/, 30_000);
    await waitScreen(c, s.id, new RegExp(`FAKE CLAUDE --resume ${id} --model opus --settings `), 30_000);
    // The same conversation again: it is being resumed there. Bad parameters start nothing.
    await assert.rejects(spawnShell(c, work, { claudeResume: { sessionId: id } }), { message: 'resumed elsewhere' });
    await assert.rejects(spawnShell(c, work, { claudeResume: { sessionId: 'nope' } }), { message: 'claudeResume: invalid sessionId' });
    await assert.rejects(spawnShell(c, work, { claudeResume: { sessionId: uuid(), cmd: 'a b' } }), { message: 'claudeResume: invalid cmd' });
    await assert.rejects(spawnShell(c, work, { shell: process.execPath, claudeResume: { sessionId: uuid() } }), { message: 'shell not supported' });
    await assert.rejects(spawnShell(c, work, { seed: 'x'.repeat(1024 * 1024 + 1) }), { message: 'seed too large' });
    assert.deepEqual((await listOf(c)).map((x) => x.id), [s.id]);
    await c.request('kill', { sid: s.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 9. Ctrl+C reaches programs
  // ---------------------------------------------------------------------------------------------
  test('Ctrl+C reaches programs (ptyd in its own process group, as the host launches it)', { timeout: 120_000 }, async () => {
    const host = await startPtyd({ detached: true });
    const c = await v2(host);
    const s = await spawnShell(c, newDir('cwd'));
    await c.request('input', { sid: s.id, d: echoLine('ready-9') });
    await waitScreen(c, s.id, /ready-9/);
    await c.request('input', { sid: s.id, d: IS_WIN ? 'ping -n 30 127.0.0.1\r' : 'sleep 30\r' });
    await waitFor(async () => (await c.request('procs', { sid: s.id })).busy, 10_000, 'the program runs');
    await c.request('input', { sid: s.id, d: '\x03' });
    const from = c.msgs.length;
    await c.request('input', { sid: s.id, d: echoLine('back-9') });
    await waitFor(() => /back-9/.test(dataAfter(c, s.id, from).map((e) => e.d).join('')), 2500, 'the prompt back within 2 s');
    if (IS_MAC) {
      // A 4 MiB paste into a program that does not read, then Ctrl+C: the queue is dropped for it.
      await c.request('input', { sid: s.id, d: 'sleep 30 | cat\r' });
      await waitFor(async () => (await c.request('procs', { sid: s.id })).busy, 10_000, 'sleep | cat runs');
      for (let i = 0; i < 4; i++) c.notify('input', { sid: s.id, d: 'x'.repeat(1024 * 1024 - 64) });
      await delay(300);
      await c.request('input', { sid: s.id, d: '\x03' });
      const from2 = c.msgs.length;
      await delay(300);
      await c.request('input', { sid: s.id, d: echoLine('back-9b') });
      await waitFor(() => /back-9b/.test(dataAfter(c, s.id, from2).map((e) => e.d).join('')), 3000, 'the prompt back after the paste');
    }
    await c.request('kill', { sid: s.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 10. No fd leaks (macOS)
  // ---------------------------------------------------------------------------------------------
  test('no pty fd leaks between sessions (macOS)', { skip: IS_MAC ? false : 'macOS only', timeout: 60_000 }, async () => {
    const host = await startPtyd();
    const c = await v2(host);
    const s1 = await spawnShell(c, newDir('cwd'));
    const s2 = await spawnShell(c, newDir('cwd'));
    const p1 = await waitMeta(c, s1.id, (m) => m.pid, 10_000, 'pid');
    const p2 = await waitMeta(c, s2.id, (m) => m.pid, 10_000, 'pid');
    const lsof = (pid) => execFileSync('lsof', ['-p', String(pid)], { encoding: 'utf8' });
    const tty1 = (lsof(p1.pid).match(/\/dev\/ttys\d+/) || [])[0];
    assert.ok(tty1, 'S1 has a tty');
    const out2 = lsof(p2.pid);
    assert.ok(!out2.includes('/dev/ptmx'), 'no pty master in S2');
    assert.ok(!out2.includes(tty1), "no fd of S1's pty in S2");
    await c.request('kill', { sid: s1.id });
    await c.request('kill', { sid: s2.id });
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 11. Shutdown race
  // ---------------------------------------------------------------------------------------------
  test('shutdown race: exits during end-session stay restorable; a normal exit stays exited', { timeout: 240_000 }, async () => {
    const fake = fakeClaudeDir();
    const home = newDir('home');
    const data = newDir('data');
    const A = await startPtyd({ home, data, args: ['--test-boot-id', 'b1', '--test-path', fake, '--test-end-session'] });
    const a = await v2(A);
    const s2 = await spawnShell(a, newDir('work'));
    const id = uuid();
    await a.request('input', { sid: s2.id, d: `claude --session-id ${id}\r` });
    const running = await waitMeta(a, s2.id, (m) => m.claude?.running === true && m.pid, 30_000, 'claude.running');
    // Shell that exits normally (the variant without `ending`).
    const s3 = await spawnShell(a, newDir('work'));
    await a.request('input', { sid: s3.id, d: 'exit\r' });
    await a.waitEvent('exit', s3.id);
    await delay(4000);
    // Run the WM_QUERYENDSESSION / SIGTERM path (test hook), then the shell and Claude die first.
    fs.writeFileSync(path.join(data, 'ptyd', 'test-end-session'), '1');
    await waitFor(() => fs.existsSync(path.join(data, 'ptyd', 'test-end-session.done')), 15_000, 'end-session ran');
    killTree(running.pid);
    await a.waitEvent('exit', s2.id, () => true, 15_000);
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, args: ['--test-boot-id', 'b1', '--test-path', fake] });
    const c = await v2(B);
    const m = await waitMeta(c, s2.id, (x) => x.exited === false && x.restored, 60_000, 'S2 restored');
    assert.equal(m.restored.reason, 'restart');
    await waitScreen(c, s2.id, new RegExp(`FAKE CLAUDE --resume ${id}`), 40_000);
    const e = await find(c, s3.id);
    assert.ok(e, 'S3 listed');
    assert.equal(e.exited, true);
    assert.equal(e.exitCode, 0);
    assert.equal(e.dormant, null);
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 12. Only shells come back
  // ---------------------------------------------------------------------------------------------
  test('only shells come back: a program stays dormant (restorable:false); a -Command/-c shell comes back plain', { timeout: 180_000 }, async () => {
    const home = newDir('home');
    const data = newDir('data');
    const A = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const a = await v2(A);
    const cwd = newDir('cwd');
    const prog = await a.request('spawn', { ...nodeProgram('setInterval(()=>{},1e9)'), cwd });
    const cmdShell = IS_WIN
      ? await a.request('spawn', { shell: 'powershell.exe', args: ['-NoLogo', '-Command', 'Write-Output ran-once; Start-Sleep 600'], cwd, cols: 200, rows: 30 })
      : await a.request('spawn', { shell: 'sh', args: ['-c', 'echo ran-once; sleep 600'], cwd, cols: 200, rows: 30 });
    await waitScreen(a, cmdShell.id, /ran-once/);
    await a.request('checkpoint');
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, args: ['--test-boot-id', 'b2'] });
    const c = await v2(B);
    const back = await waitMeta(c, cmdShell.id, (x) => x.exited === false && x.restored, 60_000, 'the shell restored');
    assert.equal(back.restored.reason, 'restart');
    const from = c.msgs.length;
    await c.request('sub', { sid: cmdShell.id });
    // The shell that comes back is the profile's shell itself (PowerShell on Windows, so not cmd's echo).
    const plain = IS_WIN ? "Write-Output ('plain'+'-shell')\r" : echoLine('plain-shell');
    await c.request('input', { sid: cmdShell.id, d: plain });
    await waitFor(() => /plain-shell/.test(dataAfter(c, cmdShell.id, from).map((e) => e.d).join('')), 30_000, 'an interactive shell');
    await delay(4000);
    const p = await find(c, prog.id);
    assert.equal(p.exited, true);
    assert.equal(p.dormant.restorable, false);
    assert.equal(p.restored, null, 'never auto-started');
    await assert.rejects(c.request('restore', { sid: prog.id }), (err) => err.message.startsWith('terminal cannot be restarted: '));
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 13. Re-adoption keeps the uid
  // ---------------------------------------------------------------------------------------------
  test('re-adopting a Node host after a ptyd crash keeps the uid and one session folder; seq moves on', { timeout: 180_000 }, async () => {
    const home = newDir('home');
    const data = newDir('data');
    const node = await startNodeHost({ home });
    const nc = await node.connect();
    const n = await nc.request('spawn', { shell: TEST_SHELL, args: [], cwd: newDir('cwd'), cols: 120, rows: 30 });
    nc.close();
    const A = await startPtyd({ home, data, adopt: true });
    const a = await v2(A);
    const m = a.ready.sessions.find((x) => x.id === n.id);
    assert.ok(m);
    const at = await a.request('sub', { sid: n.id });
    const from = a.lastResAt;
    await a.request('input', { sid: n.id, d: echoLine('first-proxy') });
    await waitFor(() => /first-proxy/.test(dataAfter(a, n.id, from).map((e) => e.d).join('')), 20_000, 'echo');
    await a.request('checkpoint');
    const seen = Math.max(at.seq, ...dataAfter(a, n.id, from).map((e) => e.seq));
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, adopt: true });
    const b = await v2(B);
    const m2 = b.ready.sessions.find((x) => x.id === n.id);
    assert.ok(m2, 'adopted again');
    assert.equal(m2.uid, m.uid);
    assert.ok(m2.seq > seen, `seq ${m2.seq} > ${seen}`);
    assert.equal(fs.readdirSync(path.join(data, 'sessions')).length, 1, 'one session directory');
    await b.request('kill', { sid: n.id });
    await node.waitExit(60_000);
    b.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 14. Dormant sessions survive MAX_EXITED
  // ---------------------------------------------------------------------------------------------
  test('40 dormant sessions survive 34 real exits (MAX_EXITED counts real exits only)', { timeout: 420_000 }, async (t) => {
    const home = newDir('home');
    const data = newDir('data');
    const A = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const a = await v2(A);
    const cwd = newDir('cwd');
    const dormant = [];
    for (let i = 0; i < 40; i++) dormant.push((await spawnShell(a, cwd, { cols: 80, rows: 24 })).id);
    await a.request('policy', { restoreAfterRestart: 'ask' });
    await a.request('checkpoint');
    // A shell that dies on its own before the hard kill (seen on loaded Windows runners: many consoles at once)
    // is a real exit, not a dormant session, and MAX_EXITED may prune it: only the shells still running count.
    const died = new Set(a.events('exit').map((e) => e.sid));
    if (died.size) t.diagnostic(`${died.size} of 40 shells exited on their own: ${[...died].join(', ')}`);
    const alive = dormant.filter((sid) => !died.has(sid));
    assert.ok(alive.length >= 30, `only ${alive.length} of 40 shells kept running`);
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, args: ['--test-boot-id', 'b2'] });
    const c = await v2(B);
    for (let i = 0; i < 34; i++) {
      const s = await c.request('spawn', { ...nodeProgram(''), cwd });
      await c.waitEvent('exit', s.id, () => true, 20_000);
    }
    await waitFor(() => c.events('removed').length >= 2, 30_000, 'the oldest real exits pruned');
    await delay(1000);
    const list = await listOf(c);
    const missing = alive.filter((sid) => !list.some((x) => x.id === sid));
    assert.deepEqual(missing, [], `missing after the restart (${list.length} listed)`);
    for (const sid of alive) assert.equal(list.find((x) => x.id === sid).dormant?.reason, 'restart', sid);
    assert.ok(c.events('removed').every((e) => !alive.includes(e.sid)));
    c.close();
  });

  // ---------------------------------------------------------------------------------------------
  // 15. Seq jump
  // ---------------------------------------------------------------------------------------------
  test('seq jump: after a hard kill the restored seq is past what subscribers saw, and since → snapshot', { timeout: 180_000 }, async () => {
    const home = newDir('home');
    const data = newDir('data');
    const A = await startPtyd({ home, data, args: ['--test-boot-id', 'b1'] });
    const a = await v2(A);
    const s = await spawnShell(a, newDir('cwd'));
    const at = await a.request('sub', { sid: s.id });
    const from = a.lastResAt;
    for (let i = 0; i < 3; i++) await a.request('input', { sid: s.id, d: echoLine(`seen-${i}`) });
    await waitFor(() => /seen-2/.test(dataAfter(a, s.id, from).map((e) => e.d).join('')), 20_000, 'output');
    await delay(300);
    const lastSeen = Math.max(at.seq, ...dataAfter(a, s.id, from).map((e) => e.seq));
    a.close();
    A.hardKill();
    await A.waitExit();
    const B = await startPtyd({ home, data, args: ['--test-boot-id', 'b2'] });
    const c = await v2(B);
    const m = await waitMeta(c, s.id, (x) => x.exited === false && x.restored, 60_000, 'restored');
    assert.equal(m.uid, s.uid);
    assert.ok(m.seq >= lastSeen, `restored seq ${m.seq} >= ${lastSeen}`);
    const r = await c.request('sub', { sid: s.id, since: lastSeen });
    assert.notEqual(r.mode, 'delta', 'never a delta across a seq jump');
    c.close();
  });
});
