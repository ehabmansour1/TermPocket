// Source Control › Graph: VS Code's Source Control Graph, ported from
// src/vs/workbench/contrib/scm/browser/scmHistory.ts and scmHistoryViewPane.ts of microsoft/vscode
// (Copyright (c) Microsoft Corporation, MIT License). Pure functions with no DOM, run in Node by
// agent/test/wb-gitgraph.test.mjs; scm.js turns their shapes into SVG.
//
// toViewModels() walks the history items (git.log's commits, newest first, children before their
// parents: --topo-order) and gives each one its input and output swimlanes (the lanes that enter
// the row at its top and leave it at its bottom: {id: the commit the lane waits for, color}); it
// then adds VS Code's "Incoming Changes" and "Outgoing Changes" rows. graphShapes() is
// renderSCMHistoryItemGraph(): the row's paths (1 px, quarter-circle bends) and circles.
// badgesOf() is HistoryItemRenderer._renderBadges(): which ref labels a row shows.

export const SWIMLANE_HEIGHT = 22;
export const SWIMLANE_WIDTH = 11;
export const SWIMLANE_CURVE_RADIUS = 5;
export const CIRCLE_RADIUS = 4;
export const CIRCLE_STROKE_WIDTH = 2;

/** History item ids of the virtual rows (VS Code's SCMIncomingHistoryItemId / SCMOutgoingHistoryItemId). */
export const INCOMING_ID = 'scm-graph-incoming-changes';
export const OUTGOING_ID = 'scm-graph-outgoing-changes';

/**
 * Colour keys: the current branch (scmGraph.historyItemRefColor = charts.blue), its upstream
 * (historyItemRemoteRefColor = charts.purple), its base (historyItemBaseRefColor), and the lanes
 * (scmGraph.foreground1..5), with their Dark Modern values.
 */
export const REF_COLOR = 'ref';
export const REMOTE_COLOR = 'remote';
export const BASE_COLOR = 'base';
export const COLOR_REGISTRY = ['lane1', 'lane2', 'lane3', 'lane4', 'lane5'];
export const COLORS = {
  ref: '#59a4f9',
  remote: '#b180d7',
  base: '#ea5c00',
  lane1: '#ffb000',
  lane2: '#dc267f',
  lane3: '#994f00',
  lane4: '#40b0a6',
  lane5: '#b66dff',
};
/** Ref labels: text on a coloured label (historyItemHoverLabelForeground = panel.background), and an uncoloured label's colours. */
export const LABEL_FOREGROUND = '#181818';
export const DEFAULT_LABEL_FOREGROUND = '#cccccc';
export const DEFAULT_LABEL_BACKGROUND = '#616161';

/** The CSS colour of a colour key. */
export function laneColor(key) {
  return Object.hasOwn(COLORS, key) ? COLORS[key] : COLORS.ref;
}

/** Codicons of the ref kinds of git.log (VS Code's Git extension: head = target, branch, remote = cloud, tag). */
export const REF_ICONS = { head: 'target', branch: 'git-branch', remote: 'cloud', tag: 'tag' };
const REF_PREFIX = { head: 'refs/heads/', branch: 'refs/heads/', remote: 'refs/remotes/', tag: 'refs/tags/' };

const rot = (n, mod) => ((n % mod) + mod) % mod;
const cloneNode = (n) => ({ id: n.id, color: n.color });

/**
 * The refs of a git.log commit as history item references {id, name, icon}. A detached HEAD is
 * left out (VS Code's Git extension has no reference for it); an older PC's refs without `id`
 * get theirs from the kind and name.
 */
export function referencesOf(commit) {
  const out = [];
  for (const r of commit && Array.isArray(commit.refs) ? commit.refs : []) {
    if (!r || typeof r.name !== 'string' || !r.name || !Object.hasOwn(REF_ICONS, r.kind)) continue;
    const id = typeof r.id === 'string' && r.id ? r.id : `${REF_PREFIX[r.kind]}${r.name}`;
    if (id === 'HEAD' || r.name === 'HEAD') continue;
    out.push({ id, name: r.name, icon: REF_ICONS[r.kind], kind: r.kind });
  }
  return out;
}

/** A git.log commit → a history item {id, parentIds, subject, author, references, commit}. */
export function historyItemOf(commit) {
  const parents = commit && Array.isArray(commit.parents) ? commit.parents : [];
  return {
    id: String(commit.hash),
    parentIds: parents.filter((p) => typeof p === 'string' && p),
    subject: String(commit.subject || ''),
    author: String(commit.author || ''),
    references: referencesOf(commit),
    commit,
  };
}

