// Work continues when the PC is off (web/js/wb/alwayson.js), run in Node: a PC path mapped into the
// copy on this computer (Windows and POSIX, case, separators, outside the top), the 30 s offline rule
// (a short drop never moves the window), the copy of a PC folder in this computer's links, where the
// unsaved files go when a window moves, and the texts of the shelf terminals and of the copies. No
// DOM, no engine, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  OFFLINE_MOVE_MS, moveKey, splitPath, mapPath, offlineMoveIn, copiesOf, copyOf, updatedAt, planMove,
  inSentence, whenText, shelfRowText, shelfBannerText, movedText, backText, openCopyText,
  mirrorStateText, mirrorSummary, mirrorPeer, modelAuthority,
} from '../../web/js/wb/alwayson.js';

const WB = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', 'web', 'js', 'wb');

const PC = '01PCENGINE0000000000000000';
const MAC = '01MACENGINE000000000000000';
const PC_WS = '0123456789abcdef';
const MAC_WS = 'fedcba9876543210';
const MAC_WS2 = 'aaaaaaaaaaaaaaaa';

test('alwayson: paths are split as Windows or POSIX, relative ones refused', () => {
  assert.deepEqual(splitPath('C:\\src\\app\\'), { win: true, lead: '', segs: ['C:', 'src', 'app'] });
  assert.deepEqual(splitPath('C:/src//app'), { win: true, lead: '', segs: ['C:', 'src', 'app'] });
  assert.deepEqual(splitPath('\\\\server\\share\\x'), { win: true, lead: '\\\\', segs: ['server', 'share', 'x'] });
  assert.deepEqual(splitPath('/Users/me/./app/'), { win: false, lead: '/', segs: ['Users', 'me', 'app'] });
  assert.equal(splitPath('src/app'), null);
  assert.equal(splitPath('/a/../b'), null);
  assert.equal(splitPath(''), null);
  assert.equal(splitPath(null), null);
});

test('alwayson: a PC path is mapped from the PC top to the local top', () => {
  const macTop = '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo';
  assert.equal(mapPath('C:\\src\\my-repo\\lib\\x.js', 'C:\\src\\my-repo', macTop), `${macTop}/lib/x.js`);
  assert.equal(mapPath('C:/src/my-repo/lib/x.js', 'C:\\src\\my-repo\\', macTop), `${macTop}/lib/x.js`, 'mixed separators');
  assert.equal(mapPath('c:\\SRC\\My-Repo\\Lib\\X.js', 'C:\\src\\my-repo', macTop), `${macTop}/Lib/X.js`, 'Windows compares without case, keeps the file\'s case');
  assert.equal(mapPath('C:\\src\\my-repo', 'C:\\src\\my-repo', macTop), macTop, 'the top itself');
  assert.equal(mapPath('C:\\src\\my-repo-2\\x.js', 'C:\\src\\my-repo', macTop), null, 'a sibling folder with the same prefix');
  assert.equal(mapPath('D:\\src\\my-repo\\x.js', 'C:\\src\\my-repo', macTop), null, 'another drive');
  assert.equal(mapPath('C:\\src\\x.js', 'C:\\src\\my-repo', macTop), null, 'outside the top');
  assert.equal(mapPath('C:\\src\\my-repo\\..\\x.js', 'C:\\src\\my-repo', macTop), null);
  // the other way: a Mac folder into the copy on a Windows PC
  assert.equal(mapPath('/Users/me/src/app/a/b.txt', '/Users/me/src/app', 'C:\\Users\\me\\TermPocket Projects\\MAC\\app'),
    'C:\\Users\\me\\TermPocket Projects\\MAC\\app\\a\\b.txt');
  assert.equal(mapPath('/Users/Me/src/app/a.txt', '/Users/me/src/app', '/tmp/x'), null, 'POSIX compares with case');
  assert.equal(mapPath('\\\\nas\\share\\app\\a.txt', '\\\\nas\\share\\app', '/x/app'), '/x/app/a.txt');
  assert.equal(mapPath('/a/b', '/a', 'C:\\'), 'C:\\b');
  assert.equal(mapPath('/a', '/a', 'C:\\'), 'C:\\', 'a drive root keeps its backslash');
  assert.equal(mapPath('relative/x', '/a', '/b'), null);
  // a Mac file name that Windows would read as more than one name (or a drive) has no place there
  assert.equal(mapPath('/Users/me/app/a\\b.txt', '/Users/me/app', 'C:\\copy\\app'), null, 'a backslash in a Mac name');
  assert.equal(mapPath('/Users/me/app/..\\..\\x', '/Users/me/app', 'C:\\copy\\app'), null, 'never above the copy');
  assert.equal(mapPath('/Users/me/app/a:b', '/Users/me/app', 'C:\\copy\\app'), null, 'a colon in a Mac name');
  assert.equal(mapPath('/Users/me/app/a\\b.txt', '/Users/me/app', '/x/app'), '/x/app/a\\b.txt', 'Mac to Mac keeps it');
});

