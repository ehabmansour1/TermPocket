// Conformance 86: the `helper` part (m67-spec §5.3–5.8, §11.4; PROTOCOL.md §8, §10.19), target-neutral: on the
// "svc" stack Node runs the windows helper (winhelper.js, system.js, screen.js), on the "door" stack tp-door does
// (Node delegates `helper` and forwards sys.* proc.* power clip.* screen.* input.*); every stack asserts who
// (requireOwner). Covers the demo desktop (sys.info demo values, monitors, snapshots, frames: header bytes,
// meta-before-frame, seq and acks, monitor −1), one `[dryrun] <method> <json>` line per injecting call, held
// input released on close / screen.stop, sys.info against Node's own `os` on this runner, the proc.kill
// refusals (system pids, the engine, the services host, the terminal host, the helper), the real helper on
// Windows (JPEG grab, stream + ack, restart after a crash), the missing helper on macOS (D14) and the budgets
// of review RC4 (64 mouse moves in flight, a slow helper start).
//
// Safety: every process of every stack runs with TERMPOCKET_DRYRUN_INPUT=1 (lib.mjs), so nothing here injects
// input, runs a power action, kills a process, opens a target or writes the clipboard. The only process this
// file kills is the helper of its own temp stack (Windows), by the pid that stack's /status names.

import { test, describe, before, after } from 'node:test';
import assert from 'node:assert/strict';
import os from 'node:os';

import {
  closeAll,
  delay,
  expectedOwner,
  knobTest,
  IS_WIN,
  requireOwner,
  rpc,
  SKIP,
  SKIP_PTYD,
  STACK_KIND,
  startStack,
  waitFor,
} from './lib.mjs';

// Tests whose stack runs with a front-door knob: skipped on the release binary (node-only.json "release-binary").
const ktest = knobTest('86-screen-system.test.mjs', test);

const FILE = '86-screen-system.test.mjs';
/** D14: what every helper-backed call answers on macOS (both owners). */
const NO_HELPER = 'the windows helper is only available on Windows';
const WIN_ONLY = IS_WIN ? false : 'Windows only (D14: there is no windows helper on macOS)';
const MAC_ONLY = IS_WIN ? 'macOS only (the windows helper exists here)' : false;

// The demo machine (agent/demo.js DEMO_IDENTITY / DEMO_SYSTEM, demo.rs): constants from the contract, not imports.
const DEMO = {
  hostname: 'DEV-PC',
  user: 'you',
  ips: ['100.101.102.103', '10.0.0.24'],
  os: 'Windows 11 Pro',
  release: '10.0.26100',
  arch: 'x64',
  cpuModel: '12th Gen Intel(R) Core(TM) i7-12700H',
  cpuCount: 20,
  memTotal: 32 * 1024 ** 3,
  memFree: 13.6 * 1024 ** 3,
  uptimeSec: 3 * 86400 + 4 * 3600 + 12 * 60,
};
const DEMO_MONITOR = { index: 0, name: '\\\\.\\DISPLAY1', x: 0, y: 0, width: 1920, height: 1080, primary: true };
const DEMO_ALL = { index: -1, name: 'All displays', x: 0, y: 0, width: 1920, height: 1080, primary: false };
const DEMO_BATTERY = { percent: 84, charging: true };

const statusOf = async (stack) => (await fetch(`http://127.0.0.1:${stack.port}/status`)).json();

/** `promise` rejects with exactly `message`. */
async function rejectsText(promise, message, what = message) {
  await assert.rejects(promise, (err) => {
    assert.equal(err.message, message, what);
    return true;
  });
}

/** Width/height from a JPEG's SOF marker, or null. */
function jpegSize(jpeg) {
  let i = 2;
  while (i + 9 < jpeg.length) {
    if (jpeg[i] !== 0xff) return null;
    const marker = jpeg[i + 1];
    const len = jpeg.readUInt16BE(i + 2);
    if (marker >= 0xc0 && marker <= 0xc3) return { height: jpeg.readUInt16BE(i + 5), width: jpeg.readUInt16BE(i + 7) };
    i += 2 + len;
  }
  return null;
}

const isJpeg = (buf) => buf.length > 4 && buf[0] === 0xff && buf[1] === 0xd8;
const framesOf = (c) => c.screen.filter((x) => x.kind === 'frame');

