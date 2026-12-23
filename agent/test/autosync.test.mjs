// Auto-sync helpers of the desktop workbench (web/js/wb/sync.js, used by autosync.js: Continue on
// this Mac and the sync status item), run in Node: the status texts, the link of a PC's repository,
// the clone folder name, the address shown without a user name or password, and the checks before
// Continue starts. No DOM, no agent, nothing on the network.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  autoStatusText, autoStatusTip, pickLinkFor, cloneTargetName, stripUserinfo, continueProblem, filesText, peerName,
} from '../../web/js/wb/sync.js';

const PC = '01PCENGINE0000000000000000';
const MAC = '01MACENGINE000000000000000';
const peer = { machineId: PC, name: 'WINDOWS-PC', ws: '0123456789abcdef' };
const link = (over = {}) => ({ ws: 'fedcba9876543210', root: '/Users/me/src/my-repo', tags: ['t1', 't2'], peer, on: true, state: 'idle', ...over });

test('autosync: the status item text per state', () => {
  const now = Date.UTC(2026, 11, 24, 12, 0, 0);
  assert.equal(autoStatusText(link({ lastUp: now - 5000 }), now), '$(sync) Synced with WINDOWS-PC · just now');
  assert.equal(autoStatusText(link({ lastUp: now - 20 * 60000, lastGet: now - 3 * 60000 }), now), '$(sync) Synced with WINDOWS-PC · 3 min ago');
  assert.equal(autoStatusText(link(), now), '$(sync) Synced with WINDOWS-PC', 'nothing synced yet: no time');
  assert.equal(autoStatusText(link({ state: 'uploading' }), now), '$(sync~spin) Syncing with WINDOWS-PC…');
  assert.equal(autoStatusText(link({ state: 'getting' }), now), '$(sync~spin) Syncing with WINDOWS-PC…');
  assert.equal(autoStatusText(link({ state: 'conflict', conflicts: ['/a/x.js', '/a/y.js'] }), now), '$(warning) Sync paused: 2 conflicts');
  assert.equal(autoStatusText(link({ state: 'conflict', conflicts: ['/a/x.js'] }), now), '$(warning) Sync paused: 1 conflict');
  assert.equal(autoStatusText(link({ state: 'held', held: ['C:\\src\\my-repo\\app.js'] }), now), '$(circle-slash) Sync waiting: unsaved app.js');
  assert.equal(autoStatusText(link({ state: 'branch', detail: 'feature-x' }), now), '$(git-branch) Sync paused: WINDOWS-PC is on feature-x');
  assert.equal(autoStatusText(link({ state: 'offline' }), now), '$(cloud-offline) Sync waiting for the server');
  assert.equal(autoStatusText(link({ state: 'noserver' }), now), '$(cloud-offline) Sync waiting for the server');
  assert.equal(autoStatusText(link({ state: 'error', detail: 'the folder is gone' }), now), '$(error) Sync failed');
  assert.equal(autoStatusText(null, now), '$(sync) Synced with the other computer');
});

test('autosync: tooltips, peer names and file lists', () => {
  assert.equal(autoStatusTip(link({ state: 'error', detail: 'the folder is gone' })), 'the folder is gone');
  assert.equal(autoStatusTip(link()),
    "Auto-sync is on: what you save here goes to WINDOWS-PC, and WINDOWS-PC's changes come here when it is safe. Click for options.");
  assert.equal(peerName(link({ peer: { machineId: PC, name: '  ' } })), 'the other computer');
  assert.equal(filesText(['/a/app.js']), 'app.js');
  assert.equal(filesText(['/a/app.js', '/a/b.js']), 'app.js and 1 other file');
  assert.equal(filesText(['C:\\a\\app.js', '/a/b.js', '/a/c.js']), 'app.js and 2 other files');
  assert.equal(filesText([]), 'a file');
});

