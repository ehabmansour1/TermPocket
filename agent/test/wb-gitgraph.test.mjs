// Source Control's commit graph (web/js/wb/gitgraph.js, a port of VS Code's scmHistory.ts): the
// swimlanes of each row, VS Code's colours, the Incoming / Outgoing Changes rows, the SVG shapes,
// the ref labels, the reference filter and relative dates. Pure functions, run in Node.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  toViewModels, graphShapes, placeholderShapes, historyItemOf, referencesOf, graphColorMap, badgesOf, compareRefs,
  historyItemIndex, filterLabel, normalizeFilter, shortRefName, laneColor, ago, commitTooltip,
  changesQuery, changedFiles, rangeRef, parseRangeRef, shortRev, CHANGE_TITLES,
  INCOMING_ID, OUTGOING_ID, COLORS, COLOR_REGISTRY, SWIMLANE_HEIGHT, SWIMLANE_WIDTH,
} from '../../web/js/wb/gitgraph.js';

const ICON = { 'refs/heads/': 'git-branch', 'refs/remotes/': 'cloud', 'refs/tags/': 'tag' };
const iconOf = (id) => Object.entries(ICON).find(([p]) => id.startsWith(p))?.[1] || 'target';
/** A history item: id, parents, ref ids. */
const it = (id, parents = [], refs = []) => ({
  id, parentIds: parents, subject: `subject ${id}`, author: 'Ann', references: refs.map((r) => ({ id: r, name: shortRefName(r), icon: iconOf(r) })),
});
const lanes = (list) => list.map((n) => `${n.id}:${n.color}`);
const row = (vm) => [vm.kind, vm.historyItem.id, lanes(vm.inputSwimlanes), lanes(vm.outputSwimlanes)];
const paths = (vm) => graphShapes(vm).paths.map((p) => [p.color, p.d]);

const MAIN = { id: 'refs/heads/main', name: 'main' };
const ORIGIN = { id: 'refs/remotes/origin/main', name: 'origin/main' };

test('gitgraph: VS Code constants and colours', () => {
  assert.equal(SWIMLANE_HEIGHT, 22);
  assert.equal(SWIMLANE_WIDTH, 11);
  assert.equal(laneColor('ref'), '#59a4f9');
  assert.equal(laneColor('remote'), '#b180d7');
  assert.equal(laneColor('base'), '#ea5c00');
  assert.deepEqual(COLOR_REGISTRY.map(laneColor), ['#ffb000', '#dc267f', '#994f00', '#40b0a6', '#b66dff']);
  assert.equal(laneColor('nonsense'), COLORS.ref);
});

test('gitgraph: a straight history on the current branch', () => {
  const currentRef = { ...MAIN, revision: 'c' };
  const colorMap = graphColorMap({ currentRef, refs: [currentRef] });
  const vms = toViewModels([it('c', ['b'], ['refs/heads/main']), it('b', ['a']), it('a')], { colorMap, currentRef });
  assert.deepEqual(vms.map(row), [
    ['HEAD', 'c', [], ['b:ref']],
    ['node', 'b', ['b:ref'], ['a:ref']],
    ['node', 'a', ['a:ref'], []],
  ]);
  assert.deepEqual(paths(vms[0]), [['ref', 'M 11 11 V 22']], 'nothing above the newest commit');
  assert.deepEqual(paths(vms[1]), [['ref', 'M 11 0 V 11'], ['ref', 'M 11 11 V 22']]);
  assert.deepEqual(paths(vms[2]), [['ref', 'M 11 0 V 11']], 'the root commit ends the lane');
  // HEAD: a ring (a 7 px circle with a 4 px hole), other commits a 5 px circle; both with a 2 px stroke
  // of the background (lines stop short of them).
  const head = graphShapes(vms[0]);
  assert.deepEqual(head.circles, [
    { cx: 11, cy: 11, r: 7, strokeWidth: 2, fill: 'ref' },
    { cx: 11, cy: 11, r: 2, strokeWidth: 4, fill: null },
  ]);
  assert.equal(head.width, 22);
  assert.deepEqual(graphShapes(vms[1]).circles, [{ cx: 11, cy: 11, r: 5, strokeWidth: 2, fill: 'ref' }]);
});