/**
 * §5.4 / §8.2 on one client's screen log: every frame is `[0x01][u32 BE seq][u16 BE monitor, −1 → 0xFFFF][jpeg]`,
 * immediately preceded by a screen.meta with its seq, monitor and the JPEG's size; seq starts at 1 and grows by
 * one; a meta not followed by a frame repeats the last frame's seq (cursor-only). Returns the frames' seqs.
 */
function checkScreenLog(c, monitor) {
  const log = c.screen;
  const seqs = [];
  let last = 0;
  log.forEach((item, i) => {
    if (item.kind === 'frame') {
      const buf = item.buf;
      assert.ok(buf.length > 7 + 100, 'a frame carries a JPEG');
      assert.equal(buf[0], 0x01, 'type byte');
      const seq = buf.readUInt32BE(1);
      assert.equal(buf.readUInt16BE(5), monitor < 0 ? 0xffff : monitor, 'monitor (−1 → 0xFFFF)');
      const jpeg = buf.subarray(7);
      assert.ok(isJpeg(jpeg), 'JPEG SOI after the 7-byte header');
      const prev = log[i - 1];
      assert.ok(prev && prev.kind === 'meta', `frame ${seq} is preceded by its screen.meta`);
      assert.equal(prev.p.seq, seq, 'the meta carries the frame seq');
      assert.equal(prev.p.monitor, monitor, 'the meta carries the monitor');
      assert.deepEqual({ width: prev.p.width, height: prev.p.height }, jpegSize(jpeg), 'meta size = JPEG size');
      const cur = prev.p.cursor;
      assert.ok(cur === null || (cur.x >= 0 && cur.x <= 1 && cur.y >= 0 && cur.y <= 1 && typeof cur.visible === 'boolean'), 'cursor shape');
      assert.equal(seq, last + 1, 'seq grows by one from 1');
      last = seq;
      seqs.push(seq);
    } else if (i < log.length - 1 && log[i + 1].kind !== 'frame') {
      assert.equal(item.p.seq, last, 'a meta without a frame repeats the last frame seq');
    }
  });
  return seqs;
}

/** Number of `[dryrun] <method> ` lines in `text`. */
const dryRunCount = (text, method) => text.split('\n').filter((l) => l.includes(`[dryrun] ${method} `)).length;

/** The text after `[dryrun] <method> ` on the last such line. */
function lastDryRun(text, method) {
  const line = text.split('\n').filter((l) => l.includes(`[dryrun] ${method} `)).at(-1) ?? '';
  return line.slice(line.indexOf(`[dryrun] ${method} `) + `[dryrun] ${method} `.length).trim();
}

/** Node's view of this machine, as system.js reports it (sysinfo.rs must match it). */
function nodeIps() {
  const ips = [];
  for (const addrs of Object.values(os.networkInterfaces())) {
    for (const a of addrs || []) {
      const v4 = a.family === 'IPv4' || a.family === 4;
      if (v4 && !a.internal && !a.address.startsWith('169.254.') && !ips.includes(a.address)) ips.push(a.address);
    }
  }
  return ips.sort();
}

// ------------------------------------------------------------------------------------------------
// The demo desktop (TERMPOCKET_DEMO=1 on both processes): runs on every OS
// ------------------------------------------------------------------------------------------------

