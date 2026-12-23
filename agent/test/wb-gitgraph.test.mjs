// Source Control's commit graph (web/js/wb/gitgraph.js): lanes, colours, line pieces, SVG paths,
// ref badges and relative dates. Pure functions, run in Node.
import test from 'node:test';
import assert from 'node:assert/strict';

import {
  computeGraph, rowPaths, badgesOf, ago, commitTooltip, laneColor, laneX, HEAD_COLOR, REMOTE_COLOR, LANE_COLORS,
} from '../../web/js/wb/gitgraph.js';

const c = (hash, ...parents) => ({ hash, parents });
const lines = (row, half) => row.lines.filter((l) => l.half === half).map((l) => [l.from, l.to]);

test('gitgraph: a straight history stays in one lane', () => {
  const { rows, width } = computeGraph([c('c', 'b'), c('b', 'a'), c('a')]);
  assert.equal(width, 1);
  assert.deepEqual(rows.map((r) => r.col), [0, 0, 0]);
  assert.deepEqual(lines(rows[0], 'top'), [], 'the newest commit has nothing above it');
  assert.deepEqual(lines(rows[0], 'bottom'), [[0, 0]]);
  assert.deepEqual(lines(rows[1], 'top'), [[0, 0]]);
  assert.deepEqual(lines(rows[1], 'bottom'), [[0, 0]]);
  assert.deepEqual(lines(rows[2], 'top'), [[0, 0]]);
  assert.deepEqual(lines(rows[2], 'bottom'), [], 'the root commit ends the lane');
  assert.ok(rows.every((r) => !r.merge));
});

test('gitgraph: a merge opens a lane on the right and the branch point closes it', () => {
  // m merges s into b; both come from a.
  const { rows, width } = computeGraph([c('m', 'b', 's'), c('b', 'a'), c('s', 'a'), c('a')]);
  assert.equal(width, 2);
  const [m, b, s, a] = rows;
  assert.equal(m.merge, true);
  assert.equal(m.col, 0);
  assert.deepEqual(lines(m, 'bottom'), [[0, 0], [0, 1]]);
  assert.equal(b.col, 0);
  assert.deepEqual(lines(b, 'top'), [[0, 0], [1, 1]]);
  assert.deepEqual(lines(b, 'bottom'), [[0, 0], [1, 1]], 'the side lane passes b');
  assert.equal(s.col, 1);
  assert.deepEqual(lines(s, 'top'), [[0, 0], [1, 1]]);
  assert.deepEqual(lines(s, 'bottom'), [[0, 0], [1, 1]]);
  assert.equal(a.col, 0);
  assert.deepEqual(lines(a, 'top'), [[0, 0], [1, 0]], 'both lanes end in a');
  assert.deepEqual(lines(a, 'bottom'), []);
  assert.equal(a.width, 2);
});

test('gitgraph: two tips get two lanes, a freed column is used again', () => {
  // x and y are tips on different branches from a; z is a new tip after both ended.
  const { rows } = computeGraph([c('x', 'a'), c('y', 'a'), c('a'), c('z', 'q')]);
  assert.deepEqual(rows.map((r) => r.col), [0, 1, 0, 0]);
  assert.deepEqual(lines(rows[2], 'top'), [[0, 0], [1, 0]]);
  // A parent outside the window: its lane runs to the bottom.
  assert.deepEqual(lines(rows[3], 'bottom'), [[0, 0]]);
});

test('gitgraph: a merge parent already waited for joins its lane', () => {
  // t (tip) waits for p; m merges p too: the line from m bends into t's lane.
  const { rows } = computeGraph([c('t', 'p'), c('m', 'k', 'p'), c('k', 'p'), c('p')]);
  const m = rows[1];
  assert.equal(m.col, 1);
  assert.deepEqual(lines(m, 'bottom'), [[0, 0], [1, 0], [1, 1]]);
  const p = rows[3];
  assert.deepEqual(lines(p, 'top'), [[0, 0], [1, 0]]);
});

test('gitgraph: HEAD and its upstream colour their lanes', () => {
  const { rows } = computeGraph([c('u', 'h'), c('h', 'a'), c('a')], { head: 'h', upstream: 'u' });
  assert.equal(rows[0].color, 'remote');
  assert.equal(rows[1].color, 'head', 'HEAD recolours the lane from its row on');
  assert.equal(rows[1].lines.find((l) => l.half === 'top').color, 'remote', 'the line above keeps its colour');
  assert.equal(rows[2].color, 'head');
  assert.equal(laneColor('head'), HEAD_COLOR);
  assert.equal(laneColor('remote'), REMOTE_COLOR);
  assert.equal(laneColor(1), LANE_COLORS[1]);
  assert.equal(laneColor(7), LANE_COLORS[2]);
  // Other lanes take the palette in turn.
  const g = computeGraph([c('x', 'a'), c('y', 'a'), c('a')]);
  assert.deepEqual(g.rows.map((r) => r.color), [0, 1, 0]);
});

test('gitgraph: bad input never throws', () => {
  assert.deepEqual(computeGraph(null), { rows: [], width: 0 });
  const { rows } = computeGraph([null, { hash: '' }, { hash: 'a', parents: [null, 5, 'b'] }, c('b')]);
  assert.deepEqual(rows.map((r) => r.hash), ['a', 'b']);
  assert.deepEqual(rowPaths(null), []);
});

test('gitgraph: SVG paths of a row', () => {
  const { rows } = computeGraph([c('m', 'b', 's'), c('b', 'a'), c('s', 'a'), c('a')]);
  const paths = rowPaths(rows[0], { lane: 10, height: 20 });
  assert.equal(paths.length, 2);
  assert.equal(paths[0].d, `M${laneX(0, 10)} 10V20`);
  assert.match(paths[1].d, /^M6 10Q16 10 16 15V20$/);
  const top = rowPaths(rows[3], { lane: 10, height: 20 });
  assert.equal(top[0].d, 'M6 0V10');
  assert.match(top[1].d, /^M16 0V5Q16 10 6 10$/);
  assert.ok(paths.every((p) => /^#[0-9a-f]{6}$/.test(p.color)));
});

test('gitgraph: ref badges', () => {
  const commit = {
    refs: [
      { name: 'v1', kind: 'tag' }, { name: 'origin/main', kind: 'remote' }, { name: 'main', kind: 'head' },
      { name: 'dev', kind: 'branch' }, { name: 'x', kind: 'weird' }, null,
    ],
  };
  const got = badgesOf(commit, { upstream: 'origin/main' });
  assert.deepEqual(got.map((b) => [b.kind, b.name, b.compact]), [
    ['head', 'main', false], ['remote', 'origin/main', true], ['tag', 'v1', false], ['branch', 'dev', false],
  ]);
  // Not on HEAD's commit: the remote branch shows its name.
  const away = badgesOf({ refs: [{ name: 'origin/main', kind: 'remote' }] }, { upstream: 'origin/main' });
  assert.equal(away[0].compact, false);
  assert.deepEqual(badgesOf(null), []);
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