test('gitgraph: a merge opens a lane with a curve, the branch point closes it with one', () => {
  // m merges s into b; both come from a. No coloured refs: the lanes take the palette in turn.
  const vms = toViewModels([it('m', ['b', 's']), it('b', ['a']), it('s', ['a']), it('a')]);
  assert.deepEqual(vms.map(row), [
    ['node', 'm', [], ['b:lane1', 's:lane2']],
    ['node', 'b', ['b:lane1', 's:lane2'], ['a:lane1', 's:lane2']],
    ['node', 's', ['a:lane1', 's:lane2'], ['a:lane1', 'a:lane2']],
    ['node', 'a', ['a:lane1', 'a:lane2'], []],
  ]);
  assert.deepEqual(paths(vms[0]), [
    ['lane2', 'M 11 11 A 11 11 0 0 1 22 22 M 11 11 H 11'],
    ['lane1', 'M 11 11 V 22'],
  ]);
  // A merge commit: a circle with a dot in it.
  assert.deepEqual(graphShapes(vms[0]).circles, [
    { cx: 11, cy: 11, r: 6, strokeWidth: 2, fill: 'lane1' },
    { cx: 11, cy: 11, r: 3, strokeWidth: 2, fill: 'lane1' },
  ]);
  assert.equal(graphShapes(vms[0]).width, 33);
  assert.deepEqual(paths(vms[1]), [['lane2', 'M 22 0 V 22'], ['lane1', 'M 11 0 V 11'], ['lane1', 'M 11 11 V 22']]);
  assert.equal(historyItemIndex(vms[2]), 1);
  assert.deepEqual(paths(vms[2]), [['lane1', 'M 11 0 V 22'], ['lane2', 'M 22 0 V 11'], ['lane2', 'M 22 11 V 22']]);
  assert.deepEqual(graphShapes(vms[2]).circles[0].cx, 22);
  // Both lanes end in a: the side lane comes in with a quarter circle.
  assert.deepEqual(paths(vms[3]), [['lane2', 'M 22 0 A 11 11 0 0 1 11 11 H 11'], ['lane1', 'M 11 0 V 11']]);
  assert.equal(graphShapes(vms[3]).width, 33);
});

test('gitgraph: a lane moving left bends with two 5 px arcs', () => {
  // x and y are tips; x's lane ends at the root commit a, y's lane moves into its column.
  const vms = toViewModels([it('x', ['a']), it('y', ['b']), it('a'), it('b')]);
  assert.deepEqual(vms.map(row), [
    ['node', 'x', [], ['a:lane1']],
    ['node', 'y', ['a:lane1'], ['a:lane1', 'b:lane2']],
    ['node', 'a', ['a:lane1', 'b:lane2'], ['b:lane2']],
    ['node', 'b', ['b:lane2'], []],
  ]);
  assert.deepEqual(paths(vms[2]), [
    ['lane2', 'M 22 0 V 6 A 5 5 0 0 1 17 11 H 16 A 5 5 0 0 0 11 16 V 22'],
    ['lane1', 'M 11 0 V 11'],
  ]);
  assert.equal(graphShapes(vms[2]).circles[0].fill, 'lane1', 'a root commit keeps the colour of its own lane');
});