describe('86 the demo desktop and dry-run input', { skip: SKIP, timeout: 600_000 }, () => {
  let S;
  let c;
  /** The stderr of the process that owns the helper on this stack. */
  const ownLog = () => (expectedOwner(S, 'helper') === 'door' ? S.svcLog : S.engineLog);

  before(async () => {
    S = await startStack({ demo: true });
    c = await rpc(S.port, S.token, { device: 'Phone 86', screen: true });
  });
  after(closeAll);

  test('1 features list sys, screen and input; sys.info shows the demo machine (cpuLoad live)', { timeout: 120_000 }, async () => {
    for (const f of ['sys', 'screen', 'input']) assert.ok(c.info.features.includes(f), `feature ${f}: ${c.info.features}`);
    const info = await c.call('sys.info', {}, 100_000);
    for (const k of ['hostname', 'user', 'os', 'release', 'arch', 'cpuModel', 'cpuCount', 'memTotal', 'memFree', 'uptimeSec']) {
      assert.equal(info[k], DEMO[k], k);
    }
    assert.deepEqual(info.ips, DEMO.ips);
    assert.ok(Number.isFinite(info.cpuLoad) && info.cpuLoad >= 0 && info.cpuLoad <= 100, `cpuLoad ${info.cpuLoad}`);
    assert.deepEqual(info.battery, DEMO_BATTERY);
    assert.deepEqual(info.monitors, [DEMO_MONITOR]);
  });

  test('2 screen.monitors and screen.snapshot serve the demo desktop (widest image not wider than maxWidth)', { timeout: 60_000 }, async () => {
    assert.deepEqual(await c.call('screen.monitors', {}), [DEMO_MONITOR]);
    for (const [maxWidth, width, height] of [[1920, 1920, 1080], [1280, 1280, 720], [640, 1280, 720]]) {
      const snap = await c.call('screen.snapshot', { monitor: 0, maxWidth });
      assert.equal(snap.mime, 'image/jpeg');
      assert.deepEqual([snap.width, snap.height], [width, height], `maxWidth ${maxWidth}`);
      const jpeg = Buffer.from(snap.data, 'base64');
      assert.ok(isJpeg(jpeg), 'JPEG data');
      assert.deepEqual(jpegSize(jpeg), { width, height });
    }
    await assert.rejects(c.call('screen.snapshot', { monitor: 3 }), /no such monitor/);
  });

  test('3 a stream: meta before every frame, header bytes, seq from 1, at most 2 un-acked frames, acks resume it, stop ends it', { timeout: 120_000 }, async () => {
    const r = await c.call('screen.start', { monitor: 0, fps: 15, quality: 50, maxWidth: 1280 });
    assert.deepEqual([r.fps, r.quality, r.maxWidth], [15, 50, 1280]);
    assert.deepEqual(r.monitor, DEMO_MONITOR);
    await waitFor(() => framesOf(c).length >= 1, 15_000, 'the first frame');
    // A second start updates the stream in place and forces a fresh frame (the demo desktop never changes).
    const r2 = await c.call('screen.start', { maxWidth: 1920 });
    assert.deepEqual([r2.fps, r2.quality, r2.maxWidth], [15, 50, 1920], 'unspecified settings are kept');
    await waitFor(() => framesOf(c).length >= 2, 15_000, 'the frame for the new settings');
    // Two frames un-acked: the next fresh frame waits for an ack (an in-flight frame expires only after 10 s).
    await c.call('screen.start', { maxWidth: 1280 });
    await delay(2500);
    assert.equal(framesOf(c).length, 2, 'flow control holds at 2 un-acked frames');
    await assert.rejects(c.call('screen.ack', { seq: 'x' }), /invalid params|seq must be a non-negative integer/);
    assert.equal(await c.call('screen.ack', { seq: 2 }), true, 'acks are cumulative');
    await waitFor(() => framesOf(c).length >= 3, 15_000, 'the stream resumes after the ack');
    assert.deepEqual(checkScreenLog(c, 0).slice(0, 3), [1, 2, 3]);
    const sizes = c.screen.filter((x, i) => x.kind === 'meta' && c.screen[i + 1]?.kind === 'frame').slice(0, 3).map((x) => [x.p.width, x.p.height]);
    assert.deepEqual(sizes, [[1280, 720], [1920, 1080], [1280, 720]]);
    const st = await waitFor(async () => {
      const s = await statusOf(S);
      return s.screen.streams >= 1 && s.phones.some((p) => p.device === 'Phone 86' && p.streaming) ? s : null;
    }, 10_000, '/status: one stream, this phone streaming');
    assert.ok(st.screen.streams >= 1);
    assert.equal(await c.call('screen.stop', {}), true);
    await delay(500);
    const n = framesOf(c).length;
    await delay(6000);
    assert.equal(framesOf(c).length, n, 'no frame after screen.stop');
    await waitFor(async () => {
      const s = await statusOf(S);
      return s.screen.streams === 0 && !s.phones.some((p) => p.device === 'Phone 86' && p.streaming);
    }, 10_000, '/status: no stream after screen.stop');
  });

  test('4 monitor −1 is "All displays"; its frames say 0xFFFF', { timeout: 60_000 }, async () => {
    const d = await rpc(S.port, S.token, { device: 'Phone 86b', screen: true });
    const r = await d.call('screen.start', { monitor: -1, maxWidth: 1920 });
    assert.deepEqual(r.monitor, DEMO_ALL);
    await waitFor(() => framesOf(d).length >= 1, 15_000, 'a frame of monitor −1');
    checkScreenLog(d, -1);
    const meta = d.screen.find((x) => x.kind === 'meta');
    assert.deepEqual([meta.p.width, meta.p.height], [1920, 1080]);
    assert.equal(await d.call('screen.stop', {}), true);
    await d.close();
  });

  test('5 dry run: every injecting call answers true and logs one "[dryrun] <method> <json>" line in the owner', { timeout: 120_000 }, async () => {
    const calls = [
      ['input.mouse', { monitor: 0, x: 0.5, y: 0.5, action: 'click' }],
      ['input.mouse', { x: 0.25, y: 0.75, action: 'scroll', delta: -3 }],
      ['input.key', { key: 'F5', mods: ['ctrl'] }],
      ['input.keyraw', { code: 'KeyA', down: true }],
      ['input.keyraw', { code: 'KeyA', down: false }],
      ['input.text', { text: `86-${'x'.repeat(1000)}` }],
      ['input.releaseAll', {}],
      ['power', { action: 'lock' }],
      ['proc.kill', { pid: 999_999 }],
      ['clip.set', { text: 'hello 86' }],
      ['sys.open', { target: 'https://example.com' }],
    ];
    for (const [m, p] of calls) {
      const before = dryRunCount(ownLog(), m);
      assert.equal(await c.call(m, p, 60_000), true, m);
      await waitFor(() => dryRunCount(ownLog(), m) > before, 10_000, `a [dryrun] ${m} line\n${ownLog().slice(-2000)}`);
      assert.ok(lastDryRun(ownLog(), m).length > 0, `${m}: the line carries the resolved call`);
    }
    // The resolved call is cut to 300 characters (plus an ellipsis).
    assert.ok(lastDryRun(ownLog(), 'input.text').length <= 301, lastDryRun(ownLog(), 'input.text'));
    const mouse = lastDryRun(ownLog(), 'input.mouse');
    assert.match(mouse, /"action":"scroll"/);
    requireOwner(S, 'helper', expectedOwner(S, 'helper'), { file: FILE });
  });

  test('6 input a client holds is released when it closes, and by screen.stop (dry run)', { timeout: 60_000 }, async () => {
    const before = dryRunCount(ownLog(), 'input.releaseAll');
    const e = await rpc(S.port, S.token, { device: 'Phone 86c' });
    assert.equal(await e.call('input.keyraw', { code: 'ShiftLeft', down: true }), true);
    assert.equal(await e.call('input.mouse', { x: 0.5, y: 0.5, action: 'down', button: 'right' }), true);
    await e.close();
    await waitFor(() => dryRunCount(ownLog(), 'input.releaseAll') > before, 15_000, `the release after the close\n${ownLog().slice(-2000)}`);
    const released = lastDryRun(ownLog(), 'input.releaseAll');
    assert.match(released, /ShiftLeft/);
    assert.match(released, /right/);

    const mid = dryRunCount(ownLog(), 'input.releaseAll');
    const f = await rpc(S.port, S.token, { device: 'Phone 86d' });
    assert.equal(await f.call('input.keyraw', { code: 'ControlLeft', down: true }), true);
    assert.equal(await f.call('screen.stop', {}), true);
    await waitFor(() => dryRunCount(ownLog(), 'input.releaseAll') > mid, 15_000, 'the release by screen.stop');
    assert.match(lastDryRun(ownLog(), 'input.releaseAll'), /ControlLeft/);
    await f.close();
  });

  test('7 budget (RC4): 64 input.mouse moves sent at once by one client all answer true (no E_BUSY)', { timeout: 120_000 }, async () => {
    const frames = await Promise.all(
      Array.from({ length: 64 }, (_, i) => c.frame('input.mouse', { x: (i % 8) / 8, y: Math.floor(i / 8) / 8, action: 'move' }, 90_000)),
    );
    const bad = frames.filter((f) => !f.ok || f.r !== true);
    assert.deepEqual(bad.map((f) => `${f.code ?? ''} ${f.e ?? ''}`), [], 'every move answered true');
  });
});