test('alwayson: the 30 s rule (offline only, never a short drop)', () => {
  const now = 1_000_000_000_000;
  assert.equal(OFFLINE_MOVE_MS, 30000);
  assert.equal(offlineMoveIn({ state: 'online' }, { now }), null);
  assert.equal(offlineMoveIn({ state: 'connecting', since: now - 600000 }, { now, offlineAt: now - 600000 }), null, 'a short drop is "connecting"');
  assert.equal(offlineMoveIn({ state: 'rejected' }, { now }), null);
  assert.equal(offlineMoveIn(null, { now }), null);
  // just turned offline, last seen 10 s ago: 20 s to go
  assert.equal(offlineMoveIn({ state: 'offline', since: now - 10000 }, { now, offlineAt: now }), 20000);
  // last seen 30 s ago or longer: now
  assert.equal(offlineMoveIn({ state: 'offline', since: now - 30000 }, { now, offlineAt: now - 1000 }), 0);
  assert.equal(offlineMoveIn({ state: 'offline', since: now - 3 * 3600000 }, { now, offlineAt: now }), 0, 'a window that opened while the PC was off for hours');
  // never seen: counted from when this window saw it offline
  assert.equal(offlineMoveIn({ state: 'offline', since: null }, { now, offlineAt: now - 5000 }), 25000);
  assert.equal(offlineMoveIn({ state: 'offline', since: null }, { now }), 30000, 'no time at all: the full wait');
  // a last-seen time in the future (another clock) is ignored
  assert.equal(offlineMoveIn({ state: 'offline', since: now + 60000 }, { now, offlineAt: now - 12000 }), 18000);
  assert.equal(offlineMoveIn({ state: 'offline' }, { now, offlineAt: now + 5000 }), 30000, 'offlineAt in the future counts as now');
  assert.equal(offlineMoveIn({ state: 'offline', since: now - 1000 }, { now, offlineAt: now, waitMs: 500 }), 0);
});

const peer = (machineId, ws) => ({ machineId, name: machineId === PC ? 'WINDOWS-PC' : 'MACBOOK', ws });
const macLink = (over = {}) => ({ ws: MAC_WS, root: '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo', tags: ['t1', 't2'], peer: peer(PC, PC_WS), on: true, state: 'idle', ...over });
const pcLink = (over = {}) => ({ ws: PC_WS, root: 'C:\\src\\my-repo', tags: ['t2', 't3'], peer: peer(MAC, MAC_WS), on: true, state: 'idle', ...over });

test('alwayson: the copy of a PC folder in this computer\'s links', () => {
  const other = macLink({ ws: MAC_WS2, peer: peer(PC, 'bbbbbbbbbbbbbbbb') });
  const links = [other, macLink()];
  assert.equal(copyOf(links, PC, PC_WS).ws, MAC_WS);
  assert.equal(copyOf({ links }, PC, PC_WS).ws, MAC_WS, 'the sync.links answer as it comes');
  assert.equal(copyOf(links, MAC, PC_WS), null, 'another machine');
  assert.equal(copyOf(links, PC, 'cccccccccccccccc'), null, 'another folder');
  assert.equal(copyOf([macLink({ peer: { machineId: PC, name: 'X' } })], PC, PC_WS), null, 'a link without peer.ws');
  assert.equal(copyOf(null, PC, PC_WS), null);
  assert.equal(copyOf(links, null, PC_WS), null);
  assert.equal(copiesOf([macLink(), macLink({ ws: MAC_WS2, root: '/x/other' })], PC, PC_WS).length, 2);
  assert.equal(updatedAt(macLink({ lastGet: 50, lastUp: 70 })), 70);
  assert.equal(updatedAt(macLink({ lastGet: 90 })), 90);
  assert.equal(updatedAt(macLink()), null);
  assert.equal(moveKey('m_1'), 'alwayson.move.m_1');
});