test('gitgraph: a merge parent already waited for gets a lane of its own in that lane\'s colour', () => {
  // t waits for p; m merges p too. As in VS Code, m's second parent opens a new lane on the right
  // (with the colour of the lane already waiting for p) and the lanes meet again at p.
  const vms = toViewModels([it('t', ['p']), it('m', ['k', 'p']), it('k', ['p']), it('p')]);
  assert.deepEqual(vms.map(row), [
    ['node', 't', [], ['p:lane1']],
    ['node', 'm', ['p:lane1'], ['p:lane1', 'k:lane2', 'p:lane1']],
    ['node', 'k', ['p:lane1', 'k:lane2', 'p:lane1'], ['p:lane1', 'p:lane2', 'p:lane1']],
    ['node', 'p', ['p:lane1', 'p:lane2', 'p:lane1'], []],
  ]);
  assert.deepEqual(paths(vms[1]), [
    ['lane1', 'M 11 0 V 22'],
    ['lane1', 'M 22 11 A 11 11 0 0 1 33 22 M 22 11 H 22'],
    ['lane2', 'M 22 11 V 22'],
  ]);
  assert.deepEqual(paths(vms[3]), [
    ['lane2', 'M 22 0 A 11 11 0 0 1 11 11 H 11'],
    ['lane1', 'M 33 0 A 11 11 0 0 1 22 11 H 11'],
    ['lane1', 'M 11 0 V 11'],
  ]);
});

test('gitgraph: refs colour their lanes: current blue, upstream purple, base orange', () => {
  const currentRef = { ...MAIN, revision: 'h' };
  const remoteRef = { ...ORIGIN, revision: 'u' };
  const baseRef = { id: 'refs/remotes/origin/dev', name: 'origin/dev', revision: 'd' };
  const colorMap = graphColorMap({ currentRef, remoteRef, baseRef, refs: [currentRef, remoteRef, baseRef] });
  assert.deepEqual([...colorMap], [[MAIN.id, 'ref'], [ORIGIN.id, 'remote'], ['refs/remotes/origin/dev', 'base']]);
  const vms = toViewModels([
    it('u', ['h'], [ORIGIN.id]), it('h', ['d'], [MAIN.id, 'refs/heads/other']), it('d', ['a'], ['refs/remotes/origin/dev']), it('a'),
  ], { colorMap, currentRef, remoteRef, baseRef });
  assert.deepEqual(vms.map(row), [
    ['node', 'u', [], ['h:remote']],
    ['HEAD', 'h', ['h:remote'], ['d:ref']],
    ['node', 'd', ['d:ref'], ['a:base']],
    ['node', 'a', ['a:base'], []],
  ]);
  // A ref outside the filter has no colour (and no label).
  assert.deepEqual(vms[1].historyItem.references.map((r) => [r.id, r.color]), [[MAIN.id, 'ref'], ['refs/heads/other', undefined]]);
  assert.deepEqual(badgesOf(vms[1].historyItem.references).map((b) => [b.name, b.description]), [['main', true]]);
  // A ref of the filter without a colour of its own ("All", chosen refs) takes its lane's.
  const map2 = graphColorMap({ currentRef, refs: [{ id: 'refs/tags/v1' }] });
  const vms2 = toViewModels([it('x', ['y'], ['refs/tags/v1']), it('y')], { colorMap: map2, currentRef });
  assert.deepEqual(vms2[0].historyItem.references.map((r) => r.color), ['lane1']);
});