// ------------------------------------------------------------------------------------------------
// This machine (no demo): sys.info, proc.kill refusals, the real helper (Windows) or its absence (macOS)
// ------------------------------------------------------------------------------------------------

describe('86 this machine', { skip: SKIP, timeout: 600_000 }, () => {
  let S;
  let c;

  before(async () => {
    S = await startStack();
    c = await rpc(S.port, S.token, { device: 'Phone 86m', screen: true });
  });
  after(closeAll);

  test('8 sys.info equals Node\'s os on this runner (hostname, user, os, release, arch, cpuCount, memTotal, ips as a set)', { timeout: 120_000 }, async () => {
    const info = await c.call('sys.info', {}, 100_000);
    assert.equal(info.hostname, os.hostname());
    assert.equal(info.user, os.userInfo().username);
    assert.equal(info.os, os.version());
    assert.equal(info.release, os.release());
    assert.equal(info.arch, os.arch());
    assert.equal(info.cpuCount, os.cpus().length);
    assert.equal(info.memTotal, os.totalmem());
    assert.deepEqual([...info.ips].sort(), nodeIps());
    assert.ok(Number.isFinite(info.cpuLoad) && info.cpuLoad >= 0 && info.cpuLoad <= 100, `cpuLoad ${info.cpuLoad}`);
    assert.ok(Number.isFinite(info.memFree) && info.memFree >= 0 && info.memFree <= info.memTotal, `memFree ${info.memFree}`);
    assert.ok(Number.isFinite(info.uptimeSec) && info.uptimeSec >= 0);
    assert.equal(typeof info.cpuModel, 'string');
    if (IS_WIN) {
      assert.ok(info.battery === null || (typeof info.battery.percent === 'number' && typeof info.battery.charging === 'boolean'), JSON.stringify(info.battery));
      assert.ok(Array.isArray(info.monitors) && info.monitors.length >= 1, 'the helper reports the monitors');
    } else {
      // D14: no helper on macOS, so the helper-backed fields take their fallbacks.
      assert.equal(info.battery, null);
      assert.deepEqual(info.monitors, []);
    }
  });

  test('9 proc.kill: bad params, system pids, the engine and the services host are refused', { timeout: 60_000 }, async () => {
    // Parameter errors carry the `invalid params: ` prefix (winhelper.js invalid(), params.rs invalid()).
    await rejectsText(c.call('proc.kill', { pid: 0 }), 'invalid params: pid must be a positive integer');
    await rejectsText(c.call('proc.kill', { pid: 1.5 }), 'invalid params: pid must be a positive integer');
    await rejectsText(c.call('proc.kill', { pid: 999_999, force: 'yes' }), 'invalid params: force must be a boolean');
    await rejectsText(c.call('proc.kill', { pid: 4 }), 'refusing to kill system process 4');
    await rejectsText(c.call('proc.kill', { pid: 1, force: true }), 'refusing to kill system process 1');
    assert.ok(Number.isInteger(S.engine.child.pid));
    await rejectsText(c.call('proc.kill', { pid: S.engine.child.pid }), 'refusing to kill the TermPocket agent', 'the engine');
    assert.ok(Number.isInteger(S.svc.child.pid));
    await rejectsText(c.call('proc.kill', { pid: S.svc.child.pid, force: true }), 'refusing to kill the TermPocket agent', 'the services host');
  });

  test('10 proc.kill refuses the terminal host (termpocket-ptyd, D15)', { skip: SKIP_PTYD, timeout: 60_000 }, async () => {
    const pid = await waitFor(async () => {
      const st = await statusOf(S);
      if (st.ptyHost?.mode === 'ptyd' && Number.isInteger(st.ptyHost.pid)) return st.ptyHost.pid;
      return S.ptydInfos().map((x) => x.info?.pid).find((p) => Number.isInteger(p)) ?? null;
    }, 30_000, 'the ptyd pid');
    await rejectsText(c.call('proc.kill', { pid, force: true }), 'refusing to kill the TermPocket terminal host');
  });

  test('11 Windows: a real JPEG grab, a stream with acks, the helper pid refused, a crashed helper comes back', { skip: WIN_ONLY, timeout: 240_000 }, async () => {
    const snap = await c.call('screen.snapshot', { monitor: 0, maxWidth: 640, quality: 30 }, 100_000);
    assert.equal(snap.mime, 'image/jpeg');
    const jpeg = Buffer.from(snap.data, 'base64');
    assert.ok(isJpeg(jpeg), 'a JPEG');
    assert.ok(snap.width > 0 && snap.width <= 640, `width ${snap.width}`);
    assert.deepEqual(jpegSize(jpeg), { width: snap.width, height: snap.height });

    const r = await c.call('screen.start', { monitor: 0, fps: 50, quality: 5, maxWidth: 99_999 });
    assert.deepEqual([r.fps, r.quality, r.maxWidth, r.monitor.index], [15, 10, 3840, 0], 'clamped to the protocol limits');
    await waitFor(() => framesOf(c).length >= 1, 30_000, 'the first frame');
    await c.call('screen.start', { maxWidth: 800 }); // forces a fresh frame
    await waitFor(() => framesOf(c).length >= 2, 30_000, 'two frames');
    await c.call('screen.start', { maxWidth: 640 });
    await delay(2500);
    assert.equal(framesOf(c).length, 2, 'flow control holds at 2 un-acked frames');
    assert.equal(await c.call('screen.ack', { seq: 2 }), true);
    await waitFor(() => framesOf(c).length >= 3, 20_000, 'the stream resumes after the ack');
    checkScreenLog(c, 0);
    assert.equal(await c.call('screen.stop', {}), true);

    const st = await statusOf(S);
    assert.equal(st.helper.running, true, JSON.stringify(st.helper));
    const old = st.helper.pid;
    assert.ok(Number.isInteger(old) && old > 4, `helper pid ${old}`);
    await rejectsText(c.call('proc.kill', { pid: old, force: true }), 'refusing to kill the TermPocket helper');
    // A crash: end this stack's own helper (the pid its /status names); the next call starts a new one.
    process.kill(old);
    const mons = await waitFor(async () => {
      try {
        return await c.call('screen.monitors', {}, 100_000);
      } catch {
        return null;
      }
    }, 120_000, 'the helper restarted');
    assert.ok(Array.isArray(mons) && mons.length >= 1);
    const next = await waitFor(async () => {
      const s = await statusOf(S);
      return s.helper.running && Number.isInteger(s.helper.pid) && s.helper.pid !== old ? s.helper : null;
    }, 30_000, 'a new helper pid in /status');
    assert.notEqual(next.pid, old);
    // The real helper's [winhelper] lines (start, crash, restart) came only from the owner (review RC8).
    requireOwner(S, 'helper', expectedOwner(S, 'helper'), { file: FILE });
  });

  test('12 macOS: helper calls fail with the exact text; features still list sys, screen and input', { skip: MAC_ONLY, timeout: 60_000 }, async () => {
    for (const f of ['sys', 'screen', 'input']) assert.ok(c.info.features.includes(f), `feature ${f}`);
    const calls = [
      ['screen.monitors', {}],
      ['screen.snapshot', { monitor: 0 }],
      ['screen.start', { monitor: 0 }],
      ['proc.list', {}],
      ['clip.get', {}],
      ['input.mouse', { x: 0.5, y: 0.5, action: 'move' }],
    ];
    for (const [m, p] of calls) await rejectsText(c.call(m, p), NO_HELPER, m);
    const st = await statusOf(S);
    assert.equal(st.helper.running, false);
    assert.equal(st.helper.pid, null);
  });
});