test('alwayson: where the unsaved files go when the window moves', () => {
  const base = { pcEngineId: PC, thisEngineId: MAC, pcWs: PC_WS, roots: ['C:\\src\\my-repo'] };
  const top = '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo';
  // one repository
  let r = planMove({ ...base, paths: ['C:\\src\\my-repo\\a.js', 'C:\\src\\my-repo\\lib\\b.js'], pcLinks: [pcLink()], localLinks: [macLink()] });
  assert.equal(r.target.ws, MAC_WS);
  assert.deepEqual(r.puts, [
    { path: 'C:\\src\\my-repo\\a.js', ws: MAC_WS, to: `${top}/a.js` },
    { path: 'C:\\src\\my-repo\\lib\\b.js', ws: MAC_WS, to: `${top}/lib/b.js` },
  ]);
  assert.deepEqual(r.left, []);
  // nothing unsaved: the copy, nothing to put
  r = planMove({ ...base, paths: [], pcLinks: null, localLinks: [macLink()] });
  assert.equal(r.target.ws, MAC_WS);
  assert.deepEqual(r.puts, []);
  // no copy here: nowhere to go
  r = planMove({ ...base, paths: ['C:\\src\\my-repo\\a.js'], pcLinks: [pcLink()], localLinks: [] });
  assert.equal(r.target, null);
  assert.deepEqual(r.left, ['C:\\src\\my-repo\\a.js']);
  // the PC's top is not known (its links were never read): the files are left, the copy still known
  r = planMove({ ...base, paths: ['C:\\src\\my-repo\\a.js'], pcLinks: null, localLinks: [macLink()] });
  assert.equal(r.target.ws, MAC_WS);
  assert.deepEqual(r.left, ['C:\\src\\my-repo\\a.js']);
  // a PC link of another repository (no shared tag) or towards another computer does not count
  r = planMove({ ...base, paths: ['C:\\src\\my-repo\\a.js'], pcLinks: [pcLink({ tags: ['zz'] }), pcLink({ peer: peer('01OTHER0000000000000000000', 'x') })], localLinks: [macLink()] });
  assert.deepEqual(r.left, ['C:\\src\\my-repo\\a.js']);
  // a file outside every repository of the folder is left
  r = planMove({ ...base, paths: ['C:\\src\\notes.txt', 'C:\\src\\my-repo\\a.js'], pcLinks: [pcLink()], localLinks: [macLink()] });
  assert.deepEqual(r.left, ['C:\\src\\notes.txt']);
  assert.equal(r.puts.length, 1);
  // two repositories in one folder (C:\src with my-repo and my-repo\sub nested): the innermost wins;
  // the target is the copy holding the first root
  const subPc = pcLink({ root: 'C:\\src\\my-repo\\sub', tags: ['s1'] });
  const subMac = macLink({ ws: MAC_WS2, root: '/Users/me/TP/sub', tags: ['s1'] });
  r = planMove({ ...base, paths: ['C:\\src\\my-repo\\sub\\c.js', 'C:\\src\\my-repo\\a.js'], pcLinks: [pcLink(), subPc], localLinks: [macLink(), subMac] });
  assert.deepEqual(r.puts, [
    { path: 'C:\\src\\my-repo\\sub\\c.js', ws: MAC_WS2, to: '/Users/me/TP/sub/c.js' },
    { path: 'C:\\src\\my-repo\\a.js', ws: MAC_WS, to: `${top}/a.js` },
  ]);
  assert.equal(r.target.ws, MAC_WS);
  // the folder is a parent of the repository: its root contains the top
  r = planMove({ ...base, roots: ['C:\\src'], paths: ['C:\\src\\my-repo\\sub\\c.js'], pcLinks: [subPc], localLinks: [subMac] });
  assert.equal(r.target.ws, MAC_WS2);
});