test('gitgraph: Incoming Changes and Outgoing Changes rows', () => {
  // HEAD L and its upstream R both come from the merge base B.
  const currentRef = { ...MAIN, revision: 'L' };
  const remoteRef = { ...ORIGIN, revision: 'R' };
  const colorMap = graphColorMap({ currentRef, remoteRef, refs: [currentRef, remoteRef] });
  const items = [it('R', ['B'], [ORIGIN.id]), it('L', ['B'], [MAIN.id]), it('B', ['A']), it('A')];
  const opts = { colorMap, currentRef, remoteRef, addIncoming: true, addOutgoing: true, mergeBase: 'B' };
  const vms = toViewModels(items, opts);
  const IN = INCOMING_ID;
  assert.deepEqual(vms.map(row), [
    ['node', 'R', [], ['B:remote']],
    ['outgoing-changes', OUTGOING_ID, [`${IN}:remote`], [`${IN}:remote`, 'L:ref']],
    ['HEAD', 'L', [`${IN}:remote`, 'L:ref'], [`${IN}:remote`, 'B:ref']],
    ['incoming-changes', IN, [`${IN}:remote`, 'B:ref'], ['B:remote', 'B:ref']],
    ['node', 'B', ['B:remote', 'B:ref'], ['A:remote']],
    ['node', 'A', ['A:remote'], []],
  ]);
  const incoming = vms[3];
  assert.equal(incoming.historyItem.subject, 'Incoming Changes');
  assert.equal(incoming.historyItem.author, 'origin/main');
  assert.deepEqual(incoming.historyItem.parentIds, ['B']);
  assert.deepEqual(paths(incoming), [['ref', 'M 22 0 V 22'], ['remote', 'M 11 0 V 11'], ['remote', 'M 11 11 V 22']]);
  // A dashed hollow circle: the 7 px circle and a 5 px one are covered by the background, the dashed one is drawn.
  assert.deepEqual(graphShapes(incoming).circles, [
    { cx: 11, cy: 11, r: 7, strokeWidth: 2, fill: 'remote' },
    { cx: 11, cy: 11, r: 5, strokeWidth: 3, fill: null },
    { cx: 11, cy: 11, r: 5, strokeWidth: 1, fill: null, stroke: 'remote', dash: '4,2' },
  ]);
  const outgoing = vms[1];
  assert.equal(outgoing.historyItem.subject, 'Outgoing Changes');
  assert.equal(outgoing.historyItem.author, 'main');
  assert.deepEqual(paths(outgoing), [['remote', 'M 11 0 V 22'], ['ref', 'M 22 11 V 22']]);
  assert.equal(graphShapes(outgoing).circles[2].stroke, 'ref');
  assert.deepEqual(paths(vms[2]), [['remote', 'M 11 0 V 22'], ['ref', 'M 22 0 V 11'], ['ref', 'M 22 11 V 22']]);
  assert.deepEqual(paths(vms[4]), [['ref', 'M 22 0 A 11 11 0 0 1 11 11 H 11'], ['remote', 'M 11 0 V 11'], ['remote', 'M 11 11 V 22']]);

  // Off (the upstream / HEAD not in the filter), or nothing to show.
  assert.deepEqual(toViewModels(items, { ...opts, addIncoming: false, addOutgoing: false }).map((v) => v.kind), ['node', 'HEAD', 'node', 'node']);
  assert.equal(toViewModels(items, { ...opts, mergeBase: null }).length, 4, 'no merge base: no rows');
  const same = toViewModels(items, { ...opts, remoteRef: { ...ORIGIN, revision: 'L' } });
  assert.equal(same.length, 4, 'HEAD is its upstream');
  // HEAD ahead only (the upstream is the merge base): Outgoing Changes, no Incoming Changes.
  const ahead = toViewModels([it('L', ['B'], [MAIN.id]), it('B', ['A'], [ORIGIN.id]), it('A')], {
    ...opts, remoteRef: { ...ORIGIN, revision: 'B' },
  });
  assert.deepEqual(ahead.map((v) => v.kind), ['outgoing-changes', 'HEAD', 'node', 'node']);
  // Behind only (HEAD is the merge base): Incoming Changes right above it.
  const behind = toViewModels([it('R', ['B'], [ORIGIN.id]), it('B', ['A'], [MAIN.id]), it('A')], {
    ...opts, currentRef: { ...MAIN, revision: 'B' },
  });
  assert.deepEqual(behind.map((v) => [v.kind, v.historyItem.id]), [['node', 'R'], ['incoming-changes', IN], ['HEAD', 'B'], ['node', 'A']]);
  assert.deepEqual(lanes(behind[1].inputSwimlanes), [`${IN}:remote`]);
  // The merge base not loaded yet: no Incoming Changes row.
  const partial = toViewModels(items.slice(0, 2), opts);
  assert.deepEqual(partial.map((v) => v.kind), ['node', 'outgoing-changes', 'HEAD']);
  // Already merged (the row above the merge base merges it, microsoft/vscode#276064): no row.
  const merged = toViewModels([it('R', ['B'], [ORIGIN.id]), it('M', ['X', 'B'], [MAIN.id]), it('B', ['A']), it('X', ['A']), it('A')], {
    ...opts, currentRef: { ...MAIN, revision: 'M' },
  });
  assert.ok(!merged.some((v) => v.kind === 'incoming-changes'));
});

