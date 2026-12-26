// TermPocket 2.4 "Keep working when a computer is off", the desktop side of package U1 (handoff spec
// C1, C14): the texts of web/js/wb/handoff.js (banners, setup steps and errors, the card, the safe
// line, server usage, problems, the away card, the status bar of a PC that is off, the download plan)
// and the setup steps (createSetup) against fake answers of both engines, the key commands and the
// dialogs: the order decision → key → server → plan → copies on both → handoff on on both, and the
// cases PC off, PC on 2.3, PC not set up yet, another sync key, a typo, the replace-key question,
// Files only; the setup flag of a window of another PC (2 minutes) and the 7-day snooze. No DOM, no
// engine, nothing on the network; every answer is synthetic.
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';

const H = await import('../../web/js/wb/handoff.js');
const {
  TEXTS, SETUP_KEY, SNOOZE_KEY, SETUP_MS, SNOOZE_MS, pcBannerText, macBannerText, setupStepText, setupErrorText,
  usageText, relayText, speedText, seedingText, safeText, offlineStatusText, downloadPlanText, planFrom, copyProgress,
  cardStateText, overCapText, problemText, problemRows, awayText, offSinceText, offlineFolderText, openCopyLabel,
  claudeQuestionText, claudeAsks, launchValue, speedValue, codeCountText, codeGroups, syncPartOf, bannerState,
  isSnoozed, snooze, writeSetupFlag, takeSetupFlag, findCopy, createSetup, clockText, secondsAgo, mbNumber, etaText,
  problemPcName, removeHereDialog, catchUpState, leaseIsMine, takeBackAnswer,
} = H;
const { noteTexts, notesOf } = await import('../../web/js/wb/alwayson.js');

const MiB = 1048576;
const KID = 'bdf301efdecf499b';
const OTHER_KID = '0123456789abcdef';
const CODE = 'ABCDEFGHJKMNPQRSTVWXYZ234567'; // 28 characters of the code alphabet (synthetic)
const PC_ENGINE = 'pcEngine0001';
const PC = { id: 'm-pc', name: 'WINDOWS-PC', machineId: PC_ENGINE };
const NOW = new Date(2026, 11, 23, 15, 0, 0).getTime();
const at = (h, m, s = 0) => new Date(2026, 11, 23, h, m, s).getTime();

function memStore(init = {}) {
  const m = new Map(Object.entries(init));
  return {
    map: m,
    get: (k, def) => (m.has(k) ? m.get(k) : def),
    set: (k, v) => { m.set(k, v); },
    del: (k) => { m.delete(k); },
  };
}

/* ------------------------------------------------------------------ texts */

test('handoff: banner, consent and code texts', () => {
  assert.equal(pcBannerText(), 'Continue your work on your other computers when this PC is off');
  assert.equal(TEXTS.consent, 'Your projects, terminal output and Claude conversations will be kept encrypted on your server. They can hold secrets you typed or printed.');
  assert.deepEqual([TEXTS.turnOn, TEXTS.filesOnly, TEXTS.cancel, TEXTS.setUp, TEXTS.notNow], ['Turn on', 'Files only', 'Cancel', 'Set up', 'Not now']);
  assert.equal(TEXTS.codeHint, 'Type it on your other computer when it asks. It never goes through your server.');
  assert.equal(TEXTS.cardTitle, 'Keep working when a computer is off');
  assert.equal(TEXTS.problemsTitle, 'Sync problems');
  assert.equal(TEXTS.noGit, 'Folders without Git are not copied.');
  assert.equal(TEXTS.moveHint, 'Turn on copies first.');
  assert.equal(TEXTS.keyLocked, 'The sync key is locked. Allow TermPocket in the keychain.');
  assert.deepEqual(macBannerText(['WINDOWS-PC'], 'This Mac'), ['Your work on WINDOWS-PC is not kept on this Mac yet']);
  assert.deepEqual(macBannerText([{ name: 'A-PC' }, { name: 'B-PC' }, { name: 'C-PC' }], 'This Mac'), [
    'Your work on A-PC is not kept on this Mac yet', 'Your work on B-PC is not kept on this Mac yet', 'and 1 more',
  ]);
  assert.deepEqual(macBannerText(['A', 'B', 'C', 'D'], 'This PC').at(-1), 'and 2 more');
  assert.equal(codeGroups(CODE), 'ABCD EFGH JKMN PQRS TVWX YZ23 4567');
  assert.equal(codeGroups('short'), '');
  assert.equal(codeCountText(''), '0 of 28');
  assert.equal(codeCountText('ABCD-EFGH-JKMN-PQRS-T'), '17 of 28');
  assert.equal(codeCountText(`ABCDE-FGHJK-${CODE}`), '38 of 38');
  assert.equal(syncPartOf(`abcd efgh-jkmn pqrs tvwx yz23 4567`), CODE);
  assert.equal(syncPartOf(`ABCDE-FGHJK-${CODE}`), CODE, 'the 38-character computer code: its last 28');
  assert.equal(syncPartOf('ABCD'), null);
  assert.equal(syncPartOf('ABCD!EFG'), null);
});

test('handoff: setup steps and errors', () => {
  assert.equal(setupStepText('lead', { pc: 'WINDOWS-PC', here: 'This Mac' }), 'Set up WINDOWS-PC on this Mac. On WINDOWS-PC, open Welcome and press Set up. Then type the sync code it shows.');
  assert.equal(setupStepText('check'), 'Checking the code…');
  assert.equal(setupStepText('join'), 'Joining your server…');
  assert.equal(setupStepText('mirror'), 'Turning on copies on both computers…');
  assert.equal(setupStepText('done', { pc: 'WINDOWS-PC', here: 'This Mac', done: 2, total: 5 }), "Done. WINDOWS-PC's projects are being copied to this Mac (2 of 5).");
  assert.equal(setupStepText('done', { pc: 'WINDOWS-PC', here: 'This Mac', done: 5, total: 5 }), "Done. WINDOWS-PC's projects are copied to this Mac.");
  assert.equal(setupStepText('done', { pc: 'WINDOWS-PC', here: 'This Mac' }), "Done. WINDOWS-PC's projects are being copied to this Mac.");
  assert.equal(setupStepText('nope'), '');
  assert.equal(setupErrorText('offline', 'WINDOWS-PC'), 'WINDOWS-PC must be on to set this up. Turn it on, then try again.');
  assert.equal(setupErrorText('old', 'WINDOWS-PC'), 'Update TermPocket on WINDOWS-PC to 2.4 first.');
  assert.equal(TEXTS.copyProjectsOnly, 'Copy its projects only');
  assert.equal(setupErrorText('notset', 'WINDOWS-PC'), 'We opened the setup on WINDOWS-PC. Press Turn on there and type the code it shows.');
  assert.equal(setupErrorText('kid', 'WINDOWS-PC', KID), "This is not WINDOWS-PC's sync code (it uses key bdf3 01ef).");
  assert.equal(setupErrorText('kid', 'WINDOWS-PC', 'junk'), "This is not WINDOWS-PC's sync code.");
  assert.equal(setupErrorText('length'), 'A sync code has 28 letters and digits (7 groups of 4).');
  assert.equal(setupErrorText('typo'), 'That sync code has a typo. Check each group and try again.');
  assert.equal(setupErrorText('locked'), 'The sync key is locked. Allow TermPocket in the keychain.');
  assert.equal(setupErrorText('noserver'), 'Set up your server first: Welcome › This PC › Relay.');
  assert.equal(setupErrorText(Object.assign(new Error('x'), { code: 'E_SYNC_NOKEY' })), 'Set up the sync key first.');
  assert.equal(setupErrorText(new Error('something else')), 'something else');
});

