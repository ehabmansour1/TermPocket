// Handoff 2.4, package U2 (web/js/wb/alwayson.js helpers, web/js/wb/wbterminal.js): continue the other
// computer's terminals and Claude conversations from the TERMINAL panel of the desktop app.
// Covers: the C14 U2 texts (shelfTabTitle/Banner, continueText, leaseText, takeBackText, worktreeRowText,
// worktreeTabSuffix, backOfferText, runningRowText, carriedText) and the pure helpers (carryPreview,
// splitShelf, mergeBySid, noteTexts, the continued list); the panel lists this folder's shelf terminals
// and the rest only with Show Other Terminals on This PC (the user's decision of 2026-12-26), a window
// without a folder lists all of them, Continue all calls sync.handoff.continue once per terminal in order
// with {timeout: 150000}, Enter on a shelf tab continues it, E_MAYBE_RUNNING offers Start a copy, rows are
// merged by sessionId, the lease banner and Take back (with the hand-over request: claudeStatus.asks /
// requests, sync.handoff.changed {handOver: "stopped"}), Keep both (sync.handoff.leases {keepBoth}),
// E_TX_DIVERGED on Continue (keepLocal), the services' notes [{code, text}], a Continue or Take back that
// ran out of time (E_TIMEOUT: the services go on) looking for its terminal or lease before it offers a retry,
// the feature appearing later (features.changed), the worktree tab suffix, and the website mode shows no
// Continue (the 2.3 read-only rows).
// Run in Node: the real panel on a tiny fake DOM, a fake workbench, connection and this computer's
// engine. The terminal views (termview.js, vsterm.js: xterm) are stubs (module.registerHooks: Node 22.15
// and later; the panel tests are skipped on an older Node). All data is made up.
import nodeTest from 'node:test';
import assert from 'node:assert/strict';
import * as nodeModule from 'node:module';

import {
  shelfTabTitle, shelfTabBanner, continueText, leaseText, takeBackText, worktreeRowText, worktreeTabSuffix,
  backOfferText, runningRowText, carriedText, carryPreview, splitShelf, mergeBySid, noteTexts, notesOf, isDivergedNote,
  readContinued, addContinued, continuedLive, shelfRowDesc, shelfSectionText, shelfOthersText, launchLine,
  otherWorktrees, worktreeOf, hasHandoff, claudeSid, shelfPaths, CONTINUE_TIMEOUT_MS, TERMINALS_OFF_TEXT, whenText, shelfBannerText,
  askText, newVersionText, openInNewWindowText, worktreeMadeText, worktreeWaitText, WORKTREES_TITLE,
} from '../../web/js/wb/alwayson.js';

const HOOKS = typeof nodeModule.registerHooks === 'function';
const test = nodeTest;
const panelTest = HOOKS ? nodeTest : (name, fn) => nodeTest(name, { skip: 'needs module.registerHooks (Node 22.15 or later)' }, fn);

const PC = '01PCENGINE0000000000000000';
const MAC = '01MACENGINE000000000000000';
const WS = '3f9a0c1d2e4b5a69';      // this folder (a copy here of the PC's folder PC_WS)
const PC_WS = '0123456789abcdef';
const PC_OTHER_WS = '1111111111111111';
const WT_WS = '2222222222222222';   // a worktree copy here of this repository
const MAC_WS = 'fedcba9876543210';
const SID = '0f8b5c2e-3a4d-4e6f-8a9b-1c2d3e4f5a6b';
const SID2 = '1a2b3c4d-5e6f-4a1b-8c2d-3e4f5a6b7c8d';
const at = (h, m) => new Date(2026, 11, 26, h, m).getTime();
const NOW = at(16, 30);

/* ------------------------------------------------------------------ the texts (C14 U2) */

test('handoff texts: tab title, tab banner (shell, Claude, on, untrusted), rows and sections', () => {
  assert.equal(shelfTabTitle('build', 'WINDOWS-PC'), 'build · from WINDOWS-PC');
  assert.equal(shelfTabTitle('', ''), 'Terminal · from the PC');
  const shell = { id: 's1', title: 'build', at: at(14, 2), trusted: true };
  assert.deepEqual(shelfTabBanner(shell, { pcName: 'WINDOWS-PC', now: NOW }), ['Last output from WINDOWS-PC at 14:02. Press Enter to continue here.']);
  const claude = { id: 's2', title: 'fix login', at: at(14, 2), trusted: true, claude: { sessionId: SID, cfgName: '.claude-a', args: ['--model', 'opus', '--mcp-config', '{}'] } };
  const { kept, dropped } = carryPreview(claude.claude.args);
  assert.deepEqual(shelfTabBanner(claude, { pcName: 'WINDOWS-PC', cmd: 'claudea', kept, dropped, now: NOW }), [
    'Claude conversation from WINDOWS-PC. Press Enter to continue it here. Runs: claudea --resume … --model opus',
    'Not carried: --mcp-config',
    'Claude may ask you to trust this folder the first time.',
  ]);
  assert.deepEqual(shelfTabBanner(claude, { pcName: 'WINDOWS-PC', now: NOW }), [
    'Claude conversation from WINDOWS-PC. Press Enter to continue it here. Runs: claude --resume …',
    'Claude may ask you to trust this folder the first time.',
  ], 'no launch command, nothing dropped');
  assert.deepEqual(shelfTabBanner({ ...shell, at: at(14, 2) }, { pcName: 'MACBOOK', online: true, now: NOW }),
    ['Last output from MACBOOK at 14:02. It still runs on MACBOOK: this is a read-only copy.']);
  assert.equal(shelfTabBanner({ ...shell, trusted: false }, { pcName: 'WINDOWS-PC', now: NOW })[0], "Not from WINDOWS-PC's TermPocket");
  assert.equal(shelfTabBanner({ ...shell, at: at(14, 2) - 86400000 }, { pcName: 'WINDOWS-PC', now: NOW })[0],
    'Last output from WINDOWS-PC yesterday 14:02. Press Enter to continue here.');

  assert.equal(shelfSectionText('WINDOWS-PC'), 'Terminals on WINDOWS-PC (off)');
  assert.equal(shelfSectionText('MACBOOK', true), 'Running on MACBOOK');
  assert.equal(shelfOthersText('WINDOWS-PC'), 'Other terminals on WINDOWS-PC (off)');
  assert.equal(shelfOthersText('MACBOOK', true), 'Other terminals running on MACBOOK');
  assert.equal(shelfRowDesc(shell, { pcName: 'WINDOWS-PC', now: NOW }), '· from 14:02');
  assert.equal(shelfRowDesc(claude, { pcName: 'WINDOWS-PC', now: NOW }), '· from 14:02 · Claude');
  assert.equal(shelfRowDesc({ ...shell, trusted: false }, { pcName: 'WINDOWS-PC', now: NOW }), "· Not from WINDOWS-PC's TermPocket");
  assert.equal(shelfRowDesc(claude, { pcName: 'WINDOWS-PC', held: { id: 'a', title: 'build' }, now: NOW }), '· Continue in your terminal build');
  assert.equal(runningRowText({ at: at(16, 28), claude: { sessionId: SID } }, NOW), '· last output 16:28 · Claude');
  assert.equal(runningRowText({}, NOW), '· running');
  assert.equal(shelfRowDesc(shell, { pcName: 'MACBOOK', online: true, now: NOW }), '· last output 14:02');
  assert.equal(TERMINALS_OFF_TEXT, 'Terminal output is not kept on your server. Turn it on in Welcome › Keep working when a computer is off.');
});