test('gitgraph: the ref order and the labels of a row', () => {
  const currentRef = { ...MAIN };
  const remoteRef = { ...ORIGIN };
  const refs = [
    { id: 'refs/tags/v1', name: 'v1', icon: 'tag', color: 'lane1' },
    { id: ORIGIN.id, name: 'origin/main', icon: 'cloud', color: 'remote' },
    { id: 'refs/heads/x', name: 'x', icon: 'git-branch' },
    { id: MAIN.id, name: 'main', icon: 'target', color: 'ref' },
    { id: 'refs/tags/v2', name: 'v2', icon: 'tag', color: 'lane1' },
  ];
  const sorted = refs.slice().sort((a, b) => compareRefs(a, b, currentRef, remoteRef));
  assert.deepEqual(sorted.map((r) => r.name), ['main', 'origin/main', 'v1', 'v2', 'x']);
  // The first coloured ref with its name; the others by colour and icon, icon only, with a count.
  assert.deepEqual(badgesOf(sorted).map((b) => [b.icon, b.color, b.description, b.count, b.names.join(',')]), [
    ['target', 'ref', true, 1, 'main'],
    ['cloud', 'remote', false, 1, 'origin/main'],
    ['tag', 'lane1', false, 2, 'v1,v2'],
  ]);
  // scm.graph.badges = all: uncoloured refs too.
  assert.deepEqual(badgesOf(sorted, { all: true }).map((b) => b.names.join(',')), ['main', 'origin/main', 'v1,v2', 'x']);
  // No coloured ref: no label.
  assert.deepEqual(badgesOf([{ id: 'refs/heads/x', name: 'x', icon: 'git-branch' }]), []);
  assert.deepEqual(badgesOf(null), []);
});

test('gitgraph: git.log commits as history items', () => {
  const commit = {
    hash: 'a'.repeat(40), parents: ['b'.repeat(40), null, 5], subject: 'Fix', author: 'Ann',
    refs: [
      { id: 'refs/heads/main', name: 'main', kind: 'head' }, { name: 'origin/main', kind: 'remote' },
      { id: 'HEAD', name: 'HEAD', kind: 'head' }, { name: 'v1', kind: 'tag' }, { name: 'x', kind: 'weird' }, null,
    ],
  };
  assert.deepEqual(referencesOf(commit), [
    { id: 'refs/heads/main', name: 'main', icon: 'target', kind: 'head' },
    { id: 'refs/remotes/origin/main', name: 'origin/main', icon: 'cloud', kind: 'remote' },
    { id: 'refs/tags/v1', name: 'v1', icon: 'tag', kind: 'tag' },
  ], 'a detached HEAD has no reference; an older PC\'s refs get their full names');
  const item = historyItemOf(commit);
  assert.equal(item.id, commit.hash);
  assert.deepEqual(item.parentIds, ['b'.repeat(40)]);
  assert.equal(item.commit, commit);
  assert.deepEqual(referencesOf(null), []);
});