/**
 * The graph's colour map (SCMHistoryViewModel._getGraphColorMap): the current ref, its upstream
 * and its base get their colours; every other ref of the filter is in the map without one (it
 * takes the colour of its commit's lane). refs: [{id}].
 */
export function graphColorMap({ currentRef, remoteRef, baseRef, refs = [] } = {}) {
  const map = new Map();
  if (currentRef && currentRef.id) {
    map.set(currentRef.id, REF_COLOR);
    if (remoteRef && remoteRef.id) map.set(remoteRef.id, REMOTE_COLOR);
    if (baseRef && baseRef.id) map.set(baseRef.id, BASE_COLOR);
  }
  for (const r of refs) if (r && r.id && !map.has(r.id)) map.set(r.id, undefined);
  return map;
}

function labelColor(item, colorMap) {
  if (item.id === INCOMING_ID) return REMOTE_COLOR;
  if (item.id === OUTGOING_ID) return REF_COLOR;
  for (const ref of item.references || []) {
    const color = colorMap.get(ref.id);
    if (color !== undefined) return color;
  }
  return undefined;
}

/** compareHistoryItemRefs: current > upstream > base > coloured > the rest. */
export function compareRefs(a, b, currentRef, remoteRef, baseRef) {
  const order = (ref) => {
    if (currentRef && ref.id === currentRef.id) return 1;
    if (remoteRef && ref.id === remoteRef.id) return 2;
    if (baseRef && ref.id === baseRef.id) return 3;
    if (ref.color !== undefined) return 4;
    return 99;
  };
  return order(a) - order(b);
}

/**
 * toISCMHistoryItemViewModelArray: history items (newest first) → view models
 * [{historyItem, kind: 'HEAD'|'node'|'incoming-changes'|'outgoing-changes', inputSwimlanes, outputSwimlanes}].
 * opts: {colorMap, currentRef, remoteRef, baseRef: {id, name, revision}, addIncoming, addOutgoing, mergeBase}.
 */
export function toViewModels(historyItems, opts = {}) {
  const { colorMap = new Map(), currentRef, remoteRef, baseRef, addIncoming = false, addOutgoing = false, mergeBase } = opts || {};
  const items = (Array.isArray(historyItems) ? historyItems : []).filter((it) => it && typeof it.id === 'string' && it.id)
    .map((it) => ({ ...it, parentIds: (Array.isArray(it.parentIds) ? it.parentIds : []).filter((p) => typeof p === 'string' && p) }));
  let colorIndex = -1;
  const viewModels = [];

  for (const historyItem of items) {
    const kind = currentRef && historyItem.id === currentRef.revision ? 'HEAD' : 'node';
    const previous = viewModels.length ? viewModels[viewModels.length - 1].outputSwimlanes : [];
    const inputSwimlanes = previous.map(cloneNode);
    const outputSwimlanes = [];
    let firstParentAdded = false;

    // Add first parent to the output. (VS Code drops every other lane at a root commit, so the
    // lanes going past an orphan branch's first commit broke off there: they go on here.)
    for (const node of inputSwimlanes) {
      if (node.id === historyItem.id) {
        if (!firstParentAdded && historyItem.parentIds.length > 0) {
          outputSwimlanes.push({ id: historyItem.parentIds[0], color: labelColor(historyItem, colorMap) ?? node.color });
          firstParentAdded = true;
        }
        continue;
      }
      outputSwimlanes.push(cloneNode(node));
    }

    // Add unprocessed parent(s) to the output
    for (let i = firstParentAdded ? 1 : 0; i < historyItem.parentIds.length; i++) {
      let color;
      if (i === 0) {
        color = labelColor(historyItem, colorMap);
      } else {
        // Parent is already in a swimlane - use the color of that swimlane
        const lane = outputSwimlanes.find((node) => node.id === historyItem.parentIds[i]);
        color = lane ? lane.color : undefined;
        if (!color) {
          const parent = items.find((h) => h.id === historyItem.parentIds[i]);
          color = parent ? labelColor(parent, colorMap) : undefined;
        }
      }
      if (!color) {
        colorIndex = rot(colorIndex + 1, COLOR_REGISTRY.length);
        color = COLOR_REGISTRY[colorIndex];
      }
      outputSwimlanes.push({ id: historyItem.parentIds[i], color });
    }

    // Add colors to references
    const references = (historyItem.references || []).map((ref) => {
      let color = colorMap.get(ref.id);
      if (colorMap.has(ref.id) && color === undefined) {
        color = circleColorOf(historyItem, inputSwimlanes, outputSwimlanes);
      }
      return { ...ref, color };
    });
    references.sort((a, b) => compareRefs(a, b, currentRef, remoteRef, baseRef));

    viewModels.push({ historyItem: { ...historyItem, references }, kind, inputSwimlanes, outputSwimlanes });
  }

  addIncomingOutgoing(viewModels, currentRef, remoteRef, addIncoming, addOutgoing, mergeBase);
  return viewModels;
}