test('handoff texts: Continue (progress, notes, errors), Take back, leases', () => {
  assert.equal(continueText('catchup', { done: 2, total: 5 }), 'Catching up from your server (2 of 5 projects)…');
  // the catch-up of one folder (the services: {id, phase: "catchup", done: 0, total: 1, waited}): no count
  assert.equal(continueText('catchup', { done: 0, total: 1 }), 'Catching up from your server…');
  assert.equal(continueText('catchup', { done: 1, total: 2 }), 'Catching up from your server (1 of 2 projects)…');
  assert.equal(continueText('catchup', {}), 'Catching up from your server…');
  assert.equal(continueText('conversation', { done: 3 * 1048576, total: 12 * 1048576 }), 'Getting the conversation (3 of 12 MB)…');
  assert.equal(continueText('conversation', { done: 524288, total: 2 * 1048576 }), 'Getting the conversation (0.5 of 2 MB)…');
  assert.equal(continueText('noCopy', { here: 'This Mac' }), 'There is no copy of this folder on this Mac. The terminal starts in your home folder.');
  assert.equal(continueText('noCfg', { cfg: '.claude-a', here: 'This Mac' }), 'The Claude settings folder .claude-a is not on this Mac. Using ~/.claude.');
  assert.equal(continueText('stale'), 'This copy may be missing the last changes.');
  assert.equal(continueText('tail', { n: 12 }), 'The last 12 lines here never reached your server. They are saved as a copy.');
  assert.equal(continueText('offLive', { name: 'MACBOOK' }), 'MACBOOK went off while Claude was running there. Its last messages may be missing.');
  assert.equal(continueText('maybeRunning', { name: 'WINDOWS-PC' }), 'Claude may still be running on WINDOWS-PC.');
  assert.equal(continueText('sameHere', { title: 'build' }), 'Continue in your terminal build');
  assert.equal(continueText('busy'), 'Claude already runs this conversation in another terminal here.');
  assert.equal(continueText('diverged'), 'This conversation changed on both computers.');
  assert.equal(continueText('untrusted', { name: 'WINDOWS-PC' }), "Not from WINDOWS-PC's TermPocket");
  assert.equal(continueText('lease', { name: 'MACBOOK', at: at(14, 5), now: NOW }), 'Continued on MACBOOK at 14:05');
  assert.equal(continueText('nope'), '');
  // the notes of an answer: codes, objects, free text, each once
  assert.deepEqual(noteTexts(['NO_COPY', { code: 'NO_CFG', cfg: '.claude-glm' }, { code: 'TAIL', n: 3 }, 'STALE', 'STALE'], { here: 'This Mac', name: 'WINDOWS-PC' }), [
    'There is no copy of this folder on this Mac. The terminal starts in your home folder.',
    'The Claude settings folder .claude-glm is not on this Mac. Using ~/.claude.',
    'The last 3 lines here never reached your server. They are saved as a copy.',
    'This copy may be missing the last changes.',
  ]);
  assert.deepEqual(noteTexts('This copy may be missing the last changes.'), ['This copy may be missing the last changes.']);
  assert.deepEqual(noteTexts({ code: 'OFF_LIVE' }, { name: 'MACBOOK' }), ['MACBOOK went off while Claude was running there. Its last messages may be missing.']);
  assert.deepEqual(noteTexts(null), []);
  // the services' notes [{code, text}]: the text as they wrote it; the contract's codes without a text
  assert.deepEqual(noteTexts([
    { code: 'NO_COPY', text: 'There is no copy of app on this Mac. The terminal starts in your home folder.' },
    { code: 'TAIL_SAVED', text: 'The last 7 lines here never reached your server. They are saved as a copy.' },
    { code: 'MAYBE_STALE' },
    { code: 'WENT_OFF' },
    { code: 'TAIL_SAVED', n: 2 },
  ], { here: 'This Mac', name: 'MACBOOK' }), [
    'There is no copy of app on this Mac. The terminal starts in your home folder.',
    'The last 7 lines here never reached your server. They are saved as a copy.',
    'This copy may be missing the last changes.',
    'MACBOOK went off while Claude was running there. Its last messages may be missing.',
    'The last 2 lines here never reached your server. They are saved as a copy.',
  ]);
  assert.deepEqual(noteTexts(['MAYBE_STALE', 'MAYBE_STALE']), ['This copy may be missing the last changes.']);
  assert.deepEqual(noteTexts([{ code: 'SOMETHING_NEW', text: '  A note of a newer engine.  ' }]), ['A note of a newer engine.']);
  assert.deepEqual(noteTexts([{ code: 'SOMETHING_NEW' }]), [], 'an unknown code without a text: nothing to tell');
  // notesOf: the answer's notes, else its older `note`
  const n1 = [{ code: 'NO_CFG', text: 'x' }];
  assert.equal(notesOf({ notes: n1, note: 'NO_COPY' }), n1);
  assert.equal(notesOf({ note: 'NO_COPY' }), 'NO_COPY');
  assert.deepEqual(notesOf({}), []);
  assert.deepEqual(notesOf(null), []);
  assert.equal(isDivergedNote('DIVERGED'), true);
  assert.equal(isDivergedNote(['STALE', { code: 'DIVERGED' }]), true);
  assert.equal(isDivergedNote('This conversation changed on both computers. Kept as a new one.'), true);
  assert.equal(isDivergedNote('STALE'), false);

  assert.equal(takeBackText('getting', { name: 'MACBOOK' }), 'Getting the newer conversation from MACBOOK…');
  assert.equal(takeBackText('holderLive', { name: 'MACBOOK' }), 'MACBOOK is still running this conversation.');
  assert.equal(takeBackText('waiting', { name: 'MACBOOK' }), 'Waiting for MACBOOK to hand it over…');
  assert.equal(takeBackText('kept', { name: 'MACBOOK' }), 'MACBOOK keeps this conversation.');
  assert.equal(takeBackText('exitFirst'), 'Exit Claude here first (type /exit), then press Take back.');
  assert.equal(takeBackText('shellBusy'), 'Close the program in this terminal first, then Take back.');
  assert.equal(takeBackText('asks', { name: 'WINDOWS-PC' }), 'WINDOWS-PC asks to continue this conversation.');
  assert.equal(askText('MACBOOK'), 'Ask MACBOOK to hand it over');
  assert.equal(newVersionText('WINDOWS-PC'), "Continue WINDOWS-PC's version as a new conversation");

  const lease = { id: 'a', sid: SID, state: 'elsewhere', holder: MAC, name: 'MACBOOK', at: at(14, 5) };
  assert.deepEqual(leaseText(lease, { now: NOW }), { text: 'Continued on MACBOOK at 14:05', actions: ['takeBack'], tone: 'info' });
  assert.deepEqual(leaseText(lease, { now: NOW, running: true }), {
    text: 'This conversation continued on MACBOOK at 14:05. Typing here makes two versions. Exit Claude here (type /exit), then press Take back.',
    actions: ['takeBack'], tone: 'warn',
  });
  assert.deepEqual(leaseText({ ...lease, state: 'held' }, { now: NOW }), {
    text: 'This conversation continued on MACBOOK at 14:05. Claude here was stopped mid-step.', actions: ['takeBack', 'keepBoth'], tone: 'warn',
  });
  assert.equal(leaseText({ ...lease, state: 'held' }, { now: NOW, kept: true }).text, "This copy's conversation stays on this computer only.");
  assert.deepEqual(leaseText({ ...lease, state: 'held', kept: true }, { now: NOW }), { text: "This copy's conversation stays on this computer only.", actions: [], tone: 'info' }, 'Keep both: the lease says kept');
  // the holder: a hand-over request merged from claudeStatus.requests
  assert.deepEqual(leaseText({ id: 'a', sid: SID, state: 'mine', ask: { machineId: PC, name: 'WINDOWS-PC', at: at(16, 29) } }), {
    text: 'WINDOWS-PC asks to continue this conversation.', actions: ['handOver', 'keepHere'], tone: 'info',
  });
  assert.deepEqual(leaseText({ ...lease, state: 'unknown' }, { now: NOW }), {
    text: 'Could not check if this conversation continued on another computer.', actions: ['continueHere'], tone: 'warn',
  });
  assert.equal(leaseText({ ...lease, state: 'mine' }), null);
  assert.equal(leaseText({ ...lease, state: 'waiting' }), null);
  assert.deepEqual(leaseText({ id: 'a', sid: SID, state: 'mine', ask: { from: { machine: PC, name: 'WINDOWS-PC' } } }), {
    text: 'WINDOWS-PC asks to continue this conversation.', actions: ['handOver', 'keepHere'], tone: 'info',
  });
});

test('handoff texts: what crosses computers (carryPreview, carriedText, launchLine)', () => {
  let r = carryPreview(['--model', 'opus', '--permission-mode', 'plan', '--dangerously-skip-permissions', '--mcp-config', '{"x":1}', '--plugin-dir', '/p', '--verbose']);
  assert.deepEqual(r.kept, ['--model', 'opus', '--permission-mode', 'plan', '--dangerously-skip-permissions']);
  assert.deepEqual(r.dropped, ['--mcp-config', '--plugin-dir', '--verbose']);
  r = carryPreview(['--add-dir', 'C:\\shared', '--add-dir=C:\\gone', '--allowedTools', 'Bash', '--agent=reviewer'], { 'C:\\shared': '/Users/me/shared' });
  assert.deepEqual(r.kept, ['--add-dir', '/Users/me/shared', '--allowedTools', 'Bash', '--agent', 'reviewer']);
  assert.deepEqual(r.dropped, ['--add-dir'], 'an --add-dir that does not map is not carried');
  assert.equal(carriedText(['--mcp-config', '--plugin-dir', '--mcp-config']), 'Not carried: --mcp-config, --plugin-dir');
  assert.equal(carriedText([]), '');
  assert.equal(launchLine('claudea', ['--model', 'opus']), 'claudea --resume … --model opus');
  assert.equal(launchLine('rm -rf /', []), 'claude --resume …', 'only a plain command name');
  assert.equal(launchLine('', ['--add-dir', '/Users/me/my dir']), 'claude --resume … --add-dir "/Users/me/my dir"');
});