test('handoff: the card, the safe line, speed and server usage', () => {
  assert.equal(cardStateText({ on: true, terminals: true, claude: true }), 'On · Terminal output: on · Claude conversations: on');
  assert.equal(cardStateText({ on: true, terminals: false, claude: false }), 'On · Terminal output: off · Claude conversations: off');
  assert.equal(cardStateText({ on: false }), null);
  assert.equal(TEXTS.turnOff, 'Turn off');
  // safe line: the tray's rule (power.rs safe_line): left = pending (it counts the unseeded ones too)
  assert.equal(safeText({ checkouts: 14, unseeded: 0, pending: 0, lastUp: NOW - 12000 }, { kibps: 150 }, NOW), 'Everything is on your server · last upload 12 s ago');
  assert.equal(safeText({ checkouts: 14, lastUp: NOW - 5 * 60000 }, null, NOW), 'Everything is on your server · last upload 5 min ago');
  assert.equal(safeText({ checkouts: 14, lastUp: NOW - 2 * 3600000 - 59000 }, null, NOW), 'Everything is on your server · last upload 2 h ago');
  assert.equal(safeText({ checkouts: 14, lastUp: NOW - 30 * 3600000 }, null, NOW), 'Everything is on your server · last upload 1 day ago');
  assert.equal(safeText({ checkouts: 14, lastUp: NOW - 3 * 86400000 - 5000 }, null, NOW), 'Everything is on your server · last upload 3 days ago');
  assert.equal(safeText({ checkouts: 14, lastUp: 0 }, null, NOW), 'Everything is on your server');
  assert.equal(safeText({}, null, NOW), 'Everything is on your server');
  const left = 20 * 60 * 150 * 1024; // 20 min at 150 KB/s
  assert.equal(safeText({ checkouts: 14, unseeded: 4, pending: 11, bytesLeft: left, seeding: { name: 'api', done: 9, total: 14 } }, { kibps: 150 }, NOW),
    'Still copying to your server: 3 of 14 projects, about 20 min. Keep this PC on until it says done.', 'no seeding special case');
  assert.equal(safeText({ checkouts: 14, unseeded: 2, pending: 3 }, { kibps: 150 }, NOW),
    'Still copying to your server: 11 of 14 projects. Keep this PC on until it says done.', 'pending already counts the unseeded ones');
  assert.equal(safeText({ checkouts: 14, unseeded: 2 }, { kibps: 150 }, NOW),
    'Still copying to your server: 12 of 14 projects. Keep this PC on until it says done.', 'pending missing: the unseeded ones');
  assert.equal(safeText({ checkouts: 1, pending: 3 }, null, NOW),
    'Still copying to your server: 0 of 3 projects. Keep this PC on until it says done.', 'total = max(checkouts, left)');
  assert.equal(safeText({ checkouts: 1, pending: 1 }, null, NOW), 'Still copying to your server: 0 of 1 project. Keep this PC on until it says done.');
  assert.equal(safeText({ checkouts: 14, pending: 1, bytesLeft: 3 * 3600 * 150 * 1024 }, {}, NOW),
    'Still copying to your server: 13 of 14 projects, about 3 h. Keep this PC on until it says done.', 'kibps 150 when not known');
  assert.equal(safeText({ checkouts: 14, pending: 1, bytesLeft: left }, { kibps: 300 }, NOW),
    'Still copying to your server: 13 of 14 projects, about 10 min. Keep this PC on until it says done.');
  assert.equal(safeText({ checkouts: 14, pending: 1, bytesLeft: left }, { kibps: 0 }, NOW),
    'Still copying to your server: 13 of 14 projects. Keep this PC on until it says done.', 'no speed, no time');
  assert.equal(seedingText({ seeding: { name: 'api', done: 3, total: 14 } }), 'Copying your projects to your server: 3 of 14 (one at a time).');
  assert.equal(seedingText({ seeding: null }), '');
  assert.equal(TEXTS.uploadLimit, 'Upload speed limit:');
  assert.equal(TEXTS.downloadLimit, 'Download speed limit:');
  assert.equal(TEXTS.kbs, 'KB/s');
  assert.equal(speedText({ kibps: 150, dlKibps: 300, busyMs: 1200 }), 'Uploading slowly (speed limit).');
  assert.equal(speedText({ kibps: 150, busyMs: 0 }), '');
  assert.equal(speedValue('150'), 150);
  assert.equal(speedValue(' 16 '), 16);
  assert.equal(speedValue('10240'), 10240);
  assert.equal(speedValue('15'), null);
  assert.equal(speedValue('10241'), null);
  assert.equal(speedValue('1e3'), null);
  // usage (D10)
  assert.equal(usageText({ used: 412 * MiB, quota: 1800 * MiB, full: false }), 'Your server: 412 MB of 1,800 MB used.');
  assert.equal(usageText({ used: 1800 * MiB, quota: 1800 * MiB, full: true }),
    'Your server is full (1,800 of 1,800 MB). New changes are not uploaded. Free space on the server or raise SYNC_QUOTA_MB.');
  assert.equal(usageText(null), '');
  assert.equal(relayText({ state: 'old', version: '1.2.0', short: false }), 'Your server needs relay 1.3 or newer for terminals and Claude.');
  assert.equal(relayText({ state: 'ok', version: '1.4.0', short: false }), 'Update your server to relay 1.5 to keep more conversations.');
  assert.equal(relayText({ state: 'ok', version: '1.5.0', short: true }), '');
  assert.equal(overCapText({ checkouts: 120, linked: 96 }), '96 projects are copied. Older ones are not.');
  assert.equal(overCapText({ checkouts: 20, linked: 20 }), '');
  assert.equal(mbNumber(1234567 * MiB), '1,234,567');
  // the time left (power.rs eta_text): at least 1 min, whole hours (rounded up) from 120 min on
  assert.equal(etaText(1, 150), ', about 1 min');
  assert.equal(etaText(150 * 1024 * 61, 150), ', about 2 min');
  assert.equal(etaText(150 * 1024 * 60 * 119, 150), ', about 119 min');
  assert.equal(etaText(150 * 1024 * 60 * 120, 150), ', about 2 h');
  assert.equal(etaText(150 * 1024 * 60 * 121, 150), ', about 3 h');
  assert.equal(etaText(0, 150), '');
  assert.equal(etaText(5000, 0), '');
  assert.equal(etaText(null), '');
  assert.equal(secondsAgo(NOW - 1000, NOW), '1 s ago');
  assert.equal(secondsAgo(NOW - 59999, NOW), '59 s ago');
  assert.equal(secondsAgo(NOW - 3599000, NOW), '59 min ago');
  assert.equal(secondsAgo(NOW - 86399000, NOW), '23 h ago');
  assert.equal(secondsAgo(NOW - 2 * 86400000 + 1000, NOW), '1 day ago');
  assert.equal(secondsAgo(NOW - 2 * 86400000, NOW), '2 days ago');
  assert.equal(secondsAgo(NOW + 5000, NOW), '0 s ago', 'a clock ahead');
  assert.equal(secondsAgo(0, NOW), '');
});

