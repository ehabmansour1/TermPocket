// Work continues when the PC is off — the website (step 2 helpers of web/js/wb/alwayson.js), run in
// Node: the copy of a folder from two computers' cached sync.links (Windows PC ↔ POSIX Mac, nested
// repositories, case on Windows, names that have no place on Windows), the way back, the shape of the
// cache, the switch record read on boot and the folders tried then, the offline offer and the move by
// itself (30 s as seen by the page, typing, once per outage, the setting), the back offer and the
// texts. No DOM, no engine, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import {
  OFFLINE_MOVE_MS, TYPING_GUARD_MS, BOOT_NOTE_MS, SWITCH_MAX_AGE_MS, webFolderKey, webLinksKey, WEB_MOVE_KEY,
  SWITCH_KEY, WEB_FROM_KEY, WEB_OPEN_KEY, WEB_MOVED_KEY, PAIR_LINK_TEXT,
  slimLinks, samePath, findCopy, readSwitch, bootTargets, offlineAction, backOffer,
  offerText, onCopyText, backOnText, notFoundText, openOnText, ASK_FIRST_TEXT, moveOnText, updatedAgo, webPairHint,
  moveKey, backText,
  SRV_KEY, SRV_OFFER_KEY, SRV_HINT_KEY, SRV_FLAG_KEY, SRV_OPEN_TEXT, SRV_PICK_TEXT, SRV_EMPTY_TEXT, SRV_TOOBIG_TEXT,
  SRV_TOOMANY_TEXT, SRV_SCM_TEXT, SRV_PHONE_TEXT, SRV_TERM_NOTE, SRV_OLD_TEXT, SRV_STATUS_SUFFIX,
  srvOfferText, srvSetupNote, srvPickDetail, srvBackText, srvLeftText, srvKeptBothText, srvFlagText, srvStatusText,
} from '../../web/js/wb/alwayson.js';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

const PC = '01PCENGINE0000000000000000';
const MAC = '01MACENGINE000000000000000';
const OTHER = '01OTHER0000000000000000000';
const PC_WS = '0123456789abcdef';
const PC_WS2 = '1111111111111111';
const MAC_WS = 'fedcba9876543210';
const MAC_WS2 = 'aaaaaaaaaaaaaaaa';
const PC_TOP = 'C:\\src\\my-repo';
const MAC_TOP = '/Users/me/TermPocket Projects/WINDOWS-PC/my-repo';

const peer = (machineId, ws) => ({ machineId, name: machineId === PC ? 'WINDOWS-PC' : 'MACBOOK', ws });
// The PC's link of my-repo (its copy is on the Mac) and the Mac's link of that copy (peer = the PC).
const pcLink = (over = {}) => ({ ws: PC_WS, root: PC_TOP, tags: ['t1', 't2'], peer: peer(MAC, MAC_WS), on: true, state: 'idle', ...over });
const macLink = (over = {}) => ({ ws: MAC_WS, root: MAC_TOP, tags: ['t2', 't3'], peer: peer(PC, PC_WS), on: true, state: 'idle', ...over });

test('alwayson web: the copy of a PC folder on the Mac, from both computers\' links', () => {
  const both = { fromId: PC, toId: MAC, fromLinks: [pcLink({ lastUp: 100 })], toLinks: [macLink({ lastGet: 250 })] };
  assert.deepEqual(findCopy({ ...both, path: PC_TOP, ws: PC_WS }), { path: MAC_TOP, top: MAC_TOP, ws: MAC_WS, at: 250 });
  // a folder inside the repository; the sync.links answer as it comes ({links})
  assert.equal(findCopy({ ...both, fromLinks: { links: both.fromLinks }, path: 'C:\\src\\my-repo\\web\\src' }).path, `${MAC_TOP}/web/src`);
  // Windows paths compare without case (workspace roots are lowercased on Windows), separators do not matter
  assert.equal(findCopy({ ...both, path: 'c:\\SRC\\My-Repo\\Web' }).path, `${MAC_TOP}/Web`);
  assert.equal(findCopy({ ...both, path: 'C:/src/my-repo/web/' }).path, `${MAC_TOP}/web`);
  // not inside a repository of the PC, no link towards that computer, the same computer, nothing given
  assert.equal(findCopy({ ...both, path: 'C:\\src\\my-repo-2' }), null);
  assert.equal(findCopy({ ...both, toId: OTHER, path: PC_TOP }), null);
  assert.equal(findCopy({ ...both, toId: PC, path: PC_TOP }), null);
  assert.equal(findCopy({ ...both, fromId: null, path: PC_TOP }), null);
  assert.equal(findCopy({ ...both, path: 'relative\\x' }), null);
  assert.equal(findCopy({}), null);
});