test('handoff texts: worktrees, the back offer, the worktree copies', () => {
  assert.equal(WORKTREES_TITLE, 'Other worktrees of this repository');
  assert.equal(worktreeRowText({ path: '/r/app-fix', name: 'app-fix', branch: 'fix-login', changes: 3 }), 'app-fix · fix-login · 3 changes');
  assert.equal(worktreeRowText({ path: '/r/app-fix', name: 'app-fix', branch: 'fix-login', ahead: 2 }), 'app-fix · fix-login · 2 commits not pushed');
  assert.equal(worktreeRowText({ path: '/r/app-old', name: 'app-old', detached: true }), 'app-old · detached');
  assert.equal(worktreeRowText({ path: '/r/x', branch: 'b', changes: 999, ahead: 1 }), 'x · b · 999+ changes · 1 commit not pushed');
  const res = {
    repo: { top: '/r/app', main: '/r/app' },
    list: [
      { path: '/r/app', name: 'app', branch: 'main', main: true, current: true },
      { path: '/r/app-fix', name: 'app-fix', branch: 'fix-login', ws: WT_WS },
      { path: '/r/app-gone', name: 'app-gone', prunable: true },
    ],
  };
  assert.deepEqual(otherWorktrees(res).map((w) => w.name), ['app-fix']);
  assert.equal(worktreeOf('/r/app-fix/src/x', res.list).name, 'app-fix');
  assert.equal(worktreeOf('/r/app/src', res.list), null, 'the main checkout is not a linked worktree');
  assert.equal(worktreeTabSuffix(['/r/app-fix/src'], res.list), ' · worktree app-fix');
  assert.equal(worktreeTabSuffix([null, '/r/app/x', '/r/app-fix'], res.list), ' · worktree app-fix', "the terminal's folder or Claude's last folder");
  assert.equal(worktreeTabSuffix(['/r/app'], res.list), '');
  assert.equal(worktreeTabSuffix([], []), '');
  assert.equal(backOfferText('WINDOWS-PC', 2, 'This Mac'), 'WINDOWS-PC is back. 2 terminals you continued here keep running on this Mac.');
  assert.equal(backOfferText({ name: 'WINDOWS-PC' }, 1, 'This Mac'), 'WINDOWS-PC is back. 1 terminal you continued here keeps running on this Mac.');
  assert.equal(backOfferText('WINDOWS-PC', 0), 'WINDOWS-PC is back.');
  assert.equal(openInNewWindowText('WINDOWS-PC'), 'Open WINDOWS-PC in a new window');
  assert.equal(worktreeMadeText('app-fix', 'fix-login', 'WINDOWS-PC'), 'Made worktree app-fix on branch fix-login, like on WINDOWS-PC.');
  assert.equal(worktreeWaitText('fix-login'), 'Waiting: branch fix-login is in use in another folder here.');
});

test('handoff helpers: this folder\'s shelf terminals, rows merged by sid, the continued list', () => {
  const items = [
    { id: 't1', ws: PC_WS, cwd: 'C:\\src\\app' },
    { id: 't2', ws: PC_OTHER_WS, cwd: 'C:\\src\\app', claude: { sessionId: SID, cwd: 'C:\\src\\app', lastCwd: 'C:\\src\\app-fix' } },
    { id: 't3', ws: PC_OTHER_WS, cwd: 'C:\\other' },
    { id: 't4', ws: null, cwd: 'C:\\src\\app\\lib' },
  ];
  assert.deepEqual(shelfPaths(items[1]), ['C:\\src\\app-fix', 'C:\\src\\app']);
  assert.equal(claudeSid(items[1]), SID);
  assert.equal(claudeSid({ claude: { sessionId: 'not-a-uuid' } }), null);
  const maps = new Map([
    ['C:\\src\\app-fix', { ws: WT_WS, path: '/Users/me/app-fix', top: '/Users/me/app-fix', how: 'worktree', caughtUp: true }],
    ['C:\\other', { ws: MAC_WS, path: '/Users/me/other', how: 'none' }],
  ]);
  // a window of this computer (a copy of PC_WS): by the PC's folder id, by maps into the copy or a worktree copy
  let s = splitShelf(items, { folder: true, pcWs: PC_WS, localWs: [WS, WT_WS], localPaths: ['/Users/me/app'], maps });
  assert.deepEqual(s.mine.map((t) => t.id), ['t1', 't2']);
  assert.deepEqual(s.rest.map((t) => t.id), ['t3', 't4']);
  // a window of the PC: by its roots there
  s = splitShelf(items, { folder: true, pcWs: PC_WS, remoteRoots: ['C:\\src\\app'] });
  assert.deepEqual(s.mine.map((t) => t.id), ['t1', 't2', 't4']);
  // no folder: every terminal is this window's
  s = splitShelf(items, { folder: false });
  assert.deepEqual(s.mine.map((t) => t.id), ['t1', 't2', 't3', 't4']);
  assert.deepEqual(s.rest, []);

  const merged = mergeBySid(items, new Map([[SID, { id: 'a', title: 'build' }]]));
  assert.deepEqual([...merged.entries()], [['t2', { id: 'a', title: 'build' }]]);

  let list = addContinued([], { from: PC, id: 't1', term: 'n1', at: 5 });
  list = addContinued(list, { from: PC, id: 't1', term: 'n2', at: 6 });
  list = addContinued(JSON.stringify(list), { from: PC, id: 't2', term: 'n3', at: 7 });
  assert.deepEqual(list.map((r) => r.term), ['n2', 'n3'], 'the same shelf terminal once, the newest kept');
  assert.deepEqual(readContinued('not json'), []);
  assert.equal(continuedLive(list, [{ id: 'n2' }, { id: 'n3', dormant: { endedAt: 1 } }, { id: 'x' }]), 1);
  assert.equal(hasHandoff(['pty2', 'handoff']), true);
  assert.equal(hasHandoff(['pty2']), false);
  assert.equal(CONTINUE_TIMEOUT_MS, 150000);
});

/* ------------------------------------------------------------------ the panel: views (stubs) */

globalThis.__termViews = [];
const STUBS = new Map([
  ['/web/js/termview.js', `
export function hasFeature(conn, feature) {
  if (conn && typeof conn.has === 'function') return conn.has(feature);
  const f = conn && conn.info && Array.isArray(conn.info.features) ? conn.info.features : null;
  return !!f && f.includes(feature);
}
export function openTermView(ctx, o) {
  const api = { id: o.id, title: o.title, host: o.embed && o.embed.host, readOnly: o.readOnly || null, banners: [], vts: [], closed: 0, focused: 0,
    close() { api.closed++; }, focus() { api.focused++; }, onActivate() {}, onDeactivate() {} };
  if (o.readOnly) { api.setBanner = (b) => { api.banners.push(b); }; api.setVt = (vt) => { api.vts.push(vt); }; }
  globalThis.__termViews.push(api);
  return api;
}
`],
  ['/web/js/vsterm.js', `
export const MIRROR_PROFILE = 'TermPocket (mirrored)';
export async function getMirrorDefault() { return null; }
export async function setMirrorDefault() {}
export function openVsTermView() { throw new Error('the Live view is not used without VS Code'); }
`],
]);
if (HOOKS) {
  nodeModule.registerHooks({
    load(url, context, nextLoad) {
      for (const [tail, source] of STUBS) if (url.endsWith(tail)) return { format: 'module', source, shortCircuit: true };
      return nextLoad(url, context);
    },
  });
}

/* ------------------------------------------------------------------ a tiny DOM */