test('autosync: the link of the PC\'s repository is reused', () => {
  const mine = link();
  const other = link({ ws: '1111111111111111', peer: { machineId: MAC, name: 'MACBOOK' } });
  const list = [other, mine];
  assert.equal(pickLinkFor(list, PC, ['t2', 'zz']), mine);
  assert.equal(pickLinkFor(list, PC, ['zz']), null, 'another repository');
  assert.equal(pickLinkFor(list, '01OTHER0000000000000000000', ['t1']), null, 'another PC');
  assert.equal(pickLinkFor(list, null, ['t1']), null);
  assert.equal(pickLinkFor(list, PC, []), null);
  assert.equal(pickLinkFor(null, PC, ['t1']), null);
  assert.equal(pickLinkFor([{ peer: { machineId: PC }, tags: ['t1'] }], PC, ['t1']), null, 'a link without ws');
});

test('autosync: the clone folder is named after the address', () => {
  assert.equal(cloneTargetName('https://github.com/o/my-repo.git'), 'my-repo');
  assert.equal(cloneTargetName('https://github.com/o/my-repo/'), 'my-repo');
  assert.equal(cloneTargetName('git@github.com:o/Repo.GIT'), 'Repo');
  assert.equal(cloneTargetName('host:repo'), 'repo');
  assert.equal(cloneTargetName('https://h/o/.git'), '');
  assert.equal(cloneTargetName(''), '');
});

test('autosync: addresses are shown without a user name or password', () => {
  assert.equal(stripUserinfo('https://u:secret@h/o/r.git'), 'https://h/o/r.git');
  assert.equal(stripUserinfo('ssh://git@h:22/o/r.git'), 'ssh://h:22/o/r.git');
  assert.equal(stripUserinfo('https://h/a@b/r.git'), 'https://h/a@b/r.git');
  assert.equal(stripUserinfo('git@h:o/r.git'), 'git@h:o/r.git');
  assert.equal(stripUserinfo('/srv/r.git'), '/srv/r.git');
});

test('autosync: what stops Continue on This Mac, in order', () => {
  const all = ['fs', 'git', 'sync', 'syncAuto', 'gitClone'];
  const base = { pcFeatures: all, localFeatures: all, pcName: 'WINDOWS-PC', here: 'This Mac' };
  const repo = { root: 'C:\\src\\my-repo', tags: ['t1'], remote: { name: 'origin', url: 'https://h/o/my-repo.git' } };
  const pcStatus = { available: true, key: { state: 'set', kid: 'aaaa' }, repos: [repo] };
  const localKey = { state: 'set', kid: 'aaaa' };
  assert.equal(continueProblem({ ...base, pcFeatures: ['sync'] }).text, 'WINDOWS-PC runs an older TermPocket: update it.');
  assert.equal(continueProblem({ ...base, localFeatures: ['sync', 'syncAuto'] }).text, 'Update TermPocket on this Mac.');
  assert.equal(continueProblem({ ...base, localFeatures: [], here: 'This PC' }).text, 'Update TermPocket on this PC.');
  assert.equal(continueProblem(base), null, 'only the features before sync.status');
  assert.equal(continueProblem({ ...base, pcStatus, localKey: { state: 'none' } }).code, 'nokey');
  assert.equal(continueProblem({ ...base, pcStatus: { ...pcStatus, key: { state: 'none' } }, localKey }).text,
    'Continue on This Mac uses Upload/Get. Turn it on in Welcome › Upload/Get on both computers.');
  assert.equal(continueProblem({ ...base, pcStatus, localKey: { state: 'set', kid: 'bbbb' } }).text,
    "This Mac and WINDOWS-PC use different sync keys. Enter WINDOWS-PC's sync code here (Welcome › Upload/Get).");
  assert.equal(continueProblem({ ...base, pcStatus: { ...pcStatus, repos: [] }, localKey }).text,
    'Continue on This Mac works for folders in a Git repository.');
  assert.equal(continueProblem({ ...base, pcStatus, localKey }), null);
  assert.equal(continueProblem({ ...base, pcStatus, localKey, repo }), null);
  const bare = { ...repo, remote: null };
  assert.equal(continueProblem({ ...base, pcStatus, localKey, repo: bare }).text,
    "my-repo has no remote on WINDOWS-PC. Publish it first (Source Control › Publish to GitHub…), or keep working in WINDOWS-PC's folder.");
});