/**
 * The colour of a row's circle: its lane below it (its first parent's), else above it. A root
 * commit's lane ends in it (the lane now at its column is another one).
 */
function circleColorOf(historyItem, inputSwimlanes, outputSwimlanes) {
  const inputIndex = inputSwimlanes.findIndex((node) => node.id === historyItem.id);
  const circleIndex = inputIndex !== -1 ? inputIndex : inputSwimlanes.length;
  if (historyItem.parentIds.length > 0 && circleIndex < outputSwimlanes.length) return outputSwimlanes[circleIndex].color;
  return circleIndex < inputSwimlanes.length ? inputSwimlanes[circleIndex].color : REF_COLOR;
}

function findLastIdx(list, predicate) {
  for (let i = list.length - 1; i >= 0; i--) if (predicate(list[i])) return i;
  return -1;
}

/** addIncomingOutgoingChangesHistoryItems. */
function addIncomingOutgoing(viewModels, currentRef, remoteRef, addIncoming, addOutgoing, mergeBase) {
  const currentRevision = currentRef ? currentRef.revision : undefined;
  const remoteRevision = remoteRef ? remoteRef.revision : undefined;
  if (currentRevision === remoteRevision || !mergeBase) return;

  // Incoming changes node
  if (addIncoming && remoteRef && remoteRef.revision !== mergeBase) {
    // The merge base might not be loaded yet.
    const before = findLastIdx(viewModels, (vm) => vm.outputSwimlanes.some((node) => node.id === mergeBase));
    const after = viewModels.findIndex((vm) => vm.historyItem.id === mergeBase);
    if (before !== -1 && after !== -1) {
      // The incoming changes may already be merged (microsoft/vscode#276064): no row then.
      const parents = viewModels[before].historyItem.parentIds;
      const merged = parents.length === 2 && parents.includes(mergeBase);
      if (!merged) {
        // The lanes of the row above that wait for the merge base point to the new row instead.
        const retarget = (node) => (node.id === mergeBase && node.color === REMOTE_COLOR ? { ...node, id: INCOMING_ID } : node);
        viewModels[before] = {
          ...viewModels[before],
          inputSwimlanes: viewModels[before].inputSwimlanes.map(retarget),
          outputSwimlanes: viewModels[before].outputSwimlanes.map(retarget),
        };
        const inputSwimlanes = viewModels[before].outputSwimlanes.map(cloneNode);
        const outputSwimlanes = viewModels[after].inputSwimlanes.map(cloneNode);
        viewModels.splice(after, 0, {
          historyItem: {
            id: INCOMING_ID, parentIds: [mergeBase], author: remoteRef.name || '', subject: 'Incoming Changes', references: [],
          },
          kind: 'incoming-changes',
          inputSwimlanes,
          outputSwimlanes,
        });
      }
    }
  }

  // Outgoing changes node
  if (addOutgoing && currentRevision && currentRevision !== mergeBase) {
    const index = viewModels.findIndex((vm) => vm.kind === 'HEAD' && vm.historyItem.id === currentRevision);
    if (index !== -1) {
      const inputSwimlanes = viewModels[index].inputSwimlanes.slice(0);
      const outputSwimlanes = inputSwimlanes.slice(0).concat({ id: currentRevision, color: REF_COLOR });
      viewModels.splice(index, 0, {
        historyItem: {
          id: OUTGOING_ID, parentIds: [currentRevision], author: currentRef.name || '', subject: 'Outgoing Changes', references: [],
        },
        kind: 'outgoing-changes',
        inputSwimlanes,
        outputSwimlanes,
      });
      // The current history item's row now starts under the outgoing changes row.
      viewModels[index + 1].inputSwimlanes.push({ id: currentRevision, color: REF_COLOR });
    }
  }
}