let docRoot = null;
class FakeNode {
  constructor() { this.parentNode = null; this.childNodes = []; this.listeners = new Map(); }
  get parentElement() { return this.parentNode instanceof FakeElement ? this.parentNode : null; }
  get isConnected() { let n = this; while (n.parentNode) n = n.parentNode; return n === docRoot; }
  get textContent() { return this.childNodes.map((c) => c.textContent).join(''); }
  set textContent(v) { for (const c of this.childNodes) c.parentNode = null; this.childNodes = []; if (String(v)) this.insert(new FakeText(v)); }
  insert(n) {
    if (n.isFragment) { for (const k of [...n.childNodes]) this.insert(k); return; }
    if (n.parentNode) n.remove();
    n.parentNode = this;
    this.childNodes.push(n);
  }
  append(...nodes) { for (const n of nodes) this.insert(n instanceof FakeNode ? n : new FakeText(n)); }
  appendChild(n) { this.insert(n); return n; }
  remove() { const p = this.parentNode; if (p) { p.childNodes = p.childNodes.filter((k) => k !== this); this.parentNode = null; } }
  replaceChildren(...nodes) { for (const k of [...this.childNodes]) k.remove(); this.append(...nodes); }
  contains(n) { for (let x = n; x; x = x.parentNode) if (x === this) return true; return false; }
  addEventListener(type, fn) { if (!this.listeners.has(type)) this.listeners.set(type, new Set()); this.listeners.get(type).add(fn); }
  removeEventListener(type, fn) { const s = this.listeners.get(type); if (s) s.delete(fn); }
}
class FakeText extends FakeNode {
  constructor(s) { super(); this.data = String(s); }
  get textContent() { return this.data; }
  set textContent(v) { this.data = String(v); }
}
class FakeElement extends FakeNode {
  constructor(tag) {
    super();
    this.tagName = String(tag).toUpperCase();
    this.attributes = new Map();
    this.style = {};
    this.dataset = {};
    this.className = '';
    this.hidden = false;
    this.scrollTop = 0;
    this.clientHeight = 0;
    const self = this;
    const list = () => self.className.split(/\s+/).filter(Boolean);
    this.classList = {
      contains: (c) => list().includes(c),
      add: (...cs) => { self.className = [...new Set([...list(), ...cs])].join(' '); },
      remove: (...cs) => { self.className = list().filter((k) => !cs.includes(k)).join(' '); },
      toggle: (c, force) => {
        const on = force === undefined ? !list().includes(c) : !!force;
        if (on) self.classList.add(c); else self.classList.remove(c);
        return on;
      },
    };
  }
  get children() { return this.childNodes.filter((c) => c instanceof FakeElement); }
  setAttribute(k, v) { this.attributes.set(k, String(v)); }
  getAttribute(k) { return this.attributes.has(k) ? this.attributes.get(k) : null; }
  removeAttribute(k) { this.attributes.delete(k); }
  hasAttribute(k) { return this.attributes.has(k); }
  getBoundingClientRect() { return { left: 0, top: 0, right: 0, bottom: 0, width: 0, height: 0 }; }
  scrollIntoView() {}
  focus() {}
  matches(sel) { return /^(\.[\w-]+)+$/.test(sel) && sel.slice(1).split('.').every((c) => this.classList.contains(c)); }
  closest(sel) { for (let x = this; x instanceof FakeElement; x = x.parentNode) if (x.matches(sel)) return x; return null; }
  querySelectorAll(sel) { return findAll(this, (e) => e.matches(sel)); }
  querySelector(sel) { return this.querySelectorAll(sel)[0] || null; }
}
function findAll(root, pred) {
  const out = [];
  const walk = (n) => { for (const c of n.children) { if (pred(c)) out.push(c); walk(c); } };
  walk(root);
  return out;
}
/** A DOM event that bubbles from `target`. */
function fire(target, type, extra = {}) {
  let stopped = false;
  let prevented = false;
  const ev = { type, target, button: 0, clientX: 0, clientY: 0, preventDefault() { prevented = true; }, stopPropagation() { stopped = true; }, ...extra };
  for (let n = target; n && !stopped; n = n.parentNode) {
    const fns = n.listeners.get(type);
    if (!fns) continue;
    ev.currentTarget = n;
    for (const fn of [...fns]) fn(ev);
  }
  return { ev, prevented: () => prevented };
}

docRoot = new FakeElement('html');
const head = docRoot.appendChild(new FakeElement('head'));
const body = docRoot.appendChild(new FakeElement('body'));
globalThis.Node = FakeNode;
globalThis.Element = FakeElement;
globalThis.document = {
  documentElement: docRoot,
  head,
  body,
  activeElement: null,
  visibilityState: 'visible',
  createElement: (t) => new FakeElement(t),
  createElementNS: (ns, t) => new FakeElement(t),
  createTextNode: (s) => new FakeText(s),
  createDocumentFragment: () => { const f = new FakeElement('#fragment'); f.isFragment = true; return f; },
  querySelectorAll: (sel) => docRoot.querySelectorAll(sel),
  querySelector: (sel) => docRoot.querySelector(sel),
  addEventListener() {},
  removeEventListener() {},
};
globalThis.window = {
  innerHeight: 800,
  addEventListener() {},
  removeEventListener() {},
  matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }),
};
globalThis.requestAnimationFrame = (fn) => setTimeout(() => fn(0), 0);
globalThis.cancelAnimationFrame = (id) => clearTimeout(id);
const fakeStore = (map) => ({
  getItem: (k) => (map.has(k) ? map.get(k) : null),
  setItem: (k, v) => { map.set(k, String(v)); },
  removeItem: (k) => { map.delete(k); },
  clear: () => { map.clear(); },
});
const storage = new Map();
const sessionMap = new Map();
Object.defineProperty(globalThis, 'localStorage', { value: fakeStore(storage), configurable: true, writable: true });
Object.defineProperty(globalThis, 'sessionStorage', { value: fakeStore(sessionMap), configurable: true, writable: true });

const { register } = HOOKS ? await import('../../web/js/wb/wbterminal.js') : {};
const { terminalOfSession } = await import('../../web/js/wb/backend.js');

/* ------------------------------------------------------------------ the workbench and this computer */

const SHOW = 'Show Other Terminals on This PC';
const tick = () => new Promise((resolve) => { setImmediate(resolve); });
const settle = async (n = 40) => { for (let i = 0; i < n; i++) await tick(); };
const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });
const rpcError = (code, data) => Object.assign(new Error(code), { name: 'RpcError', code, data });
// The panel words times against the clock ("14:02" today, "yesterday 14:02", "Dec 26"): so do these.
const when = (ms) => whenText(ms, Date.now());
const atWhen = (ms) => { const w = when(ms); return /^\d/.test(w) ? `at ${w}` : w; };

const session = (id, title, ws, extra = {}) => ({ id, title, titleSet: true, shell: 'zsh', cwd: '/Users/me/app', createdAt: 1, ...(ws ? { ws } : {}), ...extra });
/** A shelf terminal of another computer (sync.shelf.list terms[]). */
const shelfTerm = (id, title, extra = {}) => ({ id, ws: PC_WS, title, cwd: 'C:\\src\\app', cols: 100, rows: 30, at: at(14, 2), lines: 40, hasFull: false, trusted: true, ...extra });

/**
 * Mounts the TERMINAL panel of the desktop app (or of the website: desktop false). o.computer: this
 * computer's engine answers by method (value or function of the params); the calls are recorded.
 */