test('handoff: the Claude command question', () => {
  assert.equal(claudeQuestionText('.claude-glm'), 'Which command starts Claude for .claude-glm on this computer?');
  assert.equal(TEXTS.emptyIsClaude, '(empty = claude)');
  const get = {
    claudeLaunch: { '.claude-a': 'claudea' },
    claudeDirs: [{ cfgName: '.claude' }, { cfgName: '.claude-glm' }, { cfgName: '.claude-a' }, { cfgName: '.claude-b', cmd: 'claudeb' }, { cfgName: '../etc' }, { cfgName: '.claude-glm' }],
  };
  assert.deepEqual(claudeAsks(get), ['.claude-glm']);
  assert.deepEqual(claudeAsks(get, ['.claude-glm']), [], 'asked once');
  assert.equal(launchValue('claudeglm'), 'claudeglm');
  assert.equal(launchValue('  '), '', 'empty = claude');
  assert.equal(launchValue('rm -rf /'), null);
  assert.equal(launchValue('a'.repeat(65)), null);
});

test('handoff: the download plan and the first copy pass', () => {
  assert.equal(downloadPlanText({ total: 14, active: 5, bytes: 300 * MiB }), '14 projects. 5 are active (about 300 MB) and are copied now. The other 9 are listed with [Copy].');
  assert.equal(downloadPlanText({ total: 2, active: 1, bytes: 0 }), '2 projects. 1 is active and is copied now. The other 1 is listed with [Copy].');
  assert.equal(downloadPlanText({ total: 3, active: 3, bytes: 12 * MiB }), '3 projects. All are active (about 12 MB) and are copied now.');
  assert.equal(downloadPlanText({ total: 4, active: 0 }), '4 projects. None is active now. They are listed with [Copy].');
  assert.equal(downloadPlanText({ total: 0, active: null }), 'The active projects are copied now. The others are listed with [Copy].');
  assert.deepEqual([TEXTS.copyNow, TEXTS.cancel], ['Copy now', 'Cancel']);
  const peer = { machineId: PC_ENGINE, repos: [
    { name: 'a', active: true, size: 100 * MiB },
    { name: 'b', at: NOW - 3 * 86400000, size: 200 * MiB },
    { name: 'c', at: NOW - 30 * 86400000, size: 999 * MiB },
    { name: 'd', active: false, lastUp: NOW },
  ] };
  assert.deepEqual(planFrom(peer, { now: NOW }), { total: 4, active: 2, bytes: 300 * MiB });
  assert.deepEqual(planFrom(null, { now: NOW, pcGet: { publish: { checkouts: 14 } } }), { total: 14, active: null, bytes: 0 });
  // The services' mirror rows say nothing of activity ({name, remote, state, ws?, top?}): the PC's own
  // sync.handoff.get publish.checkouts / publish.active (contract §15); no sizes in 2.4.
  const services = { machineId: PC_ENGINE, on: false, repos: [{ name: 'api', remote: 'https://git.example.com/a.git', state: 'skipped', error: 'not copied yet' }] };
  const pcGet = { publish: { checkouts: 14, active: 5, linked: 14 } };
  const plan = planFrom(services, { now: NOW, pcGet });
  assert.deepEqual(plan, { total: 14, active: 5, bytes: 0 });
  assert.equal(downloadPlanText(plan), '14 projects. 5 are active and are copied now. The other 9 are listed with [Copy].');
  assert.deepEqual(planFrom({ repos: [] }, { now: NOW, pcGet }), { total: 14, active: 5, bytes: 0 });
  assert.deepEqual(planFrom(services, { now: NOW, pcGet: { publish: { checkouts: 14, active: null } } }), { total: 14, active: null, bytes: 0 }, 'an older PC: the generic sentence');
  assert.equal(downloadPlanText(planFrom(null, { pcGet: { publish: { checkouts: 14 } } })), 'The active projects are copied now. The others are listed with [Copy].');
  assert.deepEqual(planFrom(null, { now: NOW }), { total: 0, active: null, bytes: 0 });
  assert.deepEqual(copyProgress({ on: true, repos: [{ state: 'copied' }, { state: 'cloning' }, { state: 'waiting' }, { state: 'skipped' }] }), { done: 1, total: 3, finished: false });
  assert.deepEqual(copyProgress({ on: true, repos: [{ state: 'copied' }, { state: 'error' }] }), { done: 1, total: 2, finished: true });
  assert.equal(copyProgress(null).finished, false);
});

