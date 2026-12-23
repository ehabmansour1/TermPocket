// Source Control › Graph: the commit graph's lanes (pure functions, no DOM, run in Node by
// agent/test/wb-gitgraph.test.mjs). computeGraph() walks the commits of git.log (newest first,
// children before their parents: --topo-order) and gives each one a column, a colour and the line
// pieces of its row; rowPaths() turns a row into SVG path data. Lanes never move sideways: a lane
// keeps its column until its commit is reached, merges add lanes on the right, a freed column is
// reused by the next new lane.

/** Colours of the lanes that are not HEAD's or its upstream's (VS Code's scmGraph.foreground1..5). */
export const LANE_COLORS = ['#ffb000', '#dc267f', '#994f00', '#40b0a6', '#b66dff'];
/** HEAD's lane (scmGraph.historyItemRefColor) and its upstream's (historyItemRemoteRefColor). */
export const HEAD_COLOR = '#59a4f9';
export const REMOTE_COLOR = '#b180d7';

export const LANE_WIDTH = 11;
export const ROW_HEIGHT = 22;

/** The CSS colour of a colour key of computeGraph(): 'head' | 'remote' | 0..4. */
export function laneColor(key) {
  if (key === 'head') return HEAD_COLOR;
  if (key === 'remote') return REMOTE_COLOR;
  const i = Number(key);
  return LANE_COLORS[(Number.isInteger(i) && i >= 0 ? i : 0) % LANE_COLORS.length];
}

/**
 * commits: [{hash, parents:[hash]}] newest first, children before parents.
 * opts: {head?: hash of HEAD, upstream?: hash of its upstream}: their lanes get 'head' / 'remote'.
 * → {rows: [{hash, col, color, width, merge, lines: [{half: 'top'|'bottom', from, to, color}]}], width}
 *   col: the dot's column; width: the columns the row uses; lines: 'top' runs from the row's top
 *   edge (column `from`) to its middle (column `to`), 'bottom' from the middle to the bottom edge.
 */
export function computeGraph(commits, opts = {}) {
  const head = opts && typeof opts.head === 'string' ? opts.head : null;
  const upstream = opts && typeof opts.upstream === 'string' ? opts.upstream : null;
  const lanes = []; // per column: the hash the lane is waiting for, or null
  const colors = []; // per column: the lane's colour key
  let fresh = 0;
  const nextColor = () => { const c = fresh % LANE_COLORS.length; fresh++; return c; };
  const freeColumn = (avoid) => {
    for (let i = 0; i < lanes.length; i++) if (lanes[i] == null && i !== avoid) return i;
    return lanes.length;
  };
  const rows = [];
  let width = 0;
  for (const c of Array.isArray(commits) ? commits : []) {
    if (!c || typeof c.hash !== 'string' || !c.hash) continue;
    const parents = (Array.isArray(c.parents) ? c.parents : []).filter((p) => typeof p === 'string' && p);
    const special = c.hash === head ? 'head' : c.hash === upstream ? 'remote' : null;
    const before = lanes.slice();
    const beforeColors = colors.slice();
    let col = lanes.indexOf(c.hash);
    if (col < 0) {
      // A tip: nothing above leads to it.
      col = freeColumn(-1);
      lanes[col] = c.hash;
      colors[col] = special || nextColor();
    } else if (special) {
      colors[col] = special;
    }
    const lines = [];
    for (let i = 0; i < before.length; i++) {
      if (before[i] == null) continue;
      lines.push({ half: 'top', from: i, to: before[i] === c.hash ? col : i, color: beforeColors[i] });
    }
    // The other lanes that were waiting for this commit end in its dot.
    for (let i = 0; i < lanes.length; i++) if (i !== col && lanes[i] === c.hash) lanes[i] = null;
    const color = colors[col];
    lanes[col] = parents.length ? parents[0] : null;
    const targets = new Map(); // column → colour of the line from the dot down to it
    if (parents.length) targets.set(col, color);
    for (const p of parents.slice(1)) {
      let j = lanes.indexOf(p);
      if (j < 0) {
        j = freeColumn(col);
        lanes[j] = p;
        colors[j] = nextColor();
      }
      if (!targets.has(j)) targets.set(j, colors[j]);
    }
    for (let j = 0; j < lanes.length; j++) {
      if (lanes[j] == null) continue;
      const passing = j !== col && before[j] != null && before[j] !== c.hash;
      if (passing) lines.push({ half: 'bottom', from: j, to: j, color: colors[j] });
      if (targets.has(j)) lines.push({ half: 'bottom', from: col, to: j, color: targets.get(j) });
    }
    let used = col + 1;
    for (const l of lines) used = Math.max(used, l.from + 1, l.to + 1);
    while (lanes.length && lanes[lanes.length - 1] == null) { lanes.pop(); colors.pop(); }
    width = Math.max(width, used);
    rows.push({ hash: c.hash, col, color, width: used, merge: parents.length > 1, lines });
  }
  return { rows, width };
}