async function mountPanel(o = {}) {
  const {
    windowId = WS, local = true, desktop = true, features = ['pty2', 'handoff'], mine = [], others = [],
    offlinePc = { engineId: PC, name: 'WINDOWS-PC', ws: PC_WS }, pcOfFolder = { engineId: PC, name: 'WINDOWS-PC', ws: PC_WS, online: false, remote: false },
    computer = {}, wbAnswers = {}, stored = {}, folders = windowId ? ['/Users/me/app'] : [], thisEngine = MAC,
  } = o;
  storage.clear();
  sessionMap.clear();
  for (const [k, v] of Object.entries(stored)) storage.set(`termpocket.${k}`, JSON.stringify(v));
  globalThis.__termViews = [];
  const calls = [];       // this computer's engine: {m, p, o}
  const wbCalls = [];
  const menus = [];
  const notes = [];
  const switches = [];
  const events = new Map();
  const conn = {
    online: true,
    info: { features: [] },
    on: () => () => {},
    request(m, p) {
      if (m === 'pty.list') return Promise.resolve(mine);
      return Promise.reject(Object.assign(new Error(`no ${m} here`), { code: 'E_NOMETHOD' }));
    },
  };
  const engine = {
    'sync.handoff.get': { peers: [{ machineId: PC, name: 'WINDOWS-PC', online: false, lastSeen: at(14, 5) }], catchUp: { done: 5, total: 5 }, claudeLaunch: { '.claude-a': 'claudea' } },
    'sync.links': { links: [{ ws: WS, root: '/Users/me/app', tags: ['t1'], peer: { machineId: PC, ws: PC_WS } }] },
    'sync.shelf.list': { terms: [] },
    'sync.shelf.get': (p) => ({ id: p.id, vt: `output of ${p.id}\r\n`, cols: 100, rows: 30, at: at(14, 2), hasFull: false }),
    'sync.shelf.status': { state: 'on' },
    'sync.handoff.map': () => ({ ws: null, path: null, how: 'none', caughtUp: true }),
    'sync.handoff.leases': { terms: [] },
    'sync.handoff.continue': (p) => ({ id: `new-${p.id}`, ws: WS, cwd: '/Users/me/app', claude: 'shell' }),
    'sync.handoff.takeBack': {},
    'sync.handoff.ask': {},
    'pty.list': mine,
    ...computer,
  };
  const base = {
    'terminals.list': () => mine.map(terminalOfSession),
    'terminals.others': () => others.map(terminalOfSession),
    'git.worktrees': { repo: { top: '/Users/me/app', main: '/Users/me/app' }, list: [{ path: '/Users/me/app', name: 'app', branch: 'main', main: true, current: true }] },
    ...wbAnswers,
  };
  let spec = null;
  const app = {
    conn, vs: null, local, machineId: local ? 'local' : 'm_pc',
    thisComputer: {
      call(m, p, opt) {
        calls.push({ m, p, o: opt });
        const a = engine[m];
        if (a === undefined) return Promise.reject(Object.assign(new Error(`unexpected ${m}`), { code: 'E_NOMETHOD' }));
        try { return Promise.resolve(typeof a === 'function' ? a(p) : a); } catch (err) { return Promise.reject(err); }
      },
      features: async () => features,
      on(ev, fn) {
        if (!events.has(ev)) events.set(ev, new Set());
        events.get(ev).add(fn);
        return () => events.get(ev).delete(fn);
      },
    },
    alwaysOn: {
      offlinePc: () => offlinePc,
      onChange: () => () => {},
      pcOfFolder: () => pcOfFolder,
    },
    thisEngineId: () => thisEngine,
    thisComputerLabel: () => 'This Mac',
    async switchTo(id, ws, hint) { switches.push({ id, ws, hint }); return true; },
  };
  if (desktop) app.desktop = true;
  const wb = {
    windowId,
    workspace: { folders },
    can: (c) => c !== 'vscode',
    app,
    call(m, p) {
      wbCalls.push({ m, p });
      const a = base[m];
      if (a === undefined) return Promise.reject(Object.assign(new Error(`unexpected ${m}`), { code: 'E_UNSUPPORTED' }));
      try { return Promise.resolve(typeof a === 'function' ? a(p) : a); } catch (err) { return Promise.reject(err); }
    },
    onVsc() { return () => {}; },
    onWindowChange() { return () => {}; },
    panel: { register(s) { spec = s; }, show() {}, isVisible: () => true, toggle() {} },
    commands: { has: () => false, register() {}, run() {} },
    contextMenu(atXY, items) { menus.push(items); return { close() {} }; },
    notify(message, opt) { notes.push({ message, severity: opt && opt.severity, actions: (opt && opt.actions) || [] }); return { close() {} }; },
    dialog: async () => 1,
    quickInput: async () => null,
  };
  register(wb);
  const container = document.createElement('div');
  body.append(container);
  const view = spec.mount(container, {});
  view.show();
  await settle();

  const rows = (el) => (el ? el.querySelectorAll('.wbc-row') : []);
  const label = (row) => row.querySelector('.wbc-label').textContent;
  const desc = (row) => { const d = row.querySelector('.wbc-term-desc'); return d ? d.textContent : ''; };
  /** The handoff sections: [{pc, label, rows, rest: {label, rows} | null}] (shown boxes only). */
  const sections = () => {
    const boxes = findAll(container, (e) => e.getAttribute('data-pc') && !e.hidden);
    return boxes.map((b) => ({
      pc: b.getAttribute('data-pc'),
      rest: b.classList.contains('wbc-term-shelf-rest'),
      label: b.querySelector('.wbc-term-others-head').querySelector('.wbc-label').textContent,
      rows: rows(b),
      box: b,
    }));
  };
  const folderTree = findAll(container, (e) => e.classList.contains('wbc-term-list') && !e.classList.contains('wbc-term-others-list'))[0];
  const P = {
    wb, app, view, container, calls, wbCalls, menus, notes, switches, engine,
    views: () => globalThis.__termViews,
    called: (m) => calls.filter((c) => c.m === m),
    sections,
    rows, label, desc,
    folderLabels: () => rows(folderTree).map(label),
    legacyShelf: () => findAll(container, (e) => e.classList.contains('wbc-term-shelf-box') && !e.getAttribute('data-pc'))[0],
    emit(ev, p) { for (const fn of [...(events.get(ev) || [])]) fn(p); },
    listeners: (ev) => (events.get(ev) || new Set()).size,
    async menu(open) {
      const n = menus.length;
      open();
      await settle();
      assert.equal(menus.length, n + 1, 'a menu opened');
      return menus[n];
    },
    more() { return P.menu(() => fire(findAll(container, (e) => e.title === 'Views and More Actions...')[0], 'click')); },
    async click(row) { fire(row, 'click'); await settle(); },
    /** The read-only view opened for a shelf terminal (by its title), or undefined. */
    shelfView: (title) => globalThis.__termViews.filter((v) => v.readOnly && v.title === title).at(-1),
  };
  return P;
}

const itemsOf = (menu, lbl) => menu.filter((it) => it !== 'sep' && it.label === lbl);
/** The banner a read-only view shows now: the last setBanner, else what it was opened with. */
const bannerOf = (v) => (v.banners.length ? v.banners.at(-1) : v.readOnly);
const actionOf = (b, lbl) => (b.actions || []).find((a) => a.label === lbl);

function noConsoleErrors(t) {
  const errors = [];
  const orig = console.error;
  console.error = (...a) => { errors.push(a.map(String).join(' ')); };
  t.after(() => { console.error = orig; });
  return () => assert.deepEqual(errors, [], 'no console.error');
}

/* ------------------------------------------------------------------ the panel */

const WORKTREES = {
  repo: { top: '/Users/me/app', main: '/Users/me/app' },
  list: [
    { path: '/Users/me/app', name: 'app', branch: 'main', main: true, current: true },
    { path: '/Users/me/app-fix', name: 'app-fix', branch: 'fix-login', ws: WT_WS },
  ],
};
const FOLDER_SHELF = [
  shelfTerm('t1', 'build', { at: at(14, 2) }),                                    // this folder on the PC
  shelfTerm('t2', 'fix login', { ws: PC_OTHER_WS, at: at(13, 50), claude: { sessionId: SID, cfgName: '.claude-a', cwd: 'C:\\src\\app', lastCwd: 'C:\\src\\app-fix', args: ['--model', 'opus', '--mcp-config', '{}'], running: false } }),
  shelfTerm('t3', 'notes', { ws: PC_OTHER_WS, cwd: 'C:\\other', at: at(13, 40) }), // another folder
];
const FOLDER_MAPS = (p) => (p.path === 'C:\\src\\app-fix'
  ? { ws: WT_WS, path: '/Users/me/app-fix', top: '/Users/me/app-fix', how: 'worktree', caughtUp: true }
  : { ws: null, path: null, how: 'none', caughtUp: true });