test('handoff: Sync problems rows and their actions', () => {
  const proj = { name: 'api', ws: 'w1', top: '/Users/me/api' };
  const paused = problemText({ kind: 'paused', project: proj, text: 'api: paused. WINDOWS-PC is on main and this copy has its own changes.', action: 'follow' }, { pcName: 'WINDOWS-PC' });
  assert.equal(paused.text, 'api: paused. WINDOWS-PC is on main and this copy has its own changes.');
  assert.deepEqual(paused.actions.map((a) => a.label), ['Follow WINDOWS-PC', 'Open']);
  assert.deepEqual(problemText({ kind: 'token', project: proj, action: 'signin' }).actions.map((a) => a.label), ['Sign in']);
  assert.equal(problemText({ kind: 'token', project: proj }).text, 'api: not copied, it needs a GitHub sign-in.');
  assert.equal(problemText({ kind: 'noremote', project: proj }).text, 'api: not copied, it has no remote.');
  assert.equal(problemText({ kind: 'notcopied', project: proj, action: 'copy' }).text, 'api: not copied yet.');
  assert.deepEqual(problemText({ kind: 'notcopied', project: proj, action: 'copy' }).actions.map((a) => a.label), ['Copy']);
  // [Make it again] is copy on a worktree row; retry is "Try again" for every kind (contract §7.2.3)
  assert.deepEqual(problemText({ kind: 'worktree', text: 'MACBOOK has a copy of worktree x, which is gone here.', action: 'copy', machineId: 'macEngine001', entry: 'wt-x' }).actions, [{ action: 'copy', label: 'Make it again' }]);
  assert.deepEqual(problemText({ kind: 'worktree', text: 'x', action: 'retry' }).actions.map((a) => a.label), ['Try again']);
  assert.deepEqual(problemText({ kind: 'clone', project: proj, text: 'api: could not be copied.', action: 'retry' }).actions.map((a) => a.label), ['Try again']);
  assert.deepEqual(problemText({ kind: 'worktree', text: 'WINDOWS-PC removed worktree x.', action: 'remove' }).actions.map((a) => a.label), ['Remove here']);
  // [Follow <PC>]: the peer of the row's machineId, else the only peer, else "the other computer"
  const peers = [{ machineId: 'macEngine001', name: 'MACBOOK' }, { machineId: PC_ENGINE, name: 'WINDOWS-PC' }];
  const follow = { kind: 'paused', project: proj, action: 'follow', machineId: PC_ENGINE };
  assert.deepEqual(problemText(follow, { peers }).actions.map((a) => a.label), ['Follow WINDOWS-PC', 'Open']);
  assert.equal(problemPcName(follow, { peers, pcName: 'OTHER' }), 'WINDOWS-PC');
  assert.equal(problemPcName({ ...follow, machineId: 'gone' }, { peers, pcName: 'ONLY-PC' }), 'ONLY-PC');
  assert.equal(problemPcName({ ...follow, machineId: 'gone' }, { peers }), 'the other computer');
  assert.deepEqual(problemRows([follow], { peers }).rows[0].actions.map((a) => a.label), ['Follow WINDOWS-PC', 'Open']);
  // [Remove here] asks first (C14)
  assert.deepEqual(removeHereDialog({ kind: 'worktree', project: { name: 'app-fix' }, action: 'remove', machineId: PC_ENGINE, entry: 'wt1' }, { peers }), {
    message: 'Remove the copy of worktree app-fix here?',
    detail: 'Its files that are not on WINDOWS-PC are deleted. The branch stays.',
    buttons: ['Remove here', 'Cancel'],
    type: 'warning',
    cancelId: 1,
  });
  assert.equal(removeHereDialog({ project: { name: 'app-fix' }, machineId: 'gone' }, { peers }).detail, 'Its files that are not on the other computer are deleted. The branch stays.');
  assert.deepEqual(problemText({ kind: 'conflict', project: proj, text: 'api: 2 files changed on both computers.', action: 'open' }).actions.map((a) => a.action), ['open']);
  assert.equal(problemText({ kind: 'budget' }).text, 'Your server is nearly full for conversations: some changes were not kept today.');
  assert.equal(problemText({ kind: 'secret', text: '<b>api</b>: id_utils.py was not copied (its name looks like a key file).' }).text,
    '<b>api</b>: id_utils.py was not copied (its name looks like a key file).', 'remote text stays text');
  assert.deepEqual(problemText({ kind: 'paused', project: proj, action: 'follow' }).actions[0].label, 'Follow the other computer');
  const list = problemRows([
    { kind: 'notcopied', project: { name: 'x' }, action: 'copy' },
    { kind: 'conflict', project: proj, text: 'api: 2 files changed on both computers.', action: 'open' },
    { kind: 'notcopied', project: { name: 'y' }, action: 'copy' },
    null,
  ]);
  assert.deepEqual(list.rows.map((r) => r.problem.kind), ['conflict', 'notcopied', 'notcopied']);
  assert.equal(list.copyAll, true);
  assert.equal(problemRows([{ kind: 'notcopied', project: { name: 'x' } }]).copyAll, false);
  assert.equal(TEXTS.copyAll, 'Copy all');
});

test('handoff: While you were away', () => {
  const away = {
    since: at(14, 0), until: at(18, 30),
    peers: [{
      machineId: 'macEngine001', name: 'MACBOOK',
      projects: [
        { name: 'api', ws: 'w1', files: 7, commits: 2, branch: 'fix-login' },
        { name: 'web', ws: 'w2', files: 4, commits: 0 },
        { name: 'docs', ws: 'w3', files: 1, commits: 0 },
      ],
      conversations: [
        { sid: 's1', title: 'fix login', holder: 'macEngine001', name: 'MACBOOK', live: false },
        { sid: 's2', title: 'docs', holder: 'macEngine001', name: 'MACBOOK', live: false },
      ],
      problems: 1,
    }],
  };
  const a = awayText(away, { here: 'WINDOWS-PC', now: at(18, 35) });
  assert.equal(a.title, 'While you were away (WINDOWS-PC was off from 14:00 to 18:30)');
  assert.deepEqual(a.rows.map((r) => r.text), [
    'MACBOOK changed 12 files in 3 projects',
    '2 commits on fix-login',
    'Claude continued "fix login" on MACBOOK',
    'Claude continued "docs" on MACBOOK',
  ]);
  assert.equal(a.rows[2].action, 'takeBack');
  assert.equal(a.rows[2].sid, 's1');
  assert.deepEqual(a.takeBack, ['s1', 's2'], 'Take back all: the holders are released');
  assert.equal(a.needsText, '1 project needs you');
  assert.equal(a.empty, false);
  away.peers[0].conversations[1].live = true;
  assert.deepEqual(awayText(away, { here: 'WINDOWS-PC', now: at(18, 35) }).takeBack, [], 'a holder still runs one');
  assert.deepEqual([TEXTS.takeBack, TEXTS.takeBackAll, TEXTS.open, TEXTS.dismiss], ['Take back', 'Take back all', 'Open', 'Dismiss']);
  assert.equal(awayText({ peers: [] }).empty, true);
  assert.equal(awayText(null).empty, true);
});

test('handoff: a Take back from the away card that ran out of time counts when its lease is this computer\'s', () => {
  // welcome.js asks sync.handoff.leases after an E_TIMEOUT (the services go on): "mine" → no warning.
  const leases = { terms: [
    { id: 'a', sid: 's1', state: 'mine' },
    { id: 'b', sid: 's2', state: 'elsewhere', holder: 'macEngine001', name: 'MACBOOK' },
    null,
  ] };
  assert.equal(leaseIsMine(leases, 'a'), true);
  assert.equal(leaseIsMine(leases, 'b'), false, 'still with MACBOOK: the warning is shown');
  assert.equal(leaseIsMine(leases, 'c'), false);
  assert.equal(leaseIsMine(leases, null), false);
  assert.equal(leaseIsMine({ terms: 'x' }, 'a'), false);
  assert.equal(leaseIsMine(null, 'a'), false);
});