test('alwayson web: nested repositories — the deepest top that holds the folder', () => {
  const subPc = pcLink({ root: 'C:\\src\\my-repo\\sub', tags: ['s1'], peer: peer(MAC, MAC_WS2) });
  const subMac = macLink({ ws: MAC_WS2, root: '/Users/me/TP/sub', tags: ['s1'] });
  const links = { fromId: PC, toId: MAC, fromLinks: [pcLink(), subPc], toLinks: [macLink(), subMac] };
  assert.deepEqual(findCopy({ ...links, path: 'C:\\src\\my-repo\\sub\\lib' }), { path: '/Users/me/TP/sub/lib', top: '/Users/me/TP/sub', ws: MAC_WS2, at: null });
  assert.equal(findCopy({ ...links, path: 'C:\\src\\my-repo\\web' }).ws, MAC_WS);
  // two repositories in one folder (the same ws on both sides): told apart by their tags
  const a = pcLink();
  const b = pcLink({ root: 'C:\\src\\my-repo\\sub', tags: ['s1'] });
  const ma = macLink();
  const mb = macLink({ root: `${MAC_TOP}/sub`, tags: ['s1'] });
  assert.equal(findCopy({ fromId: PC, toId: MAC, fromLinks: [a, b], toLinks: [mb, ma], path: 'C:\\src\\my-repo\\sub\\x' }).path, `${MAC_TOP}/sub/x`);
  assert.equal(findCopy({ fromId: PC, toId: MAC, fromLinks: [a, b], toLinks: [mb, ma], path: 'C:\\src\\my-repo\\x' }).path, `${MAC_TOP}/x`);
  // a PC folder that holds repositories (C:\src): the outermost one's copy, its top
  assert.deepEqual(findCopy({ ...links, path: 'C:\\src', ws: PC_WS }), { path: null, top: MAC_TOP, ws: MAC_WS, at: null });
});

test('alwayson web: with one computer\'s links only', () => {
  // the PC's links only (the website was never on the Mac): the copy's folder id, not its path
  assert.deepEqual(findCopy({ fromId: PC, toId: MAC, fromLinks: [pcLink({ lastUp: 70 })], toLinks: null, path: 'C:\\src\\my-repo\\web' }),
    { path: null, top: null, ws: MAC_WS, at: 70 });
  // a PC link without peer.ws and no Mac links: nothing known
  assert.equal(findCopy({ fromId: PC, toId: MAC, fromLinks: [pcLink({ peer: { machineId: MAC, name: 'MACBOOK' } })], path: PC_TOP }), null);
  // the Mac's links only (the PC's were never read): the copy of the PC folder `ws`, its outermost top
  const sub = macLink({ ws: MAC_WS2, root: `${MAC_TOP}/sub`, tags: ['s1'] });
  assert.deepEqual(findCopy({ fromId: PC, toId: MAC, fromLinks: null, toLinks: [sub, macLink()], path: 'C:\\src\\my-repo\\web', ws: PC_WS }),
    { path: null, top: MAC_TOP, ws: MAC_WS, at: null });
  assert.equal(findCopy({ fromId: PC, toId: MAC, toLinks: [macLink()], path: PC_TOP }), null, 'no folder id: nothing to match');
  assert.equal(findCopy({ fromId: PC, toId: MAC, toLinks: [macLink()], ws: PC_WS2 }), null, 'another folder');
});