/** The x of a column's centre. */
export const laneX = (col, lane = LANE_WIDTH) => Math.round(col * lane + lane / 2 + 1);

/**
 * SVG path data of a row's lines → [{d, color}] (colour: a CSS colour). A line that changes column
 * bends near the dot: into it from above, out of it below.
 */
export function rowPaths(row, { lane = LANE_WIDTH, height = ROW_HEIGHT } = {}) {
  const mid = height / 2;
  const out = [];
  for (const l of row && Array.isArray(row.lines) ? row.lines : []) {
    const x1 = laneX(l.from, lane);
    const x2 = laneX(l.to, lane);
    let d;
    if (l.half === 'top') {
      d = x1 === x2 ? `M${x1} 0V${mid}` : `M${x1} 0V${mid - lane / 2}Q${x1} ${mid} ${x2} ${mid}`;
    } else {
      d = x1 === x2 ? `M${x1} ${mid}V${height}` : `M${x1} ${mid}Q${x2} ${mid} ${x2} ${mid + lane / 2}V${height}`;
    }
    out.push({ d, color: laneColor(l.color) });
  }
  return out;
}

/**
 * The ref badges of a commit, in VS Code's order: HEAD's branch, then remote branches, then
 * tags, then other branches. A remote branch that is the upstream and sits on HEAD's commit shows
 * as an icon only (`compact`).
 * → [{name, kind: 'head'|'remote'|'tag'|'branch', compact}]
 */
export function badgesOf(commit, { upstream = null } = {}) {
  const refs = commit && Array.isArray(commit.refs) ? commit.refs : [];
  const order = { head: 0, remote: 1, tag: 2, branch: 3 };
  const list = refs
    .filter((r) => r && typeof r.name === 'string' && r.name && Object.hasOwn(order, r.kind))
    .map((r) => ({ name: r.name, kind: r.kind, compact: false }));
  const onHead = list.some((r) => r.kind === 'head');
  for (const r of list) if (r.kind === 'remote' && onHead && upstream && r.name === upstream) r.compact = true;
  return list.sort((a, b) => order[a.kind] - order[b.kind]);
}

/** "5 minutes ago" for a unix time in seconds (VS Code's fromNow); '' for none. */
export function ago(seconds, nowMs = Date.now()) {
  const t = Number(seconds);
  if (!Number.isFinite(t) || t <= 0) return '';
  const s = Math.max(0, Math.round(nowMs / 1000 - t));
  const unit = (n, one) => `${n} ${one}${n === 1 ? '' : 's'} ago`;
  if (s < 60) return 'now';
  if (s < 3600) return unit(Math.floor(s / 60), 'minute');
  if (s < 86400) return unit(Math.floor(s / 3600), 'hour');
  if (s < 7 * 86400) return unit(Math.floor(s / 86400), 'day');
  if (s < 30 * 86400) return unit(Math.floor(s / (7 * 86400)), 'week');
  if (s < 365 * 86400) return unit(Math.floor(s / (30 * 86400)), 'month');
  return unit(Math.floor(s / (365 * 86400)), 'year');
}

/** The hover text of a commit: subject, author, date, hash, refs. */
export function commitTooltip(commit, nowMs = Date.now()) {
  if (!commit) return '';
  const when = Number(commit.date) > 0 ? new Date(Number(commit.date) * 1000) : null;
  const date = when ? `${when.toLocaleString()} (${ago(commit.date, nowMs)})` : '';
  const who = [commit.author, commit.email ? `<${commit.email}>` : ''].filter(Boolean).join(' ');
  const refs = (Array.isArray(commit.refs) ? commit.refs : []).map((r) => r && r.name).filter(Boolean);
  return [
    String(commit.subject || ''),
    '',
    who,
    date,
    `Commit ${String(commit.hash || '')}`,
    refs.length ? refs.join(', ') : '',
  ].filter((line, i) => i < 2 || line).join('\n');
}