/** The column of a row's circle (getHistoryItemIndex). */
export function historyItemIndex(vm) {
  const inputIndex = vm.inputSwimlanes.findIndex((node) => node.id === vm.historyItem.id);
  return inputIndex !== -1 ? inputIndex : vm.inputSwimlanes.length;
}

/**
 * renderSCMHistoryItemGraph as data: {width, height, paths: [{d, color}], circles: [{cx, cy, r,
 * strokeWidth, fill, stroke?, dash?}]}. Colours are colour keys (laneColor); `fill: null` leaves the
 * fill to the stylesheet. Circles keep VS Code's order (the stylesheet styles them by position).
 */
export function graphShapes(vm) {
  const W = SWIMLANE_WIDTH;
  const H = SWIMLANE_HEIGHT;
  const R = SWIMLANE_CURVE_RADIUS;
  const historyItem = vm.historyItem;
  const inputSwimlanes = vm.inputSwimlanes;
  const outputSwimlanes = vm.outputSwimlanes;
  const paths = [];
  const circles = [];

  const inputIndex = inputSwimlanes.findIndex((node) => node.id === historyItem.id);
  const circleIndex = inputIndex !== -1 ? inputIndex : inputSwimlanes.length;
  const circleColor = circleColorOf(historyItem, inputSwimlanes, outputSwimlanes);
  // The commit's lane goes on below it (to its first parent); a root commit's ends here.
  const continues = historyItem.parentIds.length > 0;

  let outputSwimlaneIndex = 0;
  for (let index = 0; index < inputSwimlanes.length; index++) {
    const color = inputSwimlanes[index].color;
    if (inputSwimlanes[index].id === historyItem.id) {
      // Current commit
      if (index !== circleIndex) {
        // Base commit: draw / then -
        paths.push({ d: `M ${W * (index + 1)} 0 A ${W} ${W} 0 0 1 ${W * index} ${W} H ${W * (circleIndex + 1)}`, color });
      } else if (continues) {
        outputSwimlaneIndex++;
      }
    } else if (outputSwimlaneIndex < outputSwimlanes.length && inputSwimlanes[index].id === outputSwimlanes[outputSwimlaneIndex].id) {
      // Not the current commit
      if (index === outputSwimlaneIndex) {
        paths.push({ d: `M ${W * (index + 1)} 0 V ${H}`, color });
      } else {
        // | / - / |
        paths.push({
          d: [
            `M ${W * (index + 1)} 0`,
            'V 6',
            `A ${R} ${R} 0 0 1 ${W * (index + 1) - R} ${H / 2}`,
            `H ${W * (outputSwimlaneIndex + 1) + R}`,
            `A ${R} ${R} 0 0 0 ${W * (outputSwimlaneIndex + 1)} ${H / 2 + R}`,
            `V ${H}`,
          ].join(' '),
          color,
        });
      }
      outputSwimlaneIndex++;
    }
  }

  // Add remaining parent(s): -\
  for (let i = 1; i < historyItem.parentIds.length; i++) {
    let parentOutputIndex = -1;
    for (let j = outputSwimlanes.length - 1; j >= 0; j--) if (outputSwimlanes[j].id === historyItem.parentIds[i]) { parentOutputIndex = j; break; }
    if (parentOutputIndex === -1) continue;
    paths.push({
      d: `M ${W * parentOutputIndex} ${H / 2} A ${W} ${W} 0 0 1 ${W * (parentOutputIndex + 1)} ${H} M ${W * parentOutputIndex} ${H / 2} H ${W * (circleIndex + 1)}`,
      color: outputSwimlanes[parentOutputIndex].color,
    });
  }

  // | to *
  if (inputIndex !== -1) paths.push({ d: `M ${W * (circleIndex + 1)} 0 V ${H / 2}`, color: inputSwimlanes[inputIndex].color });
  // | from *
  if (historyItem.parentIds.length > 0) paths.push({ d: `M ${W * (circleIndex + 1)} ${H / 2} V ${H}`, color: circleColor });

  // *
  const circle = (r, strokeWidth, fill, extra = {}) => circles.push({ cx: W * (circleIndex + 1), cy: W, r, strokeWidth, fill, ...extra });
  if (vm.kind === 'HEAD') {
    circle(CIRCLE_RADIUS + 3, CIRCLE_STROKE_WIDTH, circleColor);
    circle(CIRCLE_STROKE_WIDTH, CIRCLE_RADIUS, null);
  } else if (vm.kind === 'incoming-changes' || vm.kind === 'outgoing-changes') {
    circle(CIRCLE_RADIUS + 3, CIRCLE_STROKE_WIDTH, circleColor);
    circle(CIRCLE_RADIUS + 1, CIRCLE_STROKE_WIDTH + 1, null);
    circle(CIRCLE_RADIUS + 1, CIRCLE_STROKE_WIDTH - 1, null, { stroke: circleColor, dash: '4,2' });
  } else if (historyItem.parentIds.length > 1) {
    // Multi-parent node
    circle(CIRCLE_RADIUS + 2, CIRCLE_STROKE_WIDTH, circleColor);
    circle(CIRCLE_RADIUS - 1, CIRCLE_STROKE_WIDTH, circleColor);
  } else {
    circle(CIRCLE_RADIUS + 1, CIRCLE_STROKE_WIDTH, circleColor);
  }

  return {
    width: W * (Math.max(inputSwimlanes.length, outputSwimlanes.length, 1) + 1),
    height: H,
    circleIndex,
    circleColor,
    paths,
    circles,
  };
}