test('alwayson web: the way back (Mac copy → PC folder), and names that have no place on Windows', () => {
  const back = { fromId: MAC, toId: PC, fromLinks: [macLink()], toLinks: [pcLink()] };
  assert.equal(findCopy({ ...back, path: `${MAC_TOP}/web/src` }).path, 'C:\\src\\my-repo\\web\\src');
  assert.deepEqual(findCopy({ ...back, path: MAC_TOP, ws: MAC_WS }), { path: PC_TOP, top: PC_TOP, ws: PC_WS, at: null });
  assert.equal(findCopy({ ...back, path: '/Users/me/termpocket projects/WINDOWS-PC/my-repo' }), null, 'POSIX compares with case');
  // a Mac folder name with "\" or ":" has no place on Windows: refused, the copy (its top) is still known
  for (const name of ['a\\b', 'a:b', '..\\x']) {
    const r = findCopy({ ...back, path: `${MAC_TOP}/${name}` });
    assert.equal(r.path, null, name);
    assert.equal(r.top, PC_TOP, name);
    assert.equal(r.ws, PC_WS, name);
  }
  // Mac to Mac keeps such names
  const mac2 = '01MACTWO000000000000000000';
  const theirs = { ws: 'bbbbbbbbbbbbbbbb', root: '/Users/you/copy', tags: ['t2'], peer: { machineId: MAC, ws: MAC_WS } };
  assert.equal(findCopy({ fromId: MAC, toId: mac2, fromLinks: [macLink({ peer: peer(mac2, 'bbbbbbbbbbbbbbbb') })], toLinks: [theirs], path: `${MAC_TOP}/a\\b` }).path, '/Users/you/copy/a\\b');
});

test('alwayson web: the links cache keeps only what the copy needs', () => {
  const full = { ...macLink({ lastGet: 5, lastUp: 9 }), detail: 'pushed 3 files', conflicts: ['a'], held: ['b'], branch: 'main', since: 1 };
  assert.deepEqual(slimLinks({ links: [full, { ws: 'x' }, null, macLink({ peer: null }), macLink({ ws: '' })] }), [
    { ws: MAC_WS, root: MAC_TOP, tags: ['t2', 't3'], peer: { machineId: PC, name: 'WINDOWS-PC', ws: PC_WS }, lastGet: 5, lastUp: 9 },
  ]);
  assert.deepEqual(slimLinks(null), []);
  assert.equal(slimLinks(Array.from({ length: 200 }, () => macLink())).length, 128);
  assert.deepEqual(slimLinks([macLink({ peer: { machineId: PC } })])[0].peer, { machineId: PC, name: '' });
  assert.ok(samePath('C:\\src\\App\\', 'c:/src/app'));
  assert.ok(samePath('/a/b/', '/a//b'));
  assert.ok(!samePath('/a/B', '/a/b'), 'POSIX with case');
  assert.ok(!samePath('/a/b', '/a/b/c'));
  assert.ok(!samePath('C:\\a', '/a'));
  assert.ok(!samePath('', ''));
  // the keys (ui.js store adds "termpocket.")
  assert.equal(webFolderKey(PC), `code.folder.${PC}`);
  assert.equal(webLinksKey(MAC), `links.${MAC}`);
  assert.equal(WEB_MOVE_KEY, 'alwayson.move');
  assert.notEqual(WEB_MOVE_KEY, moveKey(''), 'not the desktop\'s per-PC key');
  assert.deepEqual([SWITCH_KEY, WEB_FROM_KEY, WEB_OPEN_KEY, WEB_MOVED_KEY],
    ['termpocket.switch', 'termpocket.alwayson.from', 'termpocket.alwayson.open', 'termpocket.alwayson.moved']);
});

