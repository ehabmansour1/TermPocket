// One window, Mac fonts and keys (desktop workbench): the pure helpers behind the place switcher
// (pcs.js placeLabel / addPlace / mergePlaces), the per-place layout (shell.js layoutGet / layoutSet),
// the OS detection and font choices (ui.js) and the Mac key mapping (base.js comboOf / kbLabel).
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';

globalThis.window = { addEventListener() {}, removeEventListener() {} };

const { detectOs, termFont, termFontSize, termFontKey } = await import('../../web/js/ui.js');
const { comboOf, kbLabel } = await import('../../web/js/wb/base.js');
const { placeLabel, addPlace, mergePlaces } = await import('../../web/js/wb/pcs.js');
const { layoutGet, layoutSet, LAYOUT_KEYS } = await import('../../web/js/wb/shell.js');

const WS1 = '0123456789abcdef';
const WS2 = 'fedcba9876543210';
const WS3 = 'aaaaaaaaaaaaaaaa';

test('detectOs: platform, user agent data and the touch Mac', () => {
  const cases = [
    [{ platform: 'Win32', userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)' }, 'windows'],
    [{ platform: 'MacIntel', userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', maxTouchPoints: 0 }, 'mac'],
    [{ platform: 'MacIntel', userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)', maxTouchPoints: 5 }, 'ios'],
    [{ platform: 'iPhone', userAgent: 'Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X)' }, 'ios'],
    [{ platform: 'Linux armv8l', userAgent: 'Mozilla/5.0 (Linux; Android 14; Pixel 8)' }, 'android'],
    [{ platform: 'Linux x86_64', userAgent: 'Mozilla/5.0 (X11; Linux x86_64)' }, 'linux'],
    [{ userAgentData: { platform: 'macOS' }, platform: 'Win32', userAgent: '' }, 'mac'],
    [{ userAgentData: { platform: '' }, platform: '', userAgent: 'Mozilla/5.0 (Windows NT 10.0)' }, 'windows'],
    [{ platform: '', userAgent: '' }, 'other'],
    [null, 'other'],
  ];
  for (const [nav, want] of cases) assert.equal(detectOs(nav), want, JSON.stringify(nav));
});

test('terminal font, size and settings key per OS', () => {
  assert.match(termFont('mac'), /^Menlo,/);
  assert.match(termFont('windows'), /^Consolas,/);
  assert.match(termFont('linux'), /Droid Sans Mono/);
  assert.equal(termFontSize('mac'), 12);
  assert.equal(termFontSize('windows'), 14);
  assert.equal(termFontSize('linux'), 14);
  assert.equal(termFontKey('windows'), 'termFontSizeDesk');
  assert.equal(termFontKey('mac'), 'termFontSizeDesk.mac');
  assert.equal(termFontKey('linux'), 'termFontSizeDesk.linux');
});

test('comboOf: ⌘ is the workbench modifier on a Mac, Control goes to meta', () => {
  const ev = (o) => ({ key: 'p', code: 'KeyP', ctrlKey: false, metaKey: false, shiftKey: false, altKey: false, ...o });
  assert.equal(comboOf(ev({ metaKey: true, shiftKey: true }), 'mac'), 'ctrl+shift+p');
  assert.equal(comboOf(ev({ ctrlKey: true }), 'mac'), 'meta+p');
  assert.equal(comboOf(ev({ ctrlKey: true }), 'windows'), 'ctrl+p');
  assert.equal(comboOf(ev({ metaKey: true }), 'windows'), 'meta+p');
});

test('kbLabel: Mac symbols in VS Code order, Windows words', () => {
  assert.equal(kbLabel('ctrl+shift+p', 'mac'), '⇧⌘P');
  assert.equal(kbLabel('ctrl+r', 'mac'), '⌘R');
  assert.equal(kbLabel('shift+alt+f', 'mac'), '⌥⇧F');
  assert.equal(kbLabel('meta+`', 'mac'), '⌃`');
  assert.equal(kbLabel('ctrl+shift+p', 'windows'), 'Ctrl+Shift+P');
  assert.equal(kbLabel('ctrl+r', 'windows'), 'Ctrl+R');
});

test('placeLabel: "PC › folder", or the PC alone', () => {
  assert.equal(placeLabel({ machineId: 'local', ws: WS1, name: 'my-repo', pcName: 'WINDOWS-PC' }), 'WINDOWS-PC › my-repo');
  assert.equal(placeLabel({ machineId: 'local', ws: null, pcName: 'WINDOWS-PC' }), 'WINDOWS-PC');
  assert.equal(placeLabel({ machineId: 'm1', ws: WS2, path: 'C:\\code\\api', pcName: 'MACBOOK' }), 'MACBOOK › api');
  assert.equal(placeLabel({ machineId: 'm1', ws: null }), 'PC');
  assert.equal(placeLabel(null), '');
});

test('addPlace: newest first, one entry per place, capped, junk dropped', () => {
  let list = [];
  list = addPlace(list, { machineId: 'local', ws: WS1, name: 'a', path: '/a', pcName: 'MACBOOK' }, { now: 1 });
  list = addPlace(list, { machineId: 'm1', ws: null, pcName: 'WINDOWS-PC' }, { now: 2 });
  list = addPlace(list, { machineId: 'local', ws: WS1, name: 'a2', path: '/a', pcName: 'MACBOOK' }, { now: 3 });
  assert.equal(list.length, 2);
  assert.deepEqual(list.map((p) => [p.machineId, p.ws, p.name, p.at]), [['local', WS1, 'a2', 3], ['m1', null, '', 2]]);
  // a ws that is not a workspace id counts as "no folder"; no machineId: not stored
  list = addPlace(list, { machineId: 'm2', ws: 'nope', name: 'x' }, { now: 4 });
  assert.deepEqual([list[0].machineId, list[0].ws, list[0].name], ['m2', null, '']);
  assert.equal(addPlace(list, { ws: WS2 }, { now: 5 }).length, 3);
  assert.deepEqual(addPlace(['junk', null, { machineId: '' }], { machineId: 'm3' }, { now: 6 }).map((p) => p.machineId), ['m3']);
  // capped
  let many = [];
  for (let i = 0; i < 40; i++) many = addPlace(many, { machineId: `m${i}` }, { now: i, max: 30 });
  assert.equal(many.length, 30);
  assert.equal(many[0].machineId, 'm39');
});

test('mergePlaces: the current place first, notes from fresh workspace.recent data', () => {
  const mru = [
    { machineId: 'm1', ws: WS2, name: 'api', path: 'C:\\code\\api', pcName: 'WINDOWS-PC', at: 3 },
    { machineId: 'local', ws: WS1, name: 'web', path: '/Users/me/web', pcName: 'MACBOOK', at: 2 },
    { machineId: 'local', ws: WS3, name: 'gone', path: '/Users/me/gone', pcName: 'MACBOOK', at: 1 },
  ];
  const fresh = new Map([
    ['m1', [{ ws: WS2, name: 'api-renamed', roots: ['C:\\code\\api'], terminals: { live: 2, attention: 1 }, openOn: [{ device: 'PHONE', deviceId: 'd_phone' }, { device: 'MACBOOK', deviceId: 'd_me' }] }]],
    ['local', [{ ws: WS3, name: 'gone', roots: ['/Users/me/gone'], missing: true, terminals: { live: 1 } }]],
  ]);
  const current = { machineId: 'local', ws: WS1, name: 'web', path: '/Users/me/web', pcName: 'MACBOOK' };
  const rows = mergePlaces(mru, fresh, current, { max: 8, myDeviceId: 'd_me', myDevice: 'MACBOOK' });
  assert.deepEqual(rows.map((r) => [r.machineId, r.ws, r.current]), [['local', WS1, true], ['m1', WS2, false], ['local', WS3, false]]);
  assert.equal(rows[1].name, 'api-renamed');
  assert.deepEqual(rows[1].notes, ['2 terminals running', 'open on PHONE', 'needs attention']);
  assert.equal(rows[2].missing, true);
  assert.deepEqual(rows[2].notes, ['1 terminal running']);
  assert.deepEqual(rows[0].notes, []);
  // plain object instead of a Map, and the cap
  const two = mergePlaces(mru, { m1: fresh.get('m1') }, null, { max: 2 });
  assert.equal(two.length, 2);
  assert.equal(two[0].name, 'api-renamed');
  assert.equal(two.some((r) => r.current), false);
});

function fakeStore() {
  const m = new Map();
  return {
    map: m,
    get: (k, d) => (m.has(k) ? JSON.parse(m.get(k)) : d),
    set: (k, v) => { m.set(k, JSON.stringify(v)); },
    del: (k) => { m.delete(k); },
  };
}

test('layoutGet / layoutSet: per place, the global value as the default', () => {
  const st = fakeStore();
  assert.equal(layoutGet(st, 'local/-', 'sideW', 300), 300);
  layoutSet(st, 'local/-', 'sideW', 260);
  assert.equal(layoutGet(st, 'local/-', 'sideW', 300), 260);
  // a place never seen starts from the last global value
  assert.equal(layoutGet(st, `m1/${WS2}`, 'sideW', 300), 260);
  layoutSet(st, `m1/${WS2}`, 'sideW', 400);
  assert.equal(layoutGet(st, `m1/${WS2}`, 'sideW', 300), 400);
  assert.equal(layoutGet(st, 'local/-', 'sideW', 300), 260);
  assert.equal(layoutGet(st, null, 'sideW', 300), 400);
  // false is a value, not "unset"
  layoutSet(st, 'local/-', 'panelVisible', false);
  layoutSet(st, `m1/${WS2}`, 'panelVisible', true);
  assert.equal(layoutGet(st, 'local/-', 'panelVisible', true), false);
  assert.deepEqual(st.get('wb.layout.index', []), [`m1/${WS2}`, 'local/-']);
});

test('layoutSet keeps the layout of the last 50 places', () => {
  const st = fakeStore();
  for (let i = 0; i < 55; i++) layoutSet(st, `p${i}/-`, 'panelH', 100 + i);
  const index = st.get('wb.layout.index', []);
  assert.equal(index.length, 50);
  assert.equal(index[0], 'p54/-');
  assert.equal(index[49], 'p5/-');
  for (let i = 0; i < 5; i++) assert.equal(st.map.has(`wb.layout.p${i}/-.panelH`), false);
  assert.equal(st.get('wb.layout.p5/-.panelH'), 105);
  // touching an old place moves it to the front
  layoutSet(st, 'p5/-', 'sideW', 220);
  assert.equal(st.get('wb.layout.index', [])[0], 'p5/-');
  assert.ok(LAYOUT_KEYS.includes('sideW') && LAYOUT_KEYS.includes('panelH'));
});

test('pcs.js with 2.4 handoff: loads in Node, the Move box needs the copies, Continue lists every copy', async () => {
  const { TEXTS } = await import('../../web/js/wb/handoff.js');
  assert.equal(TEXTS.moveHint, 'Turn on copies first.');
  const fs = await import('node:fs');
  const src = fs.readFileSync(new URL('../../web/js/wb/pcs.js', import.meta.url), 'utf8');
  // D11: the Move box is disabled while the copies are off, with the hint
  assert.match(src, /const moveBox = h\('input', \{[^}]*disabled: !on, title: on \? null : HANDOFF_TEXTS\.moveHint/);
  assert.match(src, /on \? null : h\('span', \{ class: 'tpw-note' \}, ` — \$\{HANDOFF_TEXTS\.moveHint\}`\)/);
  // D11: an offline PC's Continue rows come from routes.js continueRows (every copied project)
  assert.match(src, /continueRows as copyRows/);
  assert.match(src, /copyRows\(machines, mirror, copies, \{ here: thisLabel\(\) \}\)/);
  // the handoff setup after a 38-character pairing (C1)
  assert.match(src, /setup\.pairFinish\(pc\)/);
  // handoff-ui.js (imported by pcs.js) builds no DOM at import: pcs.js still loads here
  const ui = await import('../../web/js/wb/handoff-ui.js');
  assert.equal(typeof ui.showMacSetup, 'function');
  assert.equal(typeof ui.bannerNode, 'function');
});

/* ---------------------------------------------------------------- several windows (2.6) */

const src = (p) => fs.readFileSync(new URL(`../../${p}`, import.meta.url), 'utf8').replace(/\r\n/g, '\n');

test('every host command is registered, permitted and known to the build script', () => {
  const tauri = 'apps/desktop/src-tauri';
  const built = [...src(`${tauri}/build.rs`).split('const COMMANDS')[1].split('];')[0].matchAll(/"([a-z_]+)"/g)].map((m) => m[1]);
  const handled = [...src(`${tauri}/src/main.rs`).matchAll(/^\s+commands::([a-z_]+),$/gm)].map((m) => m[1]);
  assert.deepEqual([...handled].sort(), [...built].sort());
  const allowed = new Set(JSON.parse(src(`${tauri}/capabilities/workbench.json`)).permissions);
  const page = src('apps/desktop/ui/workbench.js');
  const called = new Set([...page.matchAll(/\binvoke\('([a-z_]+)'/g)].map((m) => m[1]));
  for (const cmd of ['window_open', 'window_list', 'window_switch', 'window_boot']) assert.ok(called.has(cmd), cmd);
  for (const cmd of called) assert.ok(allowed.has(`allow-${cmd.replace(/_/g, '-')}`), `${cmd} is not permitted`);
});

test('a folder opens in its own window; only moves and "this window" switch in place', () => {
  const page = src('apps/desktop/ui/workbench.js');
  const open = page.slice(page.indexOf('async function openPlace('), page.indexOf('let switching = false;'));
  assert.match(open, /if \(!info \|\| \(hint && hint\.copyOf\)\) return switchTo\(/);
  assert.match(open, /invoke\('window_open', target\)/);
  for (const fn of ['async function openFolder()', 'async function openLocalFolder()', 'async function openNewRepo(']) {
    const at = page.indexOf(fn);
    assert.ok(at > 0, fn);
    const body = page.slice(at, page.indexOf('\n  }\n', at));
    assert.match(body, /openPlace\(/, fn);
    assert.doesNotMatch(body, /switchTo\(/, fn);
  }
  const follow = page.slice(page.indexOf('async function tryFollow()'), page.indexOf('function offerFollow('));
  assert.ok(follow.indexOf('openWindows()') > 0 && follow.indexOf('openWindows()') < follow.indexOf('switchTo('));
});

test('a window never touches what another window shows', () => {
  const page = src('apps/desktop/ui/workbench.js');
  // Every page hears tp-switch: only the one it names switches.
  const heard = page.slice(page.indexOf("listen('tp-switch'"), page.indexOf('if (onSwitchRequest)'));
  assert.match(heard, /p\.label !== ownLabel\) return;/);
  assert.match(src('apps/desktop/src-tauri/src/wins.rs'), /struct SwitchTo \{\n[^}]*\blabel: String,/);
  // The offline move looks for a window on the copy before it puts any unsaved file there.
  const move = page.slice(page.indexOf('async function aoTryMove('), page.indexOf('function aoDirtyText('));
  assert.ok(move.indexOf("openElsewhere('local', ws)") > 0);
  assert.ok(move.indexOf("openElsewhere('local', ws)") < move.indexOf('aoPutBuffer('));
});