panelTest('handoff panel: this folder\'s shelf terminals; the rest only with Show Other Terminals on This PC', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({
    mine: [session('a', 'build', WS), session('b', 'server', WS, { cwd: '/Users/me/app-fix/src' })],
    computer: { 'sync.shelf.list': { terms: FOLDER_SHELF }, 'sync.handoff.map': FOLDER_MAPS },
    wbAnswers: { 'git.worktrees': WORKTREES },
  });
  t.after(() => P.view.dispose());
  // The worktree suffix of a terminal of this computer whose folder is inside a linked worktree.
  assert.deepEqual(P.folderLabels(), ['build', 'server · worktree app-fix']);
  let s = P.sections();
  assert.equal(s.length, 1, 'one section, no "Other terminals" group while the item is off');
  assert.equal(s[0].label, 'Terminals on WINDOWS-PC (off)');
  assert.deepEqual(s[0].rows.map(P.label), ['build', 'fix login'], 'by the PC folder id, and by Claude\'s last folder (a worktree copy here)');
  assert.deepEqual(s[0].rows.map(P.desc), [` · from ${when(at(14, 2))}`, ` · from ${when(at(13, 50))} · Claude`]);
  assert.equal(P.legacyShelf().hidden, true, 'the 2.3 list is not shown');
  assert.ok(P.called('sync.handoff.map').some((c) => c.p.machineId === PC && c.p.path === 'C:\\src\\app-fix'));

  // On: the collapsed group "Other terminals on WINDOWS-PC (off)"; a click opens it.
  itemsOf(await P.more(), SHOW)[0].onSelect();
  await settle();
  s = P.sections();
  assert.equal(s.length, 2);
  assert.equal(s[1].rest, true);
  assert.equal(s[1].label, 'Other terminals on WINDOWS-PC (off)');
  assert.equal(s[1].rows.length, 0, 'collapsed by default');
  fire(s[1].box.querySelector('.wbc-term-others-head'), 'click');
  await settle();
  s = P.sections();
  assert.deepEqual(s[1].rows.map(P.label), ['notes']);
  // Its rows are read only, and can be continued (they start in the mapped folder or the home folder).
  await P.click(s[1].rows[0]);
  const v3 = P.shelfView('notes · from WINDOWS-PC');
  assert.ok(v3, 'opened read only');
  assert.ok(actionOf(bannerOf(v3), 'Continue here'));
  assert.equal(actionOf(bannerOf(v3), 'Continue all'), undefined, 'Continue all is for this folder\'s section');
  // Off: the group goes, and so does its open tab.
  itemsOf(await P.more(), SHOW)[0].onSelect();
  await settle();
  assert.equal(P.sections().length, 1);
  assert.equal(v3.closed, 1, 'its view is closed');
  clean();
});

panelTest('handoff panel: a window without a folder lists all of them', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({
    windowId: null, pcOfFolder: null, offlinePc: null, mine: [session('y', 'notes', null)],
    computer: { 'sync.shelf.list': { terms: FOLDER_SHELF } },
  });
  t.after(() => P.view.dispose());
  const s = P.sections();
  assert.equal(s.length, 1);
  assert.equal(s[0].label, 'Terminals on WINDOWS-PC (off)');
  assert.deepEqual(s[0].rows.map(P.label), ['build', 'fix login', 'notes']);
  assert.equal(P.called('sync.handoff.map').length, 0, 'nothing to map');
  assert.equal(itemsOf(await P.more(), SHOW).length, 0, 'no Show Other Terminals item without a folder');
  clean();
});

panelTest('handoff panel: Continue all calls sync.handoff.continue once per terminal, in order, with {timeout: 150000}', async (t) => {
  const clean = noConsoleErrors(t);
  const shelf = [shelfTerm('t1', 'build', { at: at(14, 2) }), shelfTerm('t2', 'tests', { at: at(14, 1) }), shelfTerm('t4', 'server', { at: at(13, 0) })];
  const P = await mountPanel({ mine: [session('a', 'build', WS)], computer: { 'sync.shelf.list': { terms: shelf } } });
  t.after(() => P.view.dispose());
  const s = P.sections();
  assert.deepEqual(s[0].rows.map(P.label), ['build', 'tests', 'server']);
  await P.click(s[0].rows[0]);
  const v = P.shelfView('build · from WINDOWS-PC');
  assert.ok(v, 'a read-only tab "build · from WINDOWS-PC"');
  assert.deepEqual(v.readOnly.note, [`Last output from WINDOWS-PC ${atWhen(at(14, 2))}. Press Enter to continue here.`]);
  assert.deepEqual(v.readOnly.actions.map((a) => a.label), ['Continue here', 'Continue all']);
  actionOf(v.readOnly, 'Continue all').run();
  actionOf(v.readOnly, 'Continue all').run(); // a second press while it runs does nothing
  await settle(80);
  const cont = P.called('sync.handoff.continue');
  assert.deepEqual(cont.map((c) => c.p.id), ['t1', 't2', 't4'], 'once each, in order');
  for (const c of cont) {
    assert.equal(c.o.timeout, 150000);
    assert.equal(c.p.machineId, PC);
    assert.equal(c.p.ws, WS, 'into this folder');
  }
  assert.deepEqual(P.switches, [], 'a window of this computer stays');
  // The continued terminals are remembered (the rows go, the back offer counts them).
  const rec = JSON.parse(sessionStorage.getItem('termpocket.handoff.continued'));
  assert.deepEqual(rec.map((r) => r.term), ['new-t1', 'new-t2', 'new-t4']);
  await sleep(600);
  await settle();
  assert.equal(P.sections().length, 0, 'continued: no shelf rows left');
  clean();
});

panelTest('handoff panel: Enter on a shelf tab continues it; Claude may still be running → Start a copy', async (t) => {
  const clean = noConsoleErrors(t);
  let first = true;
  const P = await mountPanel({
    mine: [session('a', 'build', WS)],
    computer: {
      'sync.shelf.list': { terms: [FOLDER_SHELF[1]] },
      'sync.handoff.map': FOLDER_MAPS,
      'sync.handoff.continue': (p) => {
        if (first) { first = false; throw rpcError('E_MAYBE_RUNNING', { name: 'WINDOWS-PC' }); }
        return { id: 'new-t2', ws: WT_WS, cwd: '/Users/me/app-fix', claude: p.fork ? 'fork' : 'resumed', note: ['NO_CFG'] };
      },
    },
    wbAnswers: { 'git.worktrees': WORKTREES },
  });
  t.after(() => P.view.dispose());
  await P.click(P.sections()[0].rows[0]);
  const v = P.shelfView('fix login · from WINDOWS-PC');
  assert.deepEqual(v.readOnly.note, [
    'Claude conversation from WINDOWS-PC. Press Enter to continue it here. Runs: claudea --resume … --model opus',
    'Not carried: --mcp-config',
    'Claude may ask you to trust this folder the first time.',
  ]);
  // Enter (no modifiers) on the tab's pane, caught before the read-only xterm.
  assert.equal(fire(v.host, 'keydown', { key: 'Enter', shiftKey: true }).prevented(), false, 'Shift+Enter is not Continue');
  const enter = fire(v.host, 'keydown', { key: 'Enter' });
  assert.equal(enter.prevented(), true);
  await settle();
  assert.equal(P.called('sync.handoff.continue').length, 1);
  let b = bannerOf(v);
  assert.equal(b.note, 'Claude may still be running on WINDOWS-PC.');
  assert.deepEqual(b.actions.map((a) => a.label), ['Start a copy', 'Continue anyway']);
  actionOf(b, 'Start a copy').run();
  await settle(60);
  const c = P.called('sync.handoff.continue');
  assert.equal(c.length, 2);
  assert.equal(c[1].p.fork, true, 'Start a copy: --fork-session');
  assert.equal(c[1].p.ws, WS);
  assert.ok(P.notes.some((n) => n.message === 'The Claude settings folder .claude-a is not on this Mac. Using ~/.claude.'), 'the note is told (with the row\'s settings folder)');
  clean();
});