test('alwayson web: the switch record is read once on boot', () => {
  const now = 1_000_000_000_000;
  const rec = { to: MAC, from: PC, path: MAC_TOP, reason: 'offline', at: now - 4000 };
  assert.deepEqual(readSwitch(JSON.stringify(rec), { current: MAC, now }), { reason: 'offline', from: PC, path: MAC_TOP, at: now - 4000 });
  assert.equal(readSwitch(rec, { current: MAC, now }).reason, 'offline');
  assert.equal(readSwitch({ ...rec, to: OTHER }, { current: MAC, now }), null, 'for another computer');
  assert.equal(readSwitch({ ...rec, at: now - SWITCH_MAX_AGE_MS - 1 }, { current: MAC, now }), null, 'too old');
  assert.equal(readSwitch({ ...rec, at: now + SWITCH_MAX_AGE_MS + 1 }, { current: MAC, now }), null, 'from the future');
  assert.equal(readSwitch({ ...rec, reason: 'other' }, { current: MAC, now }), null);
  assert.equal(readSwitch('not json', { current: MAC, now }), null);
  assert.equal(readSwitch('[]', { current: MAC, now }), null);
  assert.equal(readSwitch(null, { current: MAC, now }), null);
  assert.deepEqual(readSwitch({ reason: 'back', from: MAC }, { current: MAC, now }), { reason: 'back', from: null, path: null, at: null }, 'from itself: no from');
  assert.equal(readSwitch({ reason: 'user', to: MAC }, { current: MAC, now }).reason, 'user');
});

test('alwayson web: the folders tried on boot after a switch', () => {
  const rec = { reason: 'offline', from: PC, path: 'C:\\src\\my-repo\\web', at: 1 };
  const links = { fromLinks: [pcLink()], hereLinks: [macLink()] };
  const mapped = [{ path: `${MAC_TOP}/web` }, { ws: MAC_WS }, { path: MAC_TOP }];
  // the Code tab's own note first (its path, then its folder id), then the mapped path; never the PC's path as it is
  assert.deepEqual(bootTargets({ rec, note: { to: MAC, path: `${MAC_TOP}/web`, ws: MAC_WS }, current: MAC, ...links }), mapped);
  // a note for another computer is ignored; the offline bar's switch (the PC's own path) is mapped here
  assert.deepEqual(bootTargets({ rec, note: { to: OTHER, path: '/x' }, current: MAC, ...links }), mapped);
  // no path in the switch: the PC's remembered folder (its folder id finds the copy without the PC's links)
  assert.deepEqual(bootTargets({ rec: { ...rec, path: null }, current: MAC, fromFolder: { path: PC_TOP, ws: PC_WS }, fromLinks: null, hereLinks: [macLink()] }),
    [{ ws: MAC_WS }, { path: MAC_TOP }]);
  // the way back: the note, then the path as it is (already a PC path)
  assert.deepEqual(bootTargets({ rec: { reason: 'back', from: MAC, path: PC_TOP }, note: { to: PC, path: PC_TOP, ws: PC_WS }, current: PC, fromLinks: [macLink()], hereLinks: [pcLink()] }),
    [{ path: PC_TOP }, { ws: PC_WS }]);
  // … and without a path: the Mac folder mapped back through the links
  assert.deepEqual(bootTargets({ rec: { reason: 'back', from: MAC, path: null }, current: PC, fromFolder: { path: `${MAC_TOP}/web`, ws: MAC_WS }, fromLinks: [macLink()], hereLinks: [pcLink()] }),
    [{ path: 'C:\\src\\my-repo\\web' }, { ws: PC_WS }, { path: PC_TOP }]);
  // no copy known: nothing (a folder with the PC's path here is not its copy); from an unknown computer: the path as it is
  assert.deepEqual(bootTargets({ rec, current: MAC, fromLinks: null, hereLinks: [] }), []);
  assert.deepEqual(bootTargets({ rec: { reason: 'offline', from: null, path: MAC_TOP }, current: MAC }), [{ path: MAC_TOP }]);
  // a switch by the user (or none): nothing to open; bad values are left out
  assert.deepEqual(bootTargets({ rec: { reason: 'user', from: PC, path: PC_TOP }, current: MAC, ...links }), []);
  assert.deepEqual(bootTargets({ rec: null }), []);
  assert.deepEqual(bootTargets({ rec: { reason: 'offline', from: null, path: 'relative/x' }, note: { to: MAC, path: 'x', ws: 'nothex' }, current: MAC }), []);
});