test('handoff: a Take back from the away card shows the notes of its answer (R3C3)', async () => {
  const saved = { code: 'SAVED', text: 'The copy on this computer was saved as a separate conversation.' };
  const calls = [];
  // out of time once: the retry gets the first call's answer, with its notes
  let late = true;
  const call = async (method, params, opts) => {
    calls.push([method, params, opts.timeout]);
    if (late) { late = false; throw Object.assign(new Error('timed out'), { code: 'E_TIMEOUT' }); }
    return { state: 'resumed', notes: [saved] };
  };
  const r = await takeBackAnswer(call, 't1');
  assert.deepEqual(calls, [
    ['sync.handoff.takeBack', { id: 't1' }, 150000],
    ['sync.handoff.takeBack', { id: 't1', retry: true }, 150000],
  ]);
  assert.deepEqual(noteTexts(notesOf(r)), [saved.text]);
  // another error is not retried
  const refused = Object.assign(new Error('MACBOOK is still running this conversation.'), { code: 'E_BUSY' });
  let n = 0;
  await assert.rejects(takeBackAnswer(async () => { n++; throw refused; }, 't2'), refused);
  assert.equal(n, 1);
  // welcome.js shows the notes of an answer, not only those of an error
  const src = fs.readFileSync(new URL('../../web/js/wb/welcome.js', import.meta.url), 'utf8');
  assert.match(src, /const r = await takeBackAnswer\(hoCall, t\.id\);\s*\r?\n(?:\s*\/\/.*\r?\n)*\s*for \(const n of noteTexts\(notesOf\(r\)\)\)/);
});

test('handoff: a PC that is off (Welcome, status bar, folder)', () => {
  assert.equal(offSinceText('WINDOWS-PC', at(12, 40), NOW), 'WINDOWS-PC is off since 12:40.');
  assert.equal(offSinceText('WINDOWS-PC', null, NOW), 'WINDOWS-PC is off.');
  const link = { ws: 'w1', root: '/Users/me/api', lastGet: at(14, 2) };
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5) }, link, { now: NOW, here: 'This Mac' }),
    'WINDOWS-PC was last seen at 14:05. Last change received at 14:02.');
  // "All changes received." = this computer's catch-up is complete (sync.handoff.get catchUp; no peers[].lastUp)
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5), lastChange: at(14, 2), ...catchUpState({ catchUp: { done: 5, total: 5 } }) }, link, { now: NOW }),
    'WINDOWS-PC was last seen at 14:05. Last change received at 14:02. All changes received.');
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5), lastChange: at(14, 2), lastUp: at(14, 1) }, link, { now: NOW }),
    'WINDOWS-PC was last seen at 14:05. Last change received at 14:02.', 'a lastUp alone says nothing');
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5), ...catchUpState({ catchUp: { done: 2, total: 5 } }) }, link, { now: NOW }),
    'WINDOWS-PC was last seen at 14:05. Last change received at 14:02. (catching up…)');
  assert.deepEqual(catchUpState({ catchUp: { done: 0, total: 0 } }), { catchingUp: false, allIn: false }, 'nothing to catch up: not known');
  assert.deepEqual(catchUpState({ catchUp: { done: 3, total: 3 } }), { catchingUp: false, allIn: true });
  assert.deepEqual(catchUpState({ catchUp: { done: 1, total: 3 } }), { catchingUp: true, allIn: false });
  assert.deepEqual(catchUpState(null), { catchingUp: false, allIn: false });
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5), catchingUp: true }, link, { now: NOW }),
    'WINDOWS-PC was last seen at 14:05. Last change received at 14:02. (catching up…)');
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: at(14, 5) }, null, { now: NOW, here: 'This Mac' }),
    'WINDOWS-PC is off. Its work was not copied to this Mac.');
  assert.equal(offlineStatusText({ name: 'WINDOWS-PC', lastSeen: new Date(2026, 11, 22, 9, 30).getTime() }, link, { now: NOW }),
    'WINDOWS-PC was last seen yesterday 09:30. Last change received at 14:02.');
  assert.equal(offlineFolderText('WINDOWS-PC', true, 'This Mac'), 'WINDOWS-PC is off, so this folder cannot open.');
  assert.equal(offlineFolderText('WINDOWS-PC', false, 'This Mac'), 'WINDOWS-PC is off. Its work was not copied to this Mac.');
  assert.equal(openCopyLabel('This Mac'), 'Open the copy on this Mac');
  assert.equal(TEXTS.setUpNextTime, 'Set up for next time');
  assert.equal(clockText(new Date(2026, 11, 21, 9, 5).getTime(), NOW), 'Mon 09:05');
  assert.equal(clockText(new Date(2026, 10, 3, 9, 5).getTime(), NOW), 'Nov 3');
});

test('handoff: findCopy asks sync.handoff.map first, then the links', async () => {
  const calls = [];
  const call = (answers) => async (m, p) => { calls.push([m, p]); const a = answers[m]; if (a instanceof Error) throw a; return typeof a === 'function' ? a(p) : a; };
  assert.deepEqual(await findCopy(call({ 'sync.handoff.map': { ws: 'w9', path: '/Users/me/api/src', top: '/Users/me/api', how: 'repo', caughtUp: false } }), { engineId: PC_ENGINE, ws: 'pcw1', path: 'C:\\code\\api\\src' }),
    { ws: 'w9', path: '/Users/me/api/src', caughtUp: false });
  assert.deepEqual(calls[0], ['sync.handoff.map', { machineId: PC_ENGINE, path: 'C:\\code\\api\\src' }]);
  const links = { links: [{ ws: 'w1', root: '/Users/me/api', peer: { machineId: PC_ENGINE, ws: 'pcw1' } }] };
  assert.deepEqual(await findCopy(call({ 'sync.handoff.map': { how: 'none' }, 'sync.links': links }), { engineId: PC_ENGINE, ws: 'pcw1', path: 'C:\\code\\api' }),
    { ws: 'w1', path: '/Users/me/api', caughtUp: true });
  assert.deepEqual(await findCopy(call({ 'sync.handoff.map': new Error('unknown method'), 'sync.links': links }), { engineId: PC_ENGINE, ws: 'pcw1', path: 'C:\\code\\api' }),
    { ws: 'w1', path: '/Users/me/api', caughtUp: true }, 'an engine before 2.4');
  assert.equal(await findCopy(call({ 'sync.links': links }), { engineId: PC_ENGINE, ws: 'other' }), null);
  assert.equal(await findCopy(null, { engineId: PC_ENGINE, ws: 'pcw1' }), null);
});

/* ------------------------------------------------------------------ banners, flag, snooze */