panelTest('handoff panel: rows merged by sessionId, the lease banner, Take back and the hand-over request', async (t) => {
  const clean = noConsoleErrors(t);
  // The PC's window: its Claude terminal "build" was continued on MACBOOK (which is on).
  const local = session('a', 'build', PC_WS, { cwd: 'C:\\src\\app', profile: 'claude', claude: { running: false, sessionId: SID } });
  let leaseState = 'elsewhere';
  let takeBacks = 0;
  let asks = [];     // claudeStatus.asks: this computer's hand-over requests and their answers
  let requests = []; // claudeStatus.requests: the other computers asking this one
  const P = await mountPanel({
    windowId: PC_WS, folders: ['C:\\src\\app'], thisEngine: PC, offlinePc: null, pcOfFolder: null,
    mine: [local],
    computer: {
      'sync.handoff.get': () => ({ peers: [{ machineId: MAC, name: 'MACBOOK', online: true }], claudeLaunch: {}, claude: true, claudeStatus: { state: 'on', asks, requests } }),
      'sync.handoff.handOver': {},
      'sync.links': { links: [{ ws: PC_WS, root: 'C:\\src\\app', tags: ['t1'], peer: { machineId: MAC, ws: MAC_WS } }] },
      'sync.shelf.list': (p) => (p.machineId === MAC ? { terms: [
        shelfTerm('m1', 'fix login', { ws: MAC_WS, cwd: '/Users/me/app', at: at(16, 25), claude: { sessionId: SID, cwd: '/Users/me/app', running: true } }),
        shelfTerm('m2', 'review', { ws: MAC_WS, cwd: '/Users/me/app', at: at(16, 20), claude: { sessionId: SID2, cwd: '/Users/me/app', running: true } }),
      ] } : { terms: [] }),
      'pty.list': [local],
      'sync.handoff.leases': () => ({ terms: [{ id: 'a', sid: SID, state: leaseState, holder: MAC, name: 'MACBOOK', at: at(14, 5) }] }),
      'sync.handoff.takeBack': (p) => {
        takeBacks++;
        if (takeBacks === 1) throw rpcError('E_HOLDER_LIVE', { name: 'MACBOOK', machineId: MAC });
        leaseState = 'mine';
        return { id: p.id, claude: 'resumed' };
      },
    },
  });
  t.after(() => P.view.dispose());
  // Rows merged by sid: the Mac's row of the conversation "build" holds here says so.
  const s = P.sections();
  assert.equal(s.length, 1);
  assert.equal(s[0].label, 'Running on MACBOOK');
  assert.deepEqual(s[0].rows.map(P.label), ['fix login', 'review']);
  assert.equal(P.desc(s[0].rows[0]), ' · Continue in your terminal build');
  assert.equal(P.desc(s[0].rows[1]), ` · last output ${when(at(16, 20))} · Claude`);
  // The local terminal's lease banner.
  const pane = P.views().find((v) => v.id === 'a').host;
  const lease = () => pane.querySelector('.wbc-term-lease');
  const btns = () => lease().querySelectorAll('.btn').map((b) => b.textContent);
  const press = async (text) => { fire(lease().querySelectorAll('.btn').find((b) => b.textContent === text), 'click'); await settle(); };
  assert.ok(lease().textContent.startsWith(`Continued on MACBOOK ${atWhen(at(14, 5))}`), lease().textContent);
  assert.deepEqual(btns(), ['Take back']);
  await press('Take back');
  let tb = P.called('sync.handoff.takeBack');
  assert.equal(tb.length, 1);
  assert.deepEqual(tb[0].p, { id: 'a' });
  assert.equal(tb[0].o.timeout, 150000);
  assert.match(lease().textContent, /MACBOOK is still running this conversation\./);
  assert.deepEqual(btns(), ['Ask MACBOOK to hand it over', 'Start a copy', 'Cancel']);
  await press('Ask MACBOOK to hand it over');
  const ask = P.called('sync.handoff.ask');
  assert.deepEqual(ask.map((c) => c.p), [{ machineId: MAC, sid: SID }]);
  assert.match(lease().textContent, /Waiting for MACBOOK to hand it over…/);
  // Another change, no answer yet (claudeStatus.asks): still waiting, no new Take back.
  asks = [{ sid: SID, machineId: MAC, at: NOW, answer: null }];
  P.emit('sync.handoff.changed', {});
  await sleep(650);
  await settle();
  assert.equal(P.called('sync.handoff.takeBack').length, 1, 'not handed over yet');
  assert.match(lease().textContent, /Waiting for MACBOOK to hand it over…/);
  // MACBOOK handed it over (sync.handoff.changed {sid, handOver: "stopped"}): the Take back goes on by itself.
  P.emit('sync.handoff.changed', { sid: SID.toUpperCase(), handOver: 'stopped', holder: MAC });
  await settle();
  tb = P.called('sync.handoff.takeBack');
  assert.equal(tb.length, 2);
  assert.deepEqual(tb[1].p, { id: 'a' });
  asks = [];
  await sleep(650);
  await settle();
  assert.equal(lease().textContent, '', 'the conversation is back here: no banner');
  // Now the holder: MACBOOK asks for it (claudeStatus.requests → the lease's ask): Hand over / Keep here.
  requests = [{ sid: SID, machineId: MAC, name: 'MACBOOK', at: NOW }];
  P.emit('sync.handoff.changed', {});
  await sleep(650);
  await settle();
  assert.match(lease().textContent, /^MACBOOK asks to continue this conversation\./);
  assert.deepEqual(btns(), ['Hand over', 'Keep here']);
  requests = [];
  await press('Hand over');
  assert.deepEqual(P.called('sync.handoff.handOver').map((c) => c.p), [{ sid: SID, give: true }]);
  await sleep(650);
  await settle();
  assert.equal(lease().textContent, '', 'handed over: the request is gone');
  // The running row of the other conversation offers the hand-over request.
  await P.click(P.sections()[0].rows[1]);
  const v = P.shelfView('review · from MACBOOK');
  assert.deepEqual(bannerOf(v).note, [`Last output from MACBOOK ${atWhen(at(16, 20))}. It still runs on MACBOOK: this is a read-only copy.`]);
  assert.deepEqual(bannerOf(v).actions.map((a) => a.label), ['Ask MACBOOK to hand it over']);
  assert.equal(fire(v.host, 'keydown', { key: 'Enter' }).prevented(), false, 'Enter does not continue a terminal that still runs');
  actionOf(bannerOf(v), 'Ask MACBOOK to hand it over').run();
  await settle();
  assert.deepEqual(P.called('sync.handoff.ask').at(-1).p, { machineId: MAC, sid: SID2 });
  assert.equal(bannerOf(v).note, 'Waiting for MACBOOK to hand it over…');
  // MACBOOK keeps it (claudeStatus.asks answer "keep"): Start a copy.
  asks = [{ sid: SID2, machineId: MAC, at: NOW, answer: 'keep' }];
  P.emit('sync.handoff.changed', {});
  await sleep(650);
  await settle();
  assert.equal(bannerOf(v).note, 'MACBOOK keeps this conversation.');
  assert.deepEqual(bannerOf(v).actions.map((a) => a.label), ['Start a copy']);
  assert.equal(P.called('sync.handoff.continue').length, 0);
  clean();
});

panelTest('handoff panel: Keep both (sync.handoff.leases {keepBoth}): the lease says kept', async (t) => {
  const clean = noConsoleErrors(t);
  const local = session('a', 'build', PC_WS, { cwd: 'C:\\src\\app', profile: 'claude', claude: { running: false, sessionId: SID } });
  let kept = false;
  const P = await mountPanel({
    windowId: PC_WS, folders: ['C:\\src\\app'], thisEngine: PC, offlinePc: null, pcOfFolder: null,
    mine: [local],
    computer: {
      'sync.handoff.get': { peers: [{ machineId: MAC, name: 'MACBOOK', online: true }], claudeLaunch: {} },
      'sync.links': { links: [{ ws: PC_WS, root: 'C:\\src\\app', tags: ['t1'], peer: { machineId: MAC, ws: MAC_WS } }] },
      'pty.list': [local],
      'sync.handoff.leases': (p) => {
        if (p && p.keepBoth === 'a') kept = true;
        return { terms: [{ id: 'a', sid: SID, state: 'held', holder: MAC, name: 'MACBOOK', at: at(14, 5), ...(kept ? { kept: true } : {}) }] };
      },
    },
  });
  t.after(() => P.view.dispose());
  const pane = P.views().find((v) => v.id === 'a').host;
  const lease = () => pane.querySelector('.wbc-term-lease');
  const btns = () => lease().querySelectorAll('.btn').map((b) => b.textContent);
  assert.match(lease().textContent, /Claude here was stopped mid-step\./);
  assert.deepEqual(btns(), ['Take back', 'Keep both']);
  fire(lease().querySelectorAll('.btn').find((b) => b.textContent === 'Keep both'), 'click');
  await settle();
  assert.deepEqual(P.called('sync.handoff.leases').filter((c) => c.p && c.p.keepBoth).map((c) => c.p), [{ keepBoth: 'a' }]);
  assert.match(lease().textContent, /^This copy's conversation stays on this computer only\./);
  assert.deepEqual(btns(), []);
  assert.equal(kept, true);
  clean();
});

panelTest('handoff panel: Continue of a conversation changed on both computers (E_TX_DIVERGED); the services\' notes', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({
    mine: [session('a', 'build', WS)],
    computer: {
      'sync.shelf.list': { terms: [FOLDER_SHELF[1]] },
      'sync.handoff.map': FOLDER_MAPS,
      'sync.handoff.continue': (p) => {
        if (!p.fork && !p.keepLocal) throw rpcError('E_TX_DIVERGED', { saved: at(16, 1), name: 'WINDOWS-PC', machineId: PC });
        return { id: 'new-t2', ws: WS, cwd: '/Users/me/app', claude: 'resumed', notes: [{ code: 'TAIL_SAVED', text: 'The last 4 lines here never reached your server. They are saved as a copy.' }], note: 'NO_COPY' };
      },
    },
    wbAnswers: { 'git.worktrees': WORKTREES },
  });
  t.after(() => P.view.dispose());
  await P.click(P.sections()[0].rows[0]);
  const v = P.shelfView('fix login · from WINDOWS-PC');
  fire(v.host, 'keydown', { key: 'Enter' });
  await settle();
  const b = bannerOf(v);
  assert.equal(b.note, 'This conversation changed on both computers.');
  assert.deepEqual(b.actions.map((a) => a.label), ["Continue WINDOWS-PC's version as a new conversation", "Keep this computer's version"]);
  actionOf(b, "Keep this computer's version").run();
  await settle(60);
  const c = P.called('sync.handoff.continue');
  assert.equal(c.length, 2);
  assert.equal(c[1].p.keepLocal, true);
  assert.equal(c[1].p.fork, undefined);
  assert.ok(P.notes.some((n) => n.message === 'The last 4 lines here never reached your server. They are saved as a copy.'), 'the services\' note is told');
  assert.ok(!P.notes.some((n) => /no copy of this folder/.test(n.message)), 'notes win over the older note');
  clean();
});