test('alwayson web: the offline offer and the move by itself', () => {
  const now = 1_000_000_000_000;
  const copy = { path: MAC_TOP, top: MAC_TOP, ws: MAC_WS, at: now - 180000 };
  const base = { offline: true, seenAt: now - OFFLINE_MOVE_MS, now, shown: true, copy, auto: true, typedAt: 0, moved: false, busy: false };
  assert.deepEqual(offlineAction({ ...base, offline: false }), { bar: 'none', move: false, wait: null });
  assert.deepEqual(offlineAction({ ...base, copy: null }), { bar: 'offline', move: false, wait: null }, 'no copy on a computer that is online');
  assert.deepEqual(offlineAction(base), { bar: 'offer', move: true, wait: 0 }, '30 s as seen by this page');
  assert.deepEqual(offlineAction({ ...base, seenAt: now - 10000 }), { bar: 'offer', move: false, wait: 20000 });
  assert.deepEqual(offlineAction({ ...base, seenAt: 0 }), { bar: 'offer', move: false, wait: OFFLINE_MOVE_MS }, 'just seen: the full wait');
  assert.deepEqual(offlineAction({ ...base, seenAt: now + 60000 }), { bar: 'offer', move: false, wait: OFFLINE_MOVE_MS }, 'a time in the future counts as now');
  // typed in the last 3 s: it waits
  assert.deepEqual(offlineAction({ ...base, typedAt: now - 1000 }), { bar: 'offer', move: false, wait: TYPING_GUARD_MS - 1000 });
  assert.equal(offlineAction({ ...base, typedAt: now - TYPING_GUARD_MS }).move, true);
  assert.equal(offlineAction({ ...base, typedAt: now + 5000 }).wait, TYPING_GUARD_MS, 'a typing time in the future counts as now');
  // once per outage, the setting off, the Code tab not shown, unsaved edits: the offer only
  for (const over of [{ moved: true }, { auto: false }, { shown: false }, { busy: true }]) {
    assert.deepEqual(offlineAction({ ...base, ...over }), { bar: 'offer', move: false, wait: null }, JSON.stringify(over));
  }
  assert.deepEqual(offlineAction({}), { bar: 'none', move: false, wait: null });
});

test('alwayson web: the way back is offered once the PC is online again (never by itself)', () => {
  assert.equal(backOffer(PC, MAC, { online: true, lastSeen: 1 }), true);
  assert.equal(backOffer(PC, MAC, { online: false }), false);
  assert.equal(backOffer(PC, MAC, null), false, 'not checked yet (or no relay)');
  assert.equal(backOffer(PC, PC, { online: true }), false, 'already on it');
  assert.equal(backOffer(null, MAC, { online: true }), false, 'not here because of an outage');
});