// ------------------------------------------------------------------------------------------------
// Budget (review RC4): a slow helper start must not time the first call out in the engine
// ------------------------------------------------------------------------------------------------

describe('86 a slow helper start', { skip: SKIP, timeout: 300_000 }, () => {
  let S;
  after(closeAll);

  ktest('13 with the helper start delayed 40 s (door knob) the first sys.info answers instead of E_TIMEOUT', { timeout: 200_000 }, async () => {
    // tp-door: --test --test-helper-start-delay-ms 40000 runs its scripted fake helper (`tp-door --fake-helper`),
    // which answers `ready` 40 s late; Node's callDoor waits 70 s for helper methods (§4.8). tp-svc gets no
    // knobs: there Node's own helper serves the call.
    S = await startStack({ knobs: ['--test-helper-start-delay-ms', '40000'] });
    const c = await rpc(S.port, S.token, { device: 'Phone 86s' });
    const t0 = Date.now();
    const info = await c.call('sys.info', {}, 150_000);
    const took = Date.now() - t0;
    assert.equal(typeof info.hostname, 'string');
    assert.ok(info.hostname.length > 0);
    // On Windows sys.info waits for the helper (battery, monitors); on macOS it never asks one (D14).
    if (STACK_KIND === 'door' && IS_WIN) assert.ok(took >= 20_000, `the knob delayed the helper (${took} ms)`);
    else assert.ok(took < 100_000, `${took} ms`);
  });
});