/** renderSCMHistoryGraphPlaceholder: the lanes going on under the last row ("Load More"). */
export function placeholderShapes(columns) {
  const list = Array.isArray(columns) ? columns : [];
  return {
    width: SWIMLANE_WIDTH * (list.length + 1),
    height: SWIMLANE_HEIGHT,
    paths: list.map((node, i) => ({ d: `M ${SWIMLANE_WIDTH * (i + 1)} 0 V ${SWIMLANE_HEIGHT}`, color: node.color })),
  };
}

function groupBy(list, keyOf) {
  const out = {};
  for (const item of list) {
    const key = keyOf(item);
    (out[key] || (out[key] = [])).push(item);
  }
  return out;
}

/**
 * The labels of a row (HistoryItemRenderer._renderBadges), in order: the first reference with a
 * colour shows its name; the others are grouped by colour, then by icon, as icon-only labels with
 * a count when there are several. Uncoloured references only with `all` (scm.graph.badges).
 * → [{icon, color (a colour key, or null), name, names, count, description}]
 */
export function badgesOf(references, { all = false } = {}) {
  const refs = (Array.isArray(references) ? references : []).filter((r) => r && r.name);
  const out = [];
  const badge = (list, description) => out.push({
    icon: list[0].icon || '',
    color: list[0].color || null,
    name: list[0].name,
    names: list.map((r) => r.name),
    count: list.length,
    description,
  });
  if (refs.length > 0 && refs[0].color) {
    if (refs[0].icon) badge([refs[0]], true);
    refs.splice(0, 1);
  }
  const byColor = groupBy(refs, (r) => (r.color ? r.color : ''));
  for (const [key, list] of Object.entries(byColor)) {
    if (key === '' && !all) continue;
    const byIcon = groupBy(list, (r) => r.icon || '');
    for (const [icon, group] of Object.entries(byIcon)) {
      if (icon === '' || !group.length) continue;
      badge(group, false);
    }
  }
  return out;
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

/**
 * The label of the reference picker button (SCMHistoryItemRefsActionViewItem): "All", "Auto",
 * a ref's name, or "N Items"; and its hover text.
 */
export function filterLabel(filter, names = []) {
  if (filter === 'all') return { label: 'All', title: 'All history item references' };
  if (!Array.isArray(filter)) {
    const list = names.filter(Boolean);
    return { label: 'Auto', title: list.length ? list.join(', ') : 'Current history item reference(s)' };
  }
  const shown = filter.map((id, i) => names[i] || shortRefName(id));
  if (shown.length === 1) return { label: shown[0], title: shown[0] };
  return { label: `${shown.length} Items`, title: shown.join(', ') };
}

/** refs/heads/x → x, refs/remotes/origin/x → origin/x, refs/tags/v → v. */
export function shortRefName(id) {
  const s = String(id || '');
  for (const p of ['refs/heads/', 'refs/remotes/', 'refs/tags/']) if (s.startsWith(p)) return s.slice(p.length);
  return s;
}

/**
 * A filter from storage or from git.log → 'auto' | 'all' | [ids] (VS Code's HistoryItemRefsFilter).
 */
export function normalizeFilter(v) {
  if (v === 'all') return 'all';
  if (Array.isArray(v)) {
    const ids = [...new Set(v.filter((x) => typeof x === 'string' && x))].slice(0, 100);
    if (ids.length) return ids;
  }
  return 'auto';
}

/* ------------------------------------------------------------ the files of a history item */

const HASH_RE = /^[0-9a-f]{40}(?:[0-9a-f]{24})?$/;
const isHash = (v) => typeof v === 'string' && HASH_RE.test(v);

/** The status letters of git.commitChanges and their titles (VS Code's history item changes). */
export const CHANGE_TITLES = { A: 'Added', M: 'Modified', D: 'Deleted', R: 'Renamed', C: 'Copied', T: 'Type Changed' };

/**
 * What the files of a Graph row are (git.commitChanges) and the two sides of their diffs, or null
 * when the row has none: a commit against its first parent (`<hash>^`; a root commit's parent is
 * missing, so that side is empty), Incoming Changes from the merge base to the upstream, Outgoing
 * Changes from the merge base to HEAD. → {key, hash, base?, left, right}
 */
export function changesQuery(vm, { mergeBase, upstream, head } = {}) {
  const item = vm && vm.historyItem;
  if (!item) return null;
  const between = (base, hash) => (isHash(base) && isHash(hash) && base !== hash
    ? { key: `${base}..${hash}`, hash, base, left: base, right: hash }
    : null);
  if (vm.kind === 'incoming-changes') return between(mergeBase, upstream);
  if (vm.kind === 'outgoing-changes') return between(mergeBase, head);
  if (!isHash(item.id)) return null;
  return { key: item.id, hash: item.id, left: `${item.id}^`, right: item.id };
}

/** A path relative to the repository root (native separators kept), else the path itself. */
function relToRoot(path, root) {
  const r = String(root || '').replace(/[\\/]+$/, '');
  if (r && path.length > r.length + 1 && path.startsWith(r) && /[\\/]/.test(path[r.length])) return path.slice(r.length + 1);
  return path;
}

/**
 * The files of a git.commitChanges answer for the tree: [{path, oldPath, status, rel, oldRel, dir,
 * base}] (`oldPath` / `oldRel`: '' unless renamed or copied; an unknown status reads as M).
 */
export function changedFiles(res) {
  const root = res && typeof res.root === 'string' ? res.root : '';
  const list = res && Array.isArray(res.files) ? res.files : [];
  const out = [];
  for (const f of list) {
    if (!f || typeof f.path !== 'string' || !f.path) continue;
    const status = Object.hasOwn(CHANGE_TITLES, f.status) ? f.status : 'M';
    const oldPath = typeof f.oldPath === 'string' && f.oldPath && f.oldPath !== f.path ? f.oldPath : '';
    const rel = relToRoot(f.path, root);
    const cut = Math.max(rel.lastIndexOf('/'), rel.lastIndexOf('\\'));
    out.push({
      path: f.path, oldPath, status, rel, oldRel: oldPath ? relToRoot(oldPath, root) : '',
      dir: cut < 0 ? '' : rel.slice(0, cut), base: cut < 0 ? rel : rel.slice(cut + 1),
    });
  }
  return out;
}

const RANGE_RE = /^range:([0-9a-f]{40}(?:[0-9a-f]{24})?\^?)\.\.([0-9a-f]{40}(?:[0-9a-f]{24})?)(?:\|([\s\S]+))?$/;

/**
 * The diff ref of a history item's file (the editor's diffWith): `range:<left>..<right>`, then
 * `|<old path>` for a rename or a copy. Both sides are git.show refs (`<hash>^`, `<hash>`).
 */
export function rangeRef(left, right, oldPath = '') {
  return `range:${left}..${right}${oldPath ? `|${oldPath}` : ''}`;
}

/** A rangeRef() → {left, right, oldPath}, else null (any other diff ref). */
export function parseRangeRef(ref) {
  const m = typeof ref === 'string' ? RANGE_RE.exec(ref) : null;
  return m ? { left: m[1], right: m[2], oldPath: m[3] || '' } : null;
}

/** The short form of a rangeRef() side for a title: `1a2b3c4^`, `1a2b3c4`. */
export function shortRev(rev) {
  const s = String(rev || '');
  const caret = s.endsWith('^');
  return (caret ? s.slice(0, -1) : s).slice(0, 7) + (caret ? '^' : '');
}