test('handoff: which banner shows', () => {
  const on = { on: true };
  const off = { on: false };
  const F = ['sync', 'handoff'];
  const saved = [PC, { id: 'm-2', name: 'OTHER-PC', machineId: 'otherEngine1' }];
  const mirrorOn = { peers: [{ machineId: PC_ENGINE, on: true }] };
  // the PC: a paired computer, handoff off
  assert.deepEqual(bannerState({ features: F, handoff: off, computers: 1 }), { kind: 'pc', pcs: [], lines: [pcBannerText()] });
  assert.equal(bannerState({ features: F, handoff: off, computers: 1, snoozed: true }).kind, null, 'Not now: 7 days');
  assert.equal(bannerState({ features: F, handoff: off, computers: 0 }).kind, null, 'nothing to continue on');
  assert.equal(bannerState({ features: F, handoff: on, computers: 1 }).kind, null);
  assert.equal(bannerState({ features: ['sync'], handoff: off, computers: 1 }).kind, null, 'an engine without handoff');
  assert.equal(bannerState({ features: F, handoff: null, computers: 1 }).kind, null);
  // the Mac: saved PCs not kept here
  const mac = bannerState({ features: F, handoff: off, saved, here: 'This Mac' });
  assert.equal(mac.kind, 'mac');
  assert.deepEqual(mac.lines, ['Your work on WINDOWS-PC is not kept on this Mac yet', 'Your work on OTHER-PC is not kept on this Mac yet']);
  const kept = bannerState({ features: F, handoff: on, saved, mirror: mirrorOn, here: 'This Mac' });
  assert.deepEqual(kept.pcs.map((p) => p.id), ['m-2']);
  // a window of the PC: one line about it
  assert.deepEqual(bannerState({ features: F, handoff: off, pc: PC, here: 'This Mac' }).lines, ['Your work on WINDOWS-PC is not kept on this Mac yet']);
  assert.equal(bannerState({ features: F, handoff: on, mirror: mirrorOn, pc: PC }).kind, null);
});

test('handoff: the setup flag is valid 2 minutes and taken once; Not now snoozes 7 days', () => {
  assert.equal(SETUP_MS, 120000);
  assert.equal(SNOOZE_MS, 7 * 86400000);
  const st = memStore();
  writeSetupFlag(st, 'm-pc', NOW);
  assert.deepEqual(st.get(SETUP_KEY), { pc: 'm-pc', at: NOW });
  assert.equal(takeSetupFlag(st, NOW + 119000), 'm-pc');
  assert.equal(st.get(SETUP_KEY, null), null, 'cleared');
  assert.equal(takeSetupFlag(st, NOW + 120000), null, 'taken once');
  writeSetupFlag(st, 'm-pc', NOW);
  assert.equal(takeSetupFlag(st, NOW + SETUP_MS + 1), null, 'older than 2 minutes');
  assert.equal(st.get(SETUP_KEY, null), null, 'an old flag is cleared too');
  st.set(SETUP_KEY, { pc: 5 });
  assert.equal(takeSetupFlag(st, NOW), null);
  assert.equal(takeSetupFlag(null, NOW), null);
  assert.equal(isSnoozed(st, NOW), false);
  snooze(st, NOW);
  assert.equal(st.get(SNOOZE_KEY), NOW);
  assert.equal(isSnoozed(st, NOW + 6 * 86400000), true);
  assert.equal(isSnoozed(st, NOW + SNOOZE_MS), false);
});

/* ------------------------------------------------------------------ the setup */

/** Fake deps for createSetup: a log of every call in order. */
function fake({
  pcGet = { on: true, kid: KID, publish: { checkouts: 4 } }, key = { state: 'none' }, kid = { kid: KID, ok: true },
  consent = 'on', replace = true, plan = true, precheck = null, mirrorRes = { ok: true }, online = true,
  pcErrors = {}, server = { state: 'ok' }, hasRelay = true, hereGet = {}, hereErrors = {},
} = {}) {
  const log = [];
  const store = memStore();
  const mirror = { peers: [{ machineId: PC_ENGINE, on: true, repos: [
    { name: 'a', active: true, size: 200 * MiB, state: 'copied' }, { name: 'b', active: true, size: 100 * MiB, state: 'cloning' },
    { name: 'c', active: false, state: 'skipped' },
  ] }] };
  const deps = {
    now: () => NOW,
    call: async (m, p) => {
      log.push(`here ${m}${p && Object.keys(p).length ? ` ${JSON.stringify(p)}` : ''}`);
      if (hereErrors[m]) throw hereErrors[m];
      if (m === 'sync.handoff.get') return hereGet;
      if (m === 'sync.mirror.get') return mirror;
      if (m === 'syncnet.status') return server;
      if (m === 'sync.handoff.set') return { on: !!p.on };
      return {};
    },
    pcCall: async (id, m, p) => {
      assert.equal(id, PC.id);
      log.push(`pc ${m}${p && Object.keys(p).length ? ` ${JSON.stringify(p)}` : ''}`);
      if (pcErrors[m]) throw pcErrors[m];
      if (m === 'sync.handoff.get') return pcGet;
      return { ok: true };
    },
    syncKey: {
      status: async () => { log.push('key.status'); return key; },
      create: async () => { log.push('key.create'); return { kid: KID, code: CODE }; },
      code: async () => { log.push('key.code'); return { kid: KID, code: CODE }; },
      set: async (c) => { log.push(`key.set ${c}`); return { kid: KID }; },
    },
    ask: async (what, data) => {
      log.push(`ask ${what}`);
      if (what === 'consent') return consent;
      if (what === 'replaceKey') return replace;
      if (what === 'plan') { log.push(`plan ${data.text}`); return plan; }
      return null;
    },
    codeKid: async (c) => { log.push(`kid ${c}`); return kid; },
    precheck: async (pc) => { assert.equal(pc, PC); log.push('precheck'); return precheck; },
    mirrorBoth: async (pc, on) => { log.push(`mirrorBoth ${on}`); return mirrorRes; },
    online: async () => online,
    hasRelay: () => hasRelay,
    store,
    invoke: async (cmd, args) => { log.push(`invoke ${cmd} ${JSON.stringify(args)}`); return null; },
    here: 'This Mac',
    step: (s) => log.push(`step ${s}`),
  };
  return { setup: createSetup(deps), log, store };
}
const idx = (log, prefix) => {
  const i = log.findIndex((l) => l.startsWith(prefix));
  assert.ok(i >= 0, `missing: ${prefix}\n${log.join('\n')}`);
  return i;
};

test('createSetup: the Mac, in order: decision → key → server → plan → copies on both → on on both', async () => {
  const { setup, log } = fake();
  const start = await setup.macStart(PC);
  assert.deepEqual(start, { ok: true, state: 'ready', kid: KID });
  log.length = 0;
  const r = await setup.macFinish(PC, { code: CODE.toLowerCase().match(/.{4}/g).join('-'), choice: 'on' });
  assert.equal(r.ok, true, JSON.stringify(r));
  assert.deepEqual(r.plan, { total: 3, active: 2, bytes: 300 * MiB });
  const order = [
    'here sync.handoff.set {"on":false,"terminals":true,"claude":true,"consent":true}',
    'pc sync.handoff.get',
    'key.status',
    `key.set ${CODE}`,
    'precheck',
    'here sync.mirror.get',
    'ask plan',
    'mirrorBoth true',
    'here sync.handoff.set {"on":true}',
    'pc sync.handoff.set {"on":true}',
  ].map((p) => idx(log, p));
  assert.deepEqual(order, [...order].sort((a, b) => a - b), log.join('\n'));
  assert.ok(log.includes('plan 3 projects. 2 are active (about 300 MB) and are copied now. The other 1 is listed with [Copy].'));
  assert.deepEqual(log.filter((l) => l.startsWith('step')), ['step check', 'step join', 'step mirror', 'step done']);
  assert.ok(!log.some((l) => l.startsWith('ask consent')), 'the dialog gave the choice');
  const p = await setup.progress(PC);
  assert.deepEqual({ done: p.done, total: p.total, finished: p.finished }, { done: 1, total: 2, finished: false });
  assert.equal(p.text, "Done. WINDOWS-PC's projects are being copied to this Mac (1 of 2).");
});