test('alwayson web: texts', () => {
  const now = new Date(2026, 11, 25, 16, 30).getTime();
  assert.equal(updatedAgo(now - 20000, now), 'just now');
  assert.equal(updatedAgo(now - 3 * 60000, now), '3 min ago');
  assert.equal(updatedAgo(now - 2 * 3600000 - 5, now), '2 h ago');
  assert.equal(updatedAgo(new Date(2026, 11, 25, 2, 5).getTime(), now), 'at 02:05');
  assert.equal(updatedAgo(new Date(2026, 11, 24, 9, 5).getTime(), now), 'yesterday 09:05');
  assert.equal(updatedAgo(now + 60000, now), 'just now', 'another clock');
  assert.equal(updatedAgo(0, now), '');
  assert.equal(offerText('WINDOWS-PC', 'MACBOOK', '3 min ago'), 'WINDOWS-PC is offline. Open the copy on MACBOOK (updated 3 min ago).');
  assert.equal(offerText('', '', ''), 'The PC is offline. Open the copy on the other computer.');
  assert.equal(onCopyText('MACBOOK', 'WINDOWS-PC'), 'You are on the copy on MACBOOK. WINDOWS-PC is offline.');
  assert.equal(backOnText('WINDOWS-PC'), 'Back on WINDOWS-PC.');
  assert.equal(backText('WINDOWS-PC'), 'WINDOWS-PC is back.');
  assert.equal(openOnText('WINDOWS-PC'), 'Open on WINDOWS-PC');
  assert.equal(notFoundText('MACBOOK'), 'The folder was not found on MACBOOK.');
  assert.equal(ASK_FIRST_TEXT, 'The Code tab will ask first next time.');
  assert.equal(moveOnText('WINDOWS-PC'), 'The Code tab will move by itself when WINDOWS-PC goes offline.');
  assert.equal(webPairHint('This Mac'), 'To use this Mac from the website, pair your browser with it: Devices › Pair a device…, then on the website Computers › Add a computer…');
  assert.ok(webPairHint('This PC').includes(PAIR_LINK_TEXT));
  assert.equal(BOOT_NOTE_MS, 6000);
});

test('alwayson web: the Code tab uses app.machines and the step-2 names; no key, code or secret', () => {
  const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');
  const code = read('web/js/code.js');
  for (const s of ["'sync.links'", 'app.codeFolder = ', 'app.machines', '.switchTo(', "reason: 'offline'", "reason: 'back'",
    'SWITCH_KEY', 'WEB_FROM_KEY', 'WEB_MOVED_KEY', "from './wb/alwayson.js'"]) assert.ok(code.includes(s), `code.js: ${s}`);
  assert.ok(!/syncKey|sync\.code|\/sync\/v1|syncnet\./.test(code), 'code.js never handles a sync key, a sync code or a /sync/v1 secret');
  const pcs = read('web/js/wb/pcs.js');
  assert.ok(pcs.includes('webPairHint(') && pcs.includes('bridge.pairDevice()'), 'pcs.js: the Mac hint links to Pair a device');
  assert.ok(read('web/sw.js').includes("'js/wb/alwayson.js'"), 'sw.js CORE has alwayson.js (no new module)');
});