test('gitgraph: bad input never throws', () => {
  assert.deepEqual(toViewModels(null), []);
  const vms = toViewModels([null, { id: '' }, { id: 'a', parentIds: [null, 5, 'b'] }, { id: 'b' }]);
  assert.deepEqual(vms.map((v) => v.historyItem.id), ['a', 'b']);
  assert.deepEqual(vms[0].historyItem.parentIds, ['b']);
  const ph = placeholderShapes([{ id: 'a', color: 'lane1' }, { id: 'b', color: 'ref' }]);
  assert.equal(ph.width, 33);
  assert.deepEqual(ph.paths, [{ d: 'M 11 0 V 22', color: 'lane1' }, { d: 'M 22 0 V 22', color: 'ref' }]);
  assert.deepEqual(placeholderShapes(null).paths, []);
});

test('gitgraph: the reference filter and its button', () => {
  assert.equal(normalizeFilter(undefined), 'auto');
  assert.equal(normalizeFilter('all'), 'all');
  assert.equal(normalizeFilter([]), 'auto');
  assert.deepEqual(normalizeFilter(['refs/heads/a', 'refs/heads/a', 3, '']), ['refs/heads/a']);
  assert.deepEqual(filterLabel('auto', ['main', 'origin/main']), { label: 'Auto', title: 'main, origin/main' });
  assert.deepEqual(filterLabel('all'), { label: 'All', title: 'All history item references' });
  assert.deepEqual(filterLabel(['refs/heads/feat']), { label: 'feat', title: 'feat' });
  assert.deepEqual(filterLabel(['refs/heads/a', 'refs/tags/v1']), { label: '2 Items', title: 'a, v1' });
  assert.equal(shortRefName('refs/remotes/origin/x'), 'origin/x');
});

test('gitgraph: relative dates and the tooltip', () => {
  const now = Date.UTC(2026, 0, 31, 12, 0, 0);
  const s = now / 1000;
  assert.equal(ago(s - 10, now), 'now');
  assert.equal(ago(s - 60, now), '1 minute ago');
  assert.equal(ago(s - 3 * 3600, now), '3 hours ago');
  assert.equal(ago(s - 2 * 86400, now), '2 days ago');
  assert.equal(ago(s - 14 * 86400, now), '2 weeks ago');
  assert.equal(ago(s - 90 * 86400, now), '3 months ago');
  assert.equal(ago(s - 800 * 86400, now), '2 years ago');
  assert.equal(ago(0, now), '');
  const tip = commitTooltip({
    hash: 'a'.repeat(40), subject: 'Fix it', author: 'Ann', email: 'ann@example.com', date: s - 60,
    refs: [{ name: 'main', kind: 'head' }],
  }, now);
  const rows = tip.split('\n');
  assert.equal(rows[0], 'Fix it');
  assert.equal(rows[1], '');
  assert.equal(rows[2], 'Ann <ann@example.com>');
  assert.match(rows[3], /\(1 minute ago\)$/);
  assert.equal(rows[4], `Commit ${'a'.repeat(40)}`);
  assert.equal(rows[5], 'main');
  assert.equal(commitTooltip(null), '');
});

test('gitgraph: what a row\'s files are and the sides of their diffs', () => {
  const [A, B, C, D] = ['a', 'b', 'c', 'd'].map((x) => x.repeat(40));
  const ends = { mergeBase: B, upstream: C, head: D };
  // A commit: against its first parent (a merge too; a root commit's parent side is just missing).
  assert.deepEqual(changesQuery({ kind: 'node', historyItem: { id: A, parentIds: [B, C] } }, ends),
    { key: A, hash: A, left: `${A}^`, right: A });
  assert.deepEqual(changesQuery({ kind: 'HEAD', historyItem: { id: D, parentIds: [] } }, ends).left, `${D}^`);
  // Incoming: merge base → upstream; Outgoing: merge base → HEAD.
  assert.deepEqual(changesQuery({ kind: 'incoming-changes', historyItem: { id: INCOMING_ID } }, ends),
    { key: `${B}..${C}`, hash: C, base: B, left: B, right: C });
  assert.deepEqual(changesQuery({ kind: 'outgoing-changes', historyItem: { id: OUTGOING_ID } }, ends),
    { key: `${B}..${D}`, hash: D, base: B, left: B, right: D });
  // Nothing to list: no merge base, the same ends, an id that is not a commit, no row.
  assert.equal(changesQuery({ kind: 'incoming-changes', historyItem: { id: INCOMING_ID } }, { upstream: C }), null);
  assert.equal(changesQuery({ kind: 'outgoing-changes', historyItem: { id: OUTGOING_ID } }, { mergeBase: D, head: D }), null);
  assert.equal(changesQuery({ kind: 'node', historyItem: { id: 'c' } }, ends), null);
  assert.equal(changesQuery(null), null);
  // SHA-256 repositories.
  const long = 'e'.repeat(64);
  assert.equal(changesQuery({ kind: 'node', historyItem: { id: long } }).right, long);
});