test('createSetup: Files only keeps terminals and Claude off', async () => {
  const { setup, log } = fake();
  const r = await setup.macFinish(PC, { code: CODE, choice: 'files' });
  assert.equal(r.ok, true);
  assert.equal(r.choice, 'files');
  assert.ok(log.includes('here sync.handoff.set {"on":false,"terminals":false,"claude":false,"consent":true}'));
  assert.ok(log.includes('here sync.handoff.set {"on":true}'));
});

test('createSetup: the PC is off, on 2.3, or not set up yet', async () => {
  let f = fake({ online: false });
  assert.deepEqual(await f.setup.macStart(PC), { ok: false, error: 'offline', text: 'WINDOWS-PC must be on to set this up. Turn it on, then try again.' });
  assert.deepEqual(f.log, [], 'nothing is asked of a PC that is off');
  f = fake({ pcErrors: { 'sync.handoff.get': Object.assign(new Error('unknown method sync.handoff.get'), { code: 'E_NOMETHOD' }) } });
  const old = await f.setup.macStart(PC);
  assert.equal(old.error, 'old');
  assert.equal(old.old, true);
  assert.equal(old.text, 'Update TermPocket on WINDOWS-PC to 2.4 first.');
  f = fake({ pcErrors: { 'sync.handoff.get': Object.assign(new Error('Could not reach WINDOWS-PC.'), { code: 'E_NOROUTE' }) } });
  assert.equal((await f.setup.macStart(PC)).error, 'offline');
  f = fake({ pcGet: { on: false, configured: false } });
  const start = await f.setup.macStart(PC);
  assert.deepEqual(start, { ok: true, state: 'prompted', kid: null, text: 'We opened the setup on WINDOWS-PC. Press Turn on there and type the code it shows.' });
  assert.ok(f.log.includes('pc sync.handoff.prompt'), 'the PC is asked to show its setup');
  // the code typed before the PC was turned on
  const r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.error, 'notset');
  assert.ok(!f.log.some((l) => l.startsWith('key.set')), 'no key without the PC\'s');
  // the PC answers but has no kid yet
  f = fake({ pcGet: { on: true } });
  assert.equal((await f.setup.macStart(PC)).state, 'prompted');
});