test('alwayson web: the server copy texts (step 3)', () => {
  assert.deepEqual([SRV_KEY, SRV_OFFER_KEY, SRV_HINT_KEY, SRV_FLAG_KEY], ['termpocket.srv', 'termpocket.vault.offer', 'termpocket.vault.hint', 'termpocket.vault']);
  assert.equal(srvOfferText(['WINDOWS-PC', 'MACBOOK']), 'WINDOWS-PC and MACBOOK are offline. You can edit the server copy of your files.');
  assert.equal(srvOfferText(['WINDOWS-PC']), 'WINDOWS-PC is offline. You can edit the server copy of your files.');
  assert.equal(srvOfferText(['WINDOWS-PC', 'MACBOOK', 'LINUX-BOX']), 'Your computers are offline. You can edit the server copy of your files.');
  assert.equal(SRV_OPEN_TEXT, 'Open the server copy');
  assert.equal(srvSetupNote(), 'To edit while your computers are off, set up this browser while your PC or Mac is on.');
  assert.equal(SRV_PICK_TEXT, 'Choose a project to open from the server copy');
  const now = new Date(2026, 11, 25, 12, 0).getTime();
  assert.equal(srvPickDetail(now - 5 * 60000, 'WINDOWS-PC', now), 'updated 5 min ago on WINDOWS-PC');
  assert.equal(SRV_EMPTY_TEXT, 'There is no server copy yet. Your computers make one while they are on.');
  const info = { project: 'my-app', at: now - 5 * 60000, pc: 'WINDOWS-PC' };
  assert.deepEqual(srvStatusText({ state: 'idle' }, info, now), {
    text: '$(cloud) Server copy',
    tooltip: 'The server copy of my-app, updated 5 min ago on WINDOWS-PC. No terminals, Git or Claude here: they come back when a computer is on.',
  });
  assert.equal(srvStatusText({ state: 'uploading', local: 1 }, info, now).text, '$(sync~spin) Saving to the server copy\u2026');
  assert.equal(srvStatusText({ state: 'waiting', waitFor: ['WINDOWS-PC', 'MACBOOK'] }, info, now).text, '$(cloud-upload) Saved to the server copy \u00b7 waiting for WINDOWS-PC or MACBOOK');
  assert.equal(srvStatusText({ state: 'applied', by: 'WINDOWS-PC' }, info, now).text, '$(check) Saved to the server copy \u00b7 on WINDOWS-PC');
  assert.equal(srvStatusText({ state: 'local', local: 2 }, info, now).text, '$(cloud-offline) 2 changes not sent yet');
  assert.equal(srvStatusText({ state: 'full', local: 2 }, info, now).text, '$(warning) The server has no room \u00b7 2 changes kept in this browser');
  assert.ok(srvStatusText({ state: 'idle' }, { ...info, old: true }, now).tooltip.endsWith(` ${SRV_OLD_TEXT}`));
  assert.equal(SRV_OLD_TEXT, 'Your server sent an older copy than expected.');
  assert.ok(srvStatusText({ state: 'waiting', waitFor: ['WINDOWS-PC'], needs: ['MACBOOK'] }, info, now).tooltip.endsWith(' MACBOOK needs TermPocket 2.3 to take your changes.'));
  assert.equal(srvKeptBothText('src/a.js', 'WINDOWS-PC', 'src/a (website 2026-12-25 1200).js'), "'a.js' was also changed on WINDOWS-PC. Both versions are kept there: yours is in 'a (website 2026-12-25 1200).js'.");
  const why = { binary: 'binary', large: 'over 1 MB', secret: 'a secret file like .env', lfs: 'Git LFS', link: 'a symbolic link', module: 'a submodule', name: 'its name is not allowed here', quota: 'your server has no room' };
  for (const [flag, w] of Object.entries(why)) assert.equal(srvFlagText(flag), `This file is not in the server copy (${w}). Open it when a computer is on.`);
  assert.equal(SRV_TOOBIG_TEXT, "Files over 1 MB can't be saved in the server copy.");
  assert.equal(SRV_TOOMANY_TEXT, 'Too many unsent changes in this project. Wait until a computer has applied them.');
  assert.equal(srvBackText('WINDOWS-PC'), 'WINDOWS-PC is on again.');
  assert.equal(srvBackText('WINDOWS-PC', 3), 'WINDOWS-PC is on again. It is applying your 3 changes.');
  assert.equal(srvBackText('WINDOWS-PC', 1), 'WINDOWS-PC is on again. It is applying your change.');
  assert.equal(srvLeftText('WINDOWS-PC'), 'Your changes from the server copy are on WINDOWS-PC now.');
  assert.equal(SRV_SCM_TEXT, 'Server copy: read-only. Commit and push on a computer.');
  assert.equal(SRV_PHONE_TEXT, 'The server copy opens on a larger screen for now. Use a tablet or computer browser.');
  assert.equal(SRV_TERM_NOTE, 'Terminals run on your computers. This is the last output they saved.');
  assert.equal(SRV_STATUS_SUFFIX, ' You are on the server copy.');
});