test('gitgraph: a git.commitChanges answer as tree rows', () => {
  const files = changedFiles({
    root: 'C:\\repo',
    files: [
      { path: 'C:\\repo\\src\\a.js', status: 'M' },
      { path: 'C:\\repo\\top.txt', status: 'A' },
      { path: 'C:\\repo\\lib\\new.js', oldPath: 'C:\\repo\\old.js', status: 'R' },
      { path: 'C:\\repo\\x', oldPath: 'C:\\repo\\x', status: 'C' },
      { path: 'C:\\repo\\odd', status: 'U' },
      { path: '', status: 'M' }, null, { status: 'D' },
    ],
    truncated: false,
  });
  assert.deepEqual(files.map((f) => [f.status, f.rel, f.dir, f.base, f.oldPath, f.oldRel]), [
    ['M', 'src\\a.js', 'src', 'a.js', '', ''],
    ['A', 'top.txt', '', 'top.txt', '', ''],
    ['R', 'lib\\new.js', 'lib', 'new.js', 'C:\\repo\\old.js', 'old.js'],
    ['C', 'x', '', 'x', '', ''],
    ['M', 'odd', '', 'odd', '', ''],
  ]);
  assert.equal(files[0].path, 'C:\\repo\\src\\a.js');
  const posix = changedFiles({ root: '/home/u/repo/', files: [{ path: '/home/u/repo/d/e/f.rs', status: 'D' }, { path: '/elsewhere/g', status: 'T' }] });
  assert.deepEqual(posix.map((f) => [f.rel, f.dir, f.base]), [['d/e/f.rs', 'd/e', 'f.rs'], ['/elsewhere/g', '/elsewhere', 'g']]);
  assert.deepEqual(changedFiles(null), []);
  assert.deepEqual(changedFiles({ files: 'nope' }), []);
  assert.deepEqual(Object.keys(CHANGE_TITLES), ['A', 'M', 'D', 'R', 'C', 'T']);
});

test('gitgraph: the diff ref of a history item\'s file', () => {
  const [A, B] = ['1a2b3c4d'.repeat(5), 'f'.repeat(40)];
  const ref = rangeRef(`${A}^`, A);
  assert.equal(ref, `range:${A}^..${A}`);
  assert.deepEqual(parseRangeRef(ref), { left: `${A}^`, right: A, oldPath: '' });
  const renamed = rangeRef(B, A, 'C:\\repo\\old name|x.js');
  assert.deepEqual(parseRangeRef(renamed), { left: B, right: A, oldPath: 'C:\\repo\\old name|x.js' });
  assert.equal(shortRev(`${A}^`), '1a2b3c4^');
  assert.equal(shortRev(A), '1a2b3c4');
  // The editor's other diff refs are not ranges.
  for (const other of ['HEAD', '~', ':0', 'disk', 'sync:abc', 'sync:abc:merged', `range:${A}`, `range:HEAD..${A}`, `range:${A}..${A}^`, null]) {
    assert.equal(parseRangeRef(other), null, String(other));
  }
});