test('alwayson (2.4): after a reload with the PC off (pcLinks empty) the move places files by sync.handoff.map', () => {
  const base = { pcEngineId: PC, thisEngineId: MAC, pcWs: PC_WS, roots: ['C:\\src\\my-repo'] };
  const top = '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo';
  const map = (over = {}) => ({ ws: MAC_WS, path: top, top, wt: null, how: 'exact', caughtUp: true, ...over });
  const paths = ['C:\\src\\my-repo\\a.js', 'C:\\src\\my-repo\\lib\\b.js'];
  // the link names the folder, the PC's top is not known: the map places the files
  let r = planMove({ ...base, paths, pcLinks: [], localLinks: [macLink()], maps: { 'C:\\src\\my-repo': map() } });
  assert.equal(r.target.ws, MAC_WS);
  assert.equal(r.target.root, top, 'the link of that copy (its times)');
  assert.deepEqual(r.puts, [
    { path: paths[0], ws: MAC_WS, to: `${top}/a.js` },
    { path: paths[1], ws: MAC_WS, to: `${top}/lib/b.js` },
  ]);
  assert.deepEqual(r.left, []);
  // no link names this PC folder (a subfolder of a copied repository, or the services only): the map is the target
  const sub = '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo/packages/app';
  r = planMove({ ...base, roots: ['C:\\src\\my-repo\\packages\\app'], paths: ['C:\\src\\my-repo\\packages\\app\\x.ts'], pcLinks: [], localLinks: [],
    maps: new Map([['C:\\src\\my-repo\\packages\\app', map({ path: sub, how: 'repo' })]]) });
  assert.equal(r.target.ws, MAC_WS);
  assert.equal(r.target.root, top, 'the copy\'s top');
  assert.deepEqual(r.puts, [{ path: 'C:\\src\\my-repo\\packages\\app\\x.ts', ws: MAC_WS, to: `${sub}/x.ts` }]);
  // a worktree copy (another ws)
  r = planMove({ ...base, paths: [paths[0]], pcLinks: null, localLinks: [], maps: { 'C:\\src\\my-repo': map({ ws: MAC_WS2, path: '/Users/me/TP/my-repo-fix', top: '/Users/me/TP/my-repo-fix', how: 'worktree' }) } });
  assert.equal(r.target.ws, MAC_WS2);
  assert.deepEqual(r.puts, [{ path: paths[0], ws: MAC_WS2, to: '/Users/me/TP/my-repo-fix/a.js' }]);
  // how 'none' (no copy) or a bad answer: as before, nowhere to go
  for (const bad of [map({ how: 'none' }), map({ ws: 'nope' }), map({ path: 'relative/x' }), null]) {
    r = planMove({ ...base, paths: [paths[0]], pcLinks: [], localLinks: [], maps: { 'C:\\src\\my-repo': bad } });
    assert.equal(r.target, null);
    assert.deepEqual(r.left, [paths[0]]);
  }
  // a file outside every mapped root is left (the window then stays and offers the copy)
  r = planMove({ ...base, paths: ['D:\\notes.txt'], pcLinks: [], localLinks: [macLink()], maps: { 'C:\\src\\my-repo': map() } });
  assert.deepEqual(r.left, ['D:\\notes.txt']);
  // the PC's links win when they are known
  r = planMove({ ...base, paths: [paths[0]], pcLinks: [pcLink()], localLinks: [macLink()], maps: { 'C:\\src\\my-repo': map({ ws: MAC_WS2, path: '/x' }) } });
  assert.deepEqual(r.puts, [{ path: paths[0], ws: MAC_WS, to: `${top}/a.js` }]);
  assert.equal(r.target.ws, MAC_WS);
});

test('alwayson: texts of the move, the copies and the shelf', () => {
  const now = new Date(2026, 11, 24, 16, 30).getTime();
  const at = new Date(2026, 11, 24, 14, 2).getTime();
  assert.equal(whenText(at, now), '14:02');
  assert.equal(whenText(new Date(2026, 11, 23, 9, 5).getTime(), now), 'yesterday 09:05');
  assert.equal(whenText(new Date(2026, 11, 21, 9, 5).getTime(), now), 'Mon 09:05');
  assert.equal(whenText(new Date(2026, 10, 3, 9, 5).getTime(), now), 'Nov 3');
  assert.equal(whenText(new Date(2025, 10, 3, 9, 5).getTime(), now), 'Nov 3, 2025');
  assert.equal(whenText(0, now), '');
  assert.equal(shelfRowText('WINDOWS-PC', at, now), 'WINDOWS-PC (offline) · last output 14:02');
  assert.equal(shelfRowText('', null, now), 'The PC (offline)');
  assert.equal(shelfBannerText('WINDOWS-PC', at, now), 'Last output at 14:02. WINDOWS-PC is offline: this is a read-only copy.');
  assert.equal(movedText('WINDOWS-PC', 'This Mac', '5 min ago'), 'WINDOWS-PC is offline. You are on the copy on this Mac (updated 5 min ago).');
  assert.equal(movedText('WINDOWS-PC', 'This PC', ''), 'WINDOWS-PC is offline. You are on the copy on this PC.');
  assert.equal(inSentence('This Mac'), 'this Mac');
  assert.equal(backText('WINDOWS-PC'), 'WINDOWS-PC is back.');
  assert.equal(openCopyText('This Mac'), 'Open the copy on This Mac');
  assert.equal(mirrorStateText({ state: 'copied' }), 'copied');
  assert.equal(mirrorStateText({ state: 'cloning' }), 'copying…');
  assert.equal(mirrorStateText({ state: 'error', error: 'disk full' }), 'failed: disk full');
  assert.equal(mirrorStateText({ state: 'skipped', error: 'a folder with that name exists' }), 'skipped: a folder with that name exists');
  assert.equal(mirrorStateText({ state: 'needs-token' }), 'needs a sign-in to download (add a GitHub token on this computer)');
  assert.equal(mirrorStateText({}), 'unknown');
  assert.equal(mirrorSummary({ repos: [{ state: 'copied' }, { state: 'copied' }, { state: 'cloning' }] }), '3 projects: 2 copied, 1 copying');
  assert.equal(mirrorSummary({ repos: [{ state: 'waiting' }] }), '1 project: 1 waiting');
  assert.equal(mirrorSummary({ repos: [] }), 'No projects yet');
  const res = { peers: [{ machineId: MAC, on: false, repos: [] }, { machineId: PC, name: 'WINDOWS-PC', on: true, parent: '/x', repos: [] }] };
  assert.equal(mirrorPeer(res, PC).name, 'WINDOWS-PC');
  assert.equal(mirrorPeer(res, '01NOPE00000000000000000000'), null);
  assert.equal(mirrorPeer(null, PC), null);
});