panelTest('handoff panel: a Continue that ran out of time (E_TIMEOUT) looks for its terminal before it offers Continue here', async (t) => {
  const clean = noConsoleErrors(t);
  let started = false; // the services went on after the door gave up: the terminal came later
  const late = session('n2', 'fix login', WT_WS, { profile: 'claude', claude: { running: true, sessionId: SID } });
  const P = await mountPanel({
    mine: [session('a', 'build', WS)],
    computer: {
      'sync.shelf.list': { terms: [FOLDER_SHELF[0], FOLDER_SHELF[1]] },
      'sync.handoff.map': FOLDER_MAPS,
      'pty.list': () => [session('a', 'build', WS), ...(started ? [late] : [])],
      'sync.handoff.continue': (p) => {
        if (p.id === 't2') started = true;
        throw rpcError('E_TIMEOUT');
      },
    },
    wbAnswers: { 'git.worktrees': WORKTREES },
  });
  t.after(() => P.view.dispose());
  assert.deepEqual(P.sections()[0].rows.map(P.label), ['build', 'fix login']);
  const failed = (v) => v.banners.some((b) => !!b && typeof b.note === 'string' && b.note.startsWith('Could not continue'));
  // The Claude row: the terminal of its conversation is here after all, so it was continued.
  await P.click(P.sections()[0].rows[1]);
  const v = P.shelfView('fix login · from WINDOWS-PC');
  fire(v.host, 'keydown', { key: 'Enter' });
  await settle(60);
  // The same call once more (retry: it waits for the first one and gets its answer), then the terminals.
  const calls = P.called('sync.handoff.continue');
  assert.deepEqual(calls.map((c) => c.p.retry === true), [false, true]);
  assert.equal(calls[1].p.id, 't2');
  assert.equal(failed(v), false, 'no failure banner, no retry');
  const rec = JSON.parse(sessionStorage.getItem('termpocket.handoff.continued'));
  assert.deepEqual(rec.map((r) => r.term), ['n2']);
  // The shell row: a title is no proof (a terminal with the same name may be another one): Continue here.
  await P.click(P.sections()[0].rows[0]);
  const w = P.shelfView('build · from WINDOWS-PC');
  fire(w.host, 'keydown', { key: 'Enter' });
  await settle(60);
  assert.equal(P.called('sync.handoff.continue').length, 4);
  const b = bannerOf(w);
  assert.match(b.note, /^Could not continue build/);
  assert.deepEqual(b.actions.map((a) => a.label), ['Continue here']);
  clean();
});

panelTest('handoff panel: a Take back that ran out of time (E_TIMEOUT) but brought the conversation back says no error', async (t) => {
  const clean = noConsoleErrors(t);
  const local = session('a', 'build', PC_WS, { cwd: 'C:\\src\\app', profile: 'claude', claude: { running: false, sessionId: SID } });
  let leaseState = 'elsewhere';
  let back = true; // the services went on after the door gave up
  const P = await mountPanel({
    windowId: PC_WS, folders: ['C:\\src\\app'], thisEngine: PC, offlinePc: null, pcOfFolder: null,
    mine: [local],
    computer: {
      'sync.handoff.get': { peers: [{ machineId: MAC, name: 'MACBOOK', online: true }], claudeLaunch: {} },
      'sync.links': { links: [{ ws: PC_WS, root: 'C:\\src\\app', tags: ['t1'], peer: { machineId: MAC, ws: MAC_WS } }] },
      'pty.list': [local],
      'sync.handoff.leases': () => ({ terms: [{ id: 'a', sid: SID, state: leaseState, holder: MAC, name: 'MACBOOK', at: at(14, 5) }] }),
      'sync.handoff.takeBack': () => {
        if (back) leaseState = 'mine';
        throw rpcError('E_TIMEOUT');
      },
    },
  });
  t.after(() => P.view.dispose());
  const pane = P.views().find((v) => v.id === 'a').host;
  const lease = () => pane.querySelector('.wbc-term-lease');
  const btns = () => lease().querySelectorAll('.btn').map((x) => x.textContent);
  const press = async (text) => { fire(lease().querySelectorAll('.btn').find((x) => x.textContent === text), 'click'); await settle(); };
  const errors = () => P.notes.filter((n) => n.severity === 'error').map((n) => n.message);
  assert.deepEqual(btns(), ['Take back']);
  await press('Take back');
  // The same call once more (retry: it waits for the first one and gets its answer), then the lease.
  const calls = P.called('sync.handoff.takeBack');
  assert.deepEqual(calls.map((c) => c.p.retry === true), [false, true]);
  assert.deepEqual(errors(), [], 'its lease is this computer\'s: no error');
  assert.equal(lease().textContent, '', 'back here: no banner');
  // Not back yet (the services still work on it): the error, as before.
  back = false;
  leaseState = 'elsewhere';
  P.emit('sync.handoff.changed', {});
  await sleep(650);
  await settle();
  assert.deepEqual(btns(), ['Take back']);
  await press('Take back');
  assert.equal(P.called('sync.handoff.takeBack').length, 4);
  assert.equal(errors().length, 1);
  assert.match(errors()[0], /^Could not take back build/);
  clean();
});

panelTest('handoff panel: the feature "handoff" appearing later (features.changed) turns the handoff panel on', async (t) => {
  const clean = noConsoleErrors(t);
  const features = ['pty2'];
  const P = await mountPanel({
    features,
    mine: [session('a', 'build', WS)],
    computer: { 'sync.shelf.list': { terms: FOLDER_SHELF }, 'sync.handoff.map': FOLDER_MAPS },
    wbAnswers: { 'git.worktrees': WORKTREES },
  });
  t.after(() => P.view.dispose());
  assert.equal(P.sections().length, 0, 'no handoff yet: the 2.3 rows');
  assert.equal(P.listeners('features.changed'), 1);
  assert.equal(P.called('sync.handoff.leases').length, 0);
  features.push('handoff');
  P.emit('features.changed', { features: [...features] });
  await sleep(600);
  await settle();
  assert.ok(P.sections().length >= 1, 'the handoff sections');
  assert.ok(P.called('sync.handoff.leases').length >= 1, 'the leases are read');
  assert.equal(P.listeners('features.changed'), 0, 'the watch goes once handoff is on');
  clean();
});

panelTest('handoff panel: the website shows no Continue (the 2.3 read-only rows of this folder only)', async (t) => {
  const clean = noConsoleErrors(t);
  const P = await mountPanel({
    desktop: false,
    mine: [session('a', 'build', WS)],
    offlinePc: { engineId: PC, name: 'WINDOWS-PC', ws: PC_WS },
    computer: { 'sync.shelf.list': { terms: FOLDER_SHELF } },
  });
  t.after(() => P.view.dispose());
  assert.equal(P.sections().length, 0, 'no handoff sections');
  const box = P.legacyShelf();
  assert.equal(box.hidden, false);
  assert.equal(box.querySelector('.wbc-label').textContent, 'Terminals on WINDOWS-PC');
  const r = P.rows(box);
  assert.deepEqual(r.map(P.label), ['build'], 'the 2.3 folder filter');
  await P.click(r[0]);
  const v = P.views().find((x) => x.readOnly);
  assert.equal(v.title, 'build');
  assert.equal(v.readOnly.note, shelfBannerText('WINDOWS-PC', at(14, 2)));
  assert.match(v.readOnly.note, /WINDOWS-PC is offline: this is a read-only copy\.$/);
  assert.equal(v.readOnly.actions, undefined, 'no Continue');
  assert.equal(fire(v.host, 'keydown', { key: 'Enter' }).prevented(), false);
  await settle();
  assert.deepEqual(P.calls.filter((c) => c.m.startsWith('sync.handoff.')), [], 'no sync.handoff.* call at all');
  clean();
});