test('createSetup: another sync key, a typo, a short code', async () => {
  let f = fake({ kid: { kid: OTHER_KID, ok: true } });
  let r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.deepEqual(r, { ok: false, error: 'kid', text: "This is not WINDOWS-PC's sync code (it uses key bdf3 01ef)." });
  assert.ok(f.log.indexOf('here sync.handoff.set {"on":false,"terminals":true,"claude":true,"consent":true}') >= 0, 'the decision is written first');
  assert.ok(!f.log.some((l) => l.startsWith('key.set') || l === 'precheck'));
  f = fake({ kid: { kid: KID, ok: false } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.error, 'typo');
  assert.equal(r.text, 'That sync code has a typo. Check each group and try again.');
  assert.ok(!f.log.some((l) => l.startsWith('here sync.handoff.set')), 'nothing written for a typo');
  f = fake({ kid: null });
  assert.equal((await f.setup.macFinish(PC, { code: CODE, choice: 'on' })).error, 'typo');
  f = fake();
  r = await f.setup.macFinish(PC, { code: 'ABCD-EFGH', choice: 'on' });
  assert.deepEqual(r, { ok: false, error: 'length', text: 'A sync code has 28 letters and digits (7 groups of 4).' });
  assert.deepEqual(f.log, []);
  // the 38-character computer code: its last 28
  f = fake();
  r = await f.setup.macFinish(PC, { code: `ABCDE-FGHJK-${CODE}`, choice: 'on' });
  assert.equal(r.ok, true);
  assert.ok(f.log.includes(`kid ${CODE}`));
});

test('createSetup: the replace-key question, the same key, a locked key', async () => {
  let f = fake({ key: { state: 'set', kid: OTHER_KID }, replace: true });
  let r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.ok, true);
  assert.ok(idx(f.log, 'ask replaceKey') < idx(f.log, `key.set ${CODE}`));
  f = fake({ key: { state: 'set', kid: OTHER_KID }, replace: false });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.ok, false);
  assert.equal(r.error, 'kept');
  assert.equal(r.text, "Not set up: this Mac keeps its own sync key, so it cannot read WINDOWS-PC's work.");
  assert.ok(!f.log.some((l) => l.startsWith('key.set')));
  f = fake({ key: { state: 'set', kid: KID.toUpperCase() } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.ok, true);
  assert.ok(!f.log.some((l) => l.startsWith('key.set') || l.startsWith('ask replaceKey')), 'the same key: skipped');
  f = fake({ key: { state: 'locked' } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.deepEqual(r, { ok: false, error: 'locked', text: 'The sync key is locked. Allow TermPocket in the keychain.' });
});

test('createSetup: the server check, the plan cancelled, the copies not set', async () => {
  let f = fake({ precheck: { text: 'WINDOWS-PC does not use a relay.', sync: false } });
  let r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.deepEqual(r, { ok: false, error: 'precheck', text: 'WINDOWS-PC does not use a relay.', sync: false });
  assert.ok(!f.log.some((l) => l.startsWith('mirrorBoth') || l === 'here sync.handoff.set {"on":true}'));
  f = fake({ plan: false });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.deepEqual(r, { ok: false, cancelled: true });
  assert.ok(!f.log.some((l) => l.startsWith('mirrorBoth')), 'Cancel on the plan: nothing copied');
  f = fake({ mirrorRes: { ok: false, why: 'Done on this computer, but not on WINDOWS-PC.' } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.error, 'mirror');
  assert.ok(!f.log.includes('here sync.handoff.set {"on":true}'));
  f = fake({ mirrorRes: { ok: true, pending: true, why: 'WINDOWS-PC could not be reached.' } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.ok, true);
  assert.equal(r.note, 'WINDOWS-PC could not be reached.');
  f = fake({ pcErrors: { 'sync.handoff.set': Object.assign(new Error('x'), { code: 'E_NOMETHOD' }) } });
  r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
  assert.equal(r.ok, true);
  assert.equal(r.note, 'Update TermPocket on WINDOWS-PC to 2.4 to continue terminals and Claude there. Files are already copied.');
});

test('createSetup: the PC shows its code (create, or the one it has)', async () => {
  let f = fake({ key: { state: 'none' } });
  let r = await f.setup.pcSetup();
  assert.deepEqual(r, { ok: true, choice: 'on', code: CODE, kid: KID });
  const order = ['ask consent', 'here sync.handoff.set {"on":false,"terminals":true,"claude":true,"consent":true}', 'key.status', 'key.create', 'here sync.handoff.set {"on":true}'].map((p) => idx(f.log, p));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
  f = fake({ key: { state: 'set', kid: KID }, consent: 'files' });
  r = await f.setup.pcSetup();
  assert.equal(r.code, CODE);
  assert.ok(f.log.includes('key.code') && !f.log.includes('key.create'));
  assert.ok(f.log.includes('here sync.handoff.set {"on":false,"terminals":false,"claude":false,"consent":true}'));
  f = fake({ consent: null });
  assert.deepEqual(await f.setup.pcSetup(), { ok: false, cancelled: true });
  assert.deepEqual(f.log, ['ask consent'], 'Cancel writes nothing');
  f = fake({ key: { state: 'locked' } });
  assert.equal((await f.setup.pcSetup()).text, 'The sync key is locked. Allow TermPocket in the keychain.');
  f = fake({ key: { state: 'none' }, server: { state: 'none' }, hasRelay: false });
  r = await f.setup.pcSetup();
  assert.deepEqual(r, { ok: false, error: 'noserver', text: 'Set up your server first: Welcome › This PC › Relay.' });
  assert.ok(!f.log.includes('key.create'));
  f = fake({ key: { state: 'error', detail: 'bad' } });
  assert.equal((await f.setup.pcSetup()).error, 'broken');
});

test('createSetup: after a 38-character pairing (consent, decision, server, plan, copies, on)', async () => {
  const { setup, log } = fake();
  const r = await setup.pairFinish(PC);
  assert.equal(r.ok, true);
  const order = ['ask consent', 'here sync.handoff.set {"on":false', 'pc sync.handoff.get', 'precheck', 'ask plan', 'mirrorBoth true', 'here sync.handoff.set {"on":true}', 'pc sync.handoff.set {"on":true}'].map((p) => idx(log, p));
  assert.deepEqual(order, [...order].sort((a, b) => a - b));
  assert.ok(!log.some((l) => l.startsWith('key.')), 'pcs.js setUpSync set the key already');
  const f = fake({ pcErrors: { 'sync.handoff.get': Object.assign(new Error('unknown method'), { code: 'E_NOMETHOD' }) } });
  const old = await f.setup.pairFinish(PC);
  assert.equal(old.error, 'old');
});

test('createSetup: run again while handoff is on here, the decision never turns it off', async () => {
  const on = { configured: true, on: true, terminals: true, claude: true };
  const offFirst = (log) => log.some((l) => l.startsWith('here sync.handoff.set {"on":false'));
  const runs = {
    mac: (s) => s.macFinish(PC, { code: CODE, choice: 'on' }),
    pair: (s) => s.pairFinish(PC, { choice: 'on' }),
    pc: (s) => s.pcSetup({ choice: 'on' }),
  };
  for (const [name, run] of Object.entries(runs)) {
    const f = fake({ hereGet: on });
    const r = await run(f.setup);
    assert.equal(r.ok, true, `${name}: ${JSON.stringify(r)}`);
    const i = idx(f.log, 'here sync.handoff.set {"terminals":true,"claude":true,"consent":true}');
    assert.ok(idx(f.log, 'here sync.handoff.get') < i, `${name}: read first`);
    assert.ok(!offFirst(f.log), `${name}: terminals, Claude, links and shelf stay on\n${f.log.join('\n')}`);
  }
  // A step that stops after the decision (Cancel at the plan, the server check, the copies, another
  // key) leaves handoff on: nothing turned it off.
  const stops = [{ plan: false }, { precheck: 'WINDOWS-PC does not use a relay.' }, { mirrorRes: { ok: false, why: 'x' } }, { kid: { kid: OTHER_KID, ok: true } }];
  for (const opts of stops) {
    const f = fake({ hereGet: on, ...opts });
    const r = await f.setup.macFinish(PC, { code: CODE, choice: 'on' });
    assert.equal(r.ok, false);
    assert.ok(f.log.includes('here sync.handoff.set {"terminals":true,"claude":true,"consent":true}'), JSON.stringify(opts));
    assert.ok(!offFirst(f.log), JSON.stringify(opts));
  }
  // Files only, while on: the choice is written, on stays.
  let f = fake({ hereGet: on });
  await f.setup.pairFinish(PC, { choice: 'files' });
  assert.ok(f.log.includes('here sync.handoff.set {"terminals":false,"claude":false,"consent":true}'));
  assert.ok(!offFirst(f.log));
  // Off here, or the state not known: the first decision as before.
  f = fake({ hereGet: { configured: true, on: false } });
  await f.setup.pairFinish(PC, { choice: 'on' });
  assert.ok(f.log.includes('here sync.handoff.set {"on":false,"terminals":true,"claude":true,"consent":true}'));
  f = fake({ hereErrors: { 'sync.handoff.get': Object.assign(new Error('timed out'), { code: 'E_TIMEOUT' }) } });
  assert.equal((await f.setup.pairFinish(PC, { choice: 'on' })).ok, true);
  assert.ok(f.log.includes('here sync.handoff.set {"on":false,"terminals":true,"claude":true,"consent":true}'));
});

test('createSetup: a window of another PC opens the setup in a window of this computer', async () => {
  const { setup, log, store } = fake();
  await setup.askLocal(PC);
  assert.deepEqual(store.get(SETUP_KEY), { pc: 'm-pc', at: NOW });
  assert.deepEqual(log, ['invoke window_open {"machineId":"local","ws":null}']);
  assert.equal(takeSetupFlag(store, NOW + 1000), 'm-pc');
  await assert.rejects(createSetup({ store: memStore(), now: () => NOW }).askLocal(PC), /window of this computer/);
});

test('handoff.js imports nothing but ./sync.js, and has no DOM or network', () => {
  const src = fs.readFileSync(new URL('../../web/js/wb/handoff.js', import.meta.url), 'utf8');
  const imports = [...src.matchAll(/^\s*import\s+(?:[\s\S]*?\s+from\s+)?['"]([^'"]+)['"]/gm)].map((m) => m[1]);
  assert.deepEqual(imports, ['./sync.js']);
  assert.doesNotMatch(src, /\bimport\(/);
  assert.doesNotMatch(src, /\bdocument\.|\bwindow\.|localStorage|\bfetch\(|new WebSocket|innerHTML/);
  // routes.js stays import-free (it is in sw.js CORE through sync.js)
  const routes = fs.readFileSync(new URL('../../web/js/routes.js', import.meta.url), 'utf8');
  assert.doesNotMatch(routes, /^\s*import\s/m);
  // handoff-ui.js renders remote strings as text only
  const ui = fs.readFileSync(new URL('../../web/js/wb/handoff-ui.js', import.meta.url), 'utf8');
  assert.doesNotMatch(ui, /innerHTML|insertAdjacentHTML|outerHTML/);
  assert.doesNotMatch(ui, /<form|'form'/, 'no form around the code field');
});