test('alwayson: the Monaco model authority is editor-monaco.js hashKey (FNV-1a 32, base 36)', () => {
  const ref = (str) => {
    let x = 2166136261n;
    for (let i = 0; i < str.length; i++) { x ^= BigInt(str.charCodeAt(i)); x = (x * 16777619n) & 0xffffffffn; }
    return Number(x).toString(36);
  };
  assert.equal(modelAuthority('ws:0123456789abcdef'), ref('ws:0123456789abcdef'));
  assert.equal(modelAuthority(''), ref('none'), 'no window key: "none", as editor-monaco.js');
  assert.equal(modelAuthority('ws:é'), ref('ws:é'));
  // editor-monaco.js still names its models that way (the move reads unsaved text through them).
  const src = fs.readFileSync(path.join(WB, 'editor-monaco.js'), 'utf8');
  assert.match(src, /let x = 2166136261;\s*for \(let i = 0; i < s\.length; i\+\+\) \{ x \^= s\.charCodeAt\(i\); x = Math\.imul\(x, 16777619\); \}\s*return \(x >>> 0\)\.toString\(36\);/);
  assert.match(src, /scheme: 'termpocket', authority: hashKey\(d\.winKey \|\| 'none'\), path: `\/\$\{d\.path\.replace\(\/\\\\\/g, '\/'\)\.replace\(\/\^\\\/\+\/, ''\)\}`/);
});

test('alwayson: the desktop UI uses the step-1 contracts by their names (C3 copies, C4 shelf)', () => {
  const ROOT = path.resolve(WB, '..', '..', '..');
  const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');
  const pcs = read('web/js/wb/pcs.js');
  for (const s of ["'sync.mirror.get'", "'sync.mirror.set'", "'sync.mirror.changed'", "'syncMirror'", "'sync.links'"]) assert.ok(pcs.includes(s), `pcs.js: ${s}`);
  assert.match(pcs, /bridge\.pcCall\(m\.id, \(call\) => call\('sync\.mirror\.set', \{ peer: me, on \}/, 'the PC is set as well (this computer as its peer)');
  assert.match(pcs, /relaySet\(\{ url: share\.url, key: share\.key, default: false \}\)/);
  const term = read('web/js/wb/wbterminal.js');
  for (const s of ["'sync.shelf.list'", "'sync.shelf.get'", "'sync.shelf.changed'"]) assert.ok(term.includes(s), `wbterminal.js: ${s}`);
  assert.match(read('web/js/termview.js'), /disableStdin: true/, 'the shelf terminal takes no input');
  const sw = read('web/sw.js');
  assert.ok(sw.includes("'js/wb/alwayson.js'"), 'sw.js CORE has the new module');
  const desk = read('apps/desktop/ui/workbench.js');
  assert.match(desk, /buffer\.put/);
  assert.match(desk, /moved: true/);
  assert.ok(read('apps/desktop/ui/switcher.js').includes('openCopyText('));
  // 2.4 (U2): the move maps the folder when the PC's links are not known, and waits for the catch-up
  for (const s of ["'sync.handoff.map'", 'planMove({', 'maps })', 'aoWaitCaughtUp(', "'sync.handoff.get'", 'backOfferText(', "'window_open'"]) {
    assert.ok(desk.includes(s), `workbench.js: ${s}`);
  }
  assert.ok(sw.includes("'js/wb/wbterminal.js'") && sw.includes("'js/termview.js'") && sw.includes("'js/wb/scm.js'"), 'U2 modules stay in CORE');
  assert.match(sw, /VERSION = 'v23'/, 'no new module: the cache version stays');
});