test('alwayson web: the Code tab and app.js reach the server copy only through app.srvCopy; no key or code', () => {
  const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');
  const code = read('web/js/code.js');
  for (const s of ["'termpocket.srv.open'", "'Open the Server Copy of a Project\u2026'", "'termpocket.srv.leave'", "'Leave the Server Copy'",
    "import('./wb/source-server.js')", "import('./wb/srvterm.js')", 'app.srvCopy()', "wbKind = 'server'", 'flush(tag, { timeoutMs: 5000 })', 'SRV_KEY']) {
    assert.ok(code.includes(s), `code.js: ${s}`);
  }
  assert.ok(!/syncKey|sync\.code|\/sync\/v1|syncnet\./.test(code), 'code.js never handles a sync key, a sync code or a /sync/v1 secret');
  const app = read('web/app.js');
  for (const s of ['app.srvCopy = ', 'app.srvKeys = ', "'sync.web.get'", "'sync.web.changed'", 'SRV_SETUP_ITEM', 'SRV_MENU_ITEM', 'SRV_HINT_KEY',
    'SRV_OFFER_KEY', 'SRV_STATUS_SUFFIX', "import('./js/wb/vaultkey-ui.js')", 'showServerCopy(']) {
    assert.ok(app.includes(s), `app.js: ${s}`);
  }
  assert.ok(!/syncKey|sync\.code|syncnet\./.test(app), 'app.js never handles the key or a code itself');
  const sw = read('web/sw.js');
  const swList = (name) => (new RegExp(`const ${name}\\s*=\\s*\\[([\\s\\S]*?)\\];`).exec(sw) || ['', ''])[1];
  const installed = swList('CORE') + swList('OPTIONAL');
  const lazy = swList('LAZY');
  for (const f of ['srvcopy.js', 'source-server.js', 'srvterm.js', 'vaultkey.js', 'vaultdb.js', 'vaultnet.js', 'syncfmt-web.js', 'vaultkey-ui.js']) {
    assert.ok(!installed.includes(`'js/wb/${f}'`), `sw.js CORE/OPTIONAL: no ${f} (cached on first use)`);
    assert.ok(lazy.includes(`'js/wb/${f}'`), `sw.js LAZY: ${f}`);
  }
});

test('alwayson web (2.4): the website keeps the 2.3 read-only shelf; Continue, leases and Take back are desktop only', () => {
  const read = (p) => fs.readFileSync(path.join(ROOT, p), 'utf8');
  // The website's own terminal pages never continue, take back or ask for a conversation.
  for (const p of ['web/js/code.js', 'web/js/wb/srvterm.js']) {
    assert.ok(!/sync\.handoff\./.test(read(p)), `${p}: no sync.handoff.* call`);
  }
  // The TERMINAL panel turns the handoff on only in the desktop app (app.desktop) with the engine feature.
  const term = read('web/js/wb/wbterminal.js');
  assert.match(term, /app\.desktop !== true/, 'wbterminal.js: desktop only');
  assert.match(term, /hasHandoff\(await app\.thisComputer\.features\(\)\)/, 'wbterminal.js: only with the feature `handoff`');
  assert.ok(term.includes("'sync.handoff.continue'") && term.includes("'sync.handoff.leases'") && term.includes("'sync.handoff.takeBack'"));
  // Source Control lists the other worktrees only in the desktop app (its Open switches the window).
  const scm = read('web/js/wb/scm.js');
  assert.match(scm, /wb\.app\.desktop === true && typeof wb\.app\.switchTo === 'function'/);
  // They start collapsed: open only when the group was opened on this device before.
  assert.match(scm, /worktreesOpen = local\.get\('scmWorktreesOpen', false\) === true/);
  assert.match(scm, /kind: 'wt-group', title: WORKTREES_TITLE, expanded: worktreesOpen,/);
  // No new web module: the helpers live in alwayson.js, and sw.js keeps its version.
  const sw = read('web/sw.js');
  assert.match(sw, /VERSION = 'v25'/);
  assert.ok(!/'js\/wb\/handoff-term\.js'|'js\/wb\/worktrees\.js'/.test(sw));
});
