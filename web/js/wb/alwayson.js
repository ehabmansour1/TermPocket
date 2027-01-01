// Work continues when the PC is off (always-on): the pure helpers of the desktop UI. A PC path mapped
// into the copy on this computer, the 30 s offline rule, the copy of a PC folder (this computer's
// sync.links: peer.machineId = the PC, peer.ws = the PC's folder), where each unsaved file goes when a
// window moves to the copy, and the texts of the copies (sync.mirror.get) and of the PC's shelf
// terminals (sync.shelf.list: their last output, read only). Used by apps/desktop/ui/workbench.js and
// switcher.js, pcs.js and wbterminal.js; the website's Code tab (web/js/code.js, step 2) uses the
// helpers at the end, and the texts of the server copy (step 3: code.js, scm.js, srvterm.js,
// source-server.js), then the helpers and texts of the handoff (2.4: continue the other computer's
// terminals and Claude conversations, worktrees, the back offer) close the file. No DOM access at
// module level (agent/test/alwayson.test.mjs, alwayson-web.test.mjs and handoff-term.test.mjs import
// it in Node).

/** A window on the PC's folder moves to the copy here once the PC has been offline this long. */
export const OFFLINE_MOVE_MS = 30000;
/** store key (localStorage termpocket.alwayson.move.<saved PC id>): "Move to this computer when <PC> goes offline". */
export const MOVE_KEY_PREFIX = 'alwayson.move.';
export const moveKey = (savedId) => `${MOVE_KEY_PREFIX}${String(savedId || '')}`;

const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad2 = (n) => String(n).padStart(2, '0');
const str = (v) => (typeof v === 'string' ? v : '');
const nameOr = (v, def) => str(v).trim() || def;

/* ------------------------------------------------------------------ paths */

/**
 * An absolute path as {win, lead, segs}: Windows style ("C:\src\app", "C:/src/app", "\\server\share")
 * or POSIX ("/Users/me/app"); null for anything else (relative, empty, "..", NUL).
 */
export function splitPath(p) {
  const s = str(p);
  if (!s || s.includes('\0')) return null;
  const drive = /^[A-Za-z]:(?:[\\/]|$)/.test(s);
  const unc = /^(?:\\\\|\/\/)[^\\/]/.test(s);
  const win = drive || unc;
  if (!win && !s.startsWith('/')) return null;
  const segs = s.split(win ? /[\\/]+/ : /\/+/).filter((x) => x && x !== '.');
  if (segs.includes('..')) return null;
  return { win, lead: unc ? '\\\\' : win ? '' : '/', segs };
}

function joinPath(top, rest) {
  const segs = [...top.segs, ...rest];
  if (!top.win) return `/${segs.join('/')}`;
  if (top.lead) return `${top.lead}${segs.join('\\')}`;
  return segs.length === 1 ? `${segs[0]}\\` : segs.join('\\');
}

/**
 * `path` (inside `fromTop`) at the same place under `toTop` — the PC's top folder of a repository →
 * the copy's top folder on this computer, whatever the separators: "C:\src\app\lib\x.js" from
 * "C:\src\app" to "/Users/me/TermPocket Projects/PC/app" → ".../app/lib/x.js". Windows paths compare
 * without case. null when `path` is not inside `fromTop` (or a path is not absolute).
 */
export function mapPath(path, fromTop, toTop) {
  const p = splitPath(path);
  const f = splitPath(fromTop);
  const t = splitPath(toTop);
  if (!p || !f || !t || p.win !== f.win || p.lead !== f.lead || p.segs.length < f.segs.length) return null;
  const same = f.win ? (a, b) => a.toLowerCase() === b.toLowerCase() : (a, b) => a === b;
  for (let i = 0; i < f.segs.length; i++) if (!same(p.segs[i], f.segs[i])) return null;
  const rest = p.segs.slice(f.segs.length);
  const out = joinPath(t, rest);
  // A name that is one segment on one side but more (or "..") on the other — a Mac file name with
  // "\" or ":" going to Windows — would land elsewhere in the copy: no place for it.
  const back = splitPath(out);
  if (!back || back.segs.length !== t.segs.length + rest.length) return null;
  if (t.win && rest.some((s) => s.includes(':'))) return null;
  return out;
}

/**
 * The authority of an editor's Monaco model URI (termpocket://<authority>/<path>) for the window key
 * `winKey`: the same 32-bit FNV-1a in base 36 as editor-monaco.js hashKey (keep them equal). The move
 * reads each unsaved editor's text from its model through it.
 */
export function modelAuthority(winKey) {
  const s = String(winKey || 'none');
  let x = 2166136261;
  for (let i = 0; i < s.length; i++) { x ^= s.charCodeAt(i); x = Math.imul(x, 16777619); }
  return (x >>> 0).toString(36);
}

/* ------------------------------------------------------------------ the 30 s rule */

/**
 * How long until a window on the PC's folder may move to the copy here → ms (0: now), or null while it
 * must not: the PC is online, connecting (a short drop) or refused the pairing. mstate: the window's
 * machine state {state, since} (since: when the PC was last seen, maybe null); offlineAt: when this
 * window saw the state turn 'offline' (its own clock). The PC counts as gone since it was last seen,
 * or else since the window saw it offline; a time in the future is ignored.
 */
export function offlineMoveIn(mstate, { now = Date.now(), offlineAt = null, waitMs = OFFLINE_MOVE_MS } = {}) {
  if (!mstate || mstate.state !== 'offline') return null;
  const n = Number(now);
  if (!Number.isFinite(n)) return null;
  let start = Number(offlineAt);
  if (!Number.isFinite(start) || start <= 0 || start > n) start = n;
  const seen = Number(mstate.since);
  if (Number.isFinite(seen) && seen > 0 && seen < start) start = seen;
  return Math.max(0, start + Math.max(0, Number(waitMs) || 0) - n);
}

/* ------------------------------------------------------------------ links */

const listOf = (links) => {
  if (Array.isArray(links)) return links;
  return links && typeof links === 'object' && Array.isArray(links.links) ? links.links : [];
};
const tagsOf = (l) => new Set((Array.isArray(l && l.tags) ? l.tags : []).filter((t) => typeof t === 'string' && t));
const shareTag = (a, b) => { const tb = tagsOf(b); return [...tagsOf(a)].some((t) => tb.has(t)); };

/**
 * The copies on this computer of the PC folder `pcWs` (this computer's sync.links, or {links}): the
 * links whose peer is that PC (its engine machineId) and that folder, in the engine's order.
 */
export function copiesOf(links, pcEngineId, pcWs) {
  if (!str(pcEngineId) || !str(pcWs)) return [];
  return listOf(links).filter((l) => l && typeof l === 'object' && str(l.ws) && str(l.root)
    && l.peer && typeof l.peer === 'object' && l.peer.machineId === pcEngineId && l.peer.ws === pcWs);
}

/** The (first) copy on this computer of the PC folder `pcWs`, or null. */
export function copyOf(links, pcEngineId, pcWs) {
  return copiesOf(links, pcEngineId, pcWs)[0] || null;
}

/** When the copy last got changes (or sent them): the newer of lastGet and lastUp, or null. */
export function updatedAt(link) {
  const l = link && typeof link === 'object' ? link : {};
  const t = Math.max(Number(l.lastGet) || 0, Number(l.lastUp) || 0);
  return t > 0 ? t : null;
}

/**
 * Where a PC window's unsaved files go when it moves to the copy here.
 *   paths       the unsaved files (absolute paths on the PC)
 *   pcLinks     the PC's sync.links of that folder (root = the PC's top; peer = this computer), read
 *               while the PC was online (null: not known)
 *   localLinks  this computer's sync.links
 *   pcEngineId, thisEngineId, pcWs, roots (the folder's roots on the PC)
 *   maps        2.4 (handoff): this computer's sync.handoff.map answers of the roots, {<root>: answer}
 *               or a Map ({ws, path, top, how, caughtUp}; how 'none' = no copy). They place the files
 *               the PC's links cannot (after a reload with the PC off, aoPcLinks is empty) and give the
 *               target when no copy names the PC's folder.
 * → {target, puts: [{path, ws, to}], left: [path]}: target = the copy to switch to (the one holding the
 * folder's first root, else the one most files go to, else the first), null when there is no copy;
 * each put = the copy's ws and the path there; left = files with no place (no copy, or the PC's top
 * folder for them is not known — the window then must not move without asking).
 */
export function planMove({ paths = [], pcLinks = null, localLinks = [], pcEngineId = null, thisEngineId = null, pcWs = null, roots = [], maps = null } = {}) {
  const files = (Array.isArray(paths) ? paths : []).filter((p) => typeof p === 'string' && p);
  const copies = copiesOf(localLinks, pcEngineId, pcWs);
  const mapped = mappedRoots(maps, roots, localLinks);
  if (!copies.length && !mapped.length) return { target: null, puts: [], left: files };
  // Each copy with the PC's top folder of the same repository (the PC's link of this folder whose peer
  // is this computer and that shares a tag with the copy's link).
  const pairs = [];
  for (const c of copies) {
    const pl = listOf(pcLinks).find((l) => l && typeof l === 'object' && l.ws === pcWs && str(l.root)
      && (!thisEngineId || !l.peer || l.peer.machineId === thisEngineId) && shareTag(l, c));
    if (pl) pairs.push({ copy: c, top: pl.root });
  }
  const depth = (p) => { const s = splitPath(p); return s ? s.segs.length : 0; };
  pairs.sort((a, b) => depth(b.top) - depth(a.top)); // the innermost repository first
  const puts = [];
  const left = [];
  const counts = new Map();
  for (const path of files) {
    let done = false;
    for (const pr of pairs) {
      const to = mapPath(path, pr.top, pr.copy.root);
      if (!to) continue;
      puts.push({ path, ws: pr.copy.ws, to });
      counts.set(pr.copy, (counts.get(pr.copy) || 0) + 1);
      done = true;
      break;
    }
    // The PC's top is not known: the innermost root holding the file, as the services mapped it.
    for (const m of done ? [] : mapped) {
      const to = mapPath(path, m.root, m.ans.path);
      if (!to) continue;
      puts.push({ path, ws: m.copy.ws, to });
      counts.set(m.copy, (counts.get(m.copy) || 0) + 1);
      done = true;
      break;
    }
    if (!done) left.push(path);
  }
  const root0 = (Array.isArray(roots) ? roots : []).find((r) => typeof r === 'string' && r) || null;
  let target = null;
  if (root0) {
    // The innermost repository holding the root, else one inside the folder, else the root's map.
    const hit = pairs.find((pr) => mapPath(root0, pr.top, pr.copy.root)) || pairs.find((pr) => mapPath(pr.top, root0, pr.top));
    if (hit) target = hit.copy;
    else {
      const m = mapped.find((x) => samePath(x.root, root0));
      if (m) target = m.copy;
    }
  }
  if (!target && counts.size) target = [...counts.entries()].sort((a, b) => b[1] - a[1])[0][0];
  return { target: target || copies[0] || mapped[0].copy, puts, left };
}

/** A sync.handoff.map answer that names a folder of a copy here (not how 'none'). */
export function mapOk(ans) {
  return !!ans && typeof ans === 'object' && ans.how !== 'none' && WS_ID_RE.test(str(ans.ws)) && !!splitPath(ans.path);
}

/**
 * The roots with a map answer → [{root, ans, copy}], the innermost root first. copy = this computer's
 * link of that ws (its times), else {ws, root: the copy's top (or the mapped folder)}; one object per ws.
 */
function mappedRoots(maps, roots, localLinks) {
  if (!maps || typeof maps !== 'object') return [];
  const get = (r) => (maps instanceof Map ? maps.get(r) : maps[r]);
  const byWs = new Map();
  const out = [];
  for (const root of (Array.isArray(roots) ? roots : []).filter((r) => typeof r === 'string' && splitPath(r))) {
    const ans = get(root);
    if (!mapOk(ans)) continue;
    let copy = byWs.get(ans.ws);
    if (!copy) {
      copy = listOf(localLinks).find((l) => l && typeof l === 'object' && l.ws === ans.ws && str(l.root))
        || { ws: ans.ws, root: splitPath(ans.top) ? ans.top : ans.path };
      byWs.set(ans.ws, copy);
    }
    out.push({ root, ans, copy });
  }
  return out.sort((a, b) => splitPath(b.root).segs.length - splitPath(a.root).segs.length);
}

/* ------------------------------------------------------------------ texts */

/** "This Mac" → "this Mac" (inside a sentence). */
export const inSentence = (label) => {
  const s = nameOr(label, 'this computer');
  return /^This /.test(s) ? `t${s.slice(1)}` : s;
};

/** A time for "last output …": "14:02" today, "yesterday 14:02", "Tue 14:02" this week, else "Dec 3" ("Dec 3, 2025"). */
export function whenText(ms, now = Date.now()) {
  const t = Number(ms);
  const n = Number(now);
  if (!Number.isFinite(t) || t <= 0 || !Number.isFinite(n)) return '';
  const a = new Date(t);
  const b = new Date(n);
  const hm = `${pad2(a.getHours())}:${pad2(a.getMinutes())}`;
  const day = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((day(b) - day(a)) / 86400000);
  if (days <= 0) return hm;
  if (days === 1) return `yesterday ${hm}`;
  if (days < 7) return `${DAYS[a.getDay()]} ${hm}`;
  if (a.getFullYear() === b.getFullYear()) return `${MONTHS[a.getMonth()]} ${a.getDate()}`;
  return `${MONTHS[a.getMonth()]} ${a.getDate()}, ${a.getFullYear()}`;
}

/** A shelf terminal's row: "WINDOWS-PC (offline) · last output 14:02". */
export function shelfRowText(pcName, at, now = Date.now()) {
  const when = whenText(at, now);
  return `${nameOr(pcName, 'The PC')} (offline)${when ? ` · last output ${when}` : ''}`;
}

/** The banner of a shelf terminal opened read-only: "Last output at 14:02. WINDOWS-PC is offline: this is a read-only copy." */
export function shelfBannerText(pcName, at, now = Date.now()) {
  const when = whenText(at, now);
  const pc = nameOr(pcName, 'The PC');
  return `${when ? `Last output at ${when}` : 'Last output'}. ${pc} is offline: this is a read-only copy.`;
}

/** After the move: "WINDOWS-PC is offline. You are on the copy on this Mac (updated 5 min ago)." */
export function movedText(pcName, label, ago = '') {
  const pc = nameOr(pcName, 'The PC');
  return `${pc} is offline. You are on the copy on ${inSentence(label)}${ago ? ` (updated ${ago})` : ''}.`;
}

/** The PC came back: "WINDOWS-PC is back." */
export const backText = (pcName) => `${nameOr(pcName, 'The PC')} is back.`;

/** Switcher and Welcome rows of an offline PC's folder that has a copy here: "Open the copy on This Mac". */
export const openCopyText = (label) => `Open the copy on ${nameOr(label, 'this computer')}`;

/** One repository of a copy (sync.mirror.get repos[]): "copied", "copying…", "failed: …". */
export function mirrorStateText(repo) {
  const r = repo && typeof repo === 'object' ? repo : {};
  const why = str(r.error).trim();
  switch (r.state) {
    case 'waiting': return 'waiting';
    case 'cloning': return 'copying…';
    case 'copied': return 'copied';
    case 'needs-token': return 'needs a sign-in to download (add a GitHub token on this computer)';
    case 'skipped': return why ? `skipped: ${why}` : 'skipped';
    case 'error': return why ? `failed: ${why}` : 'failed';
    default: return str(r.state) || 'unknown';
  }
}

/** The copies of one peer in a line: "3 projects: 2 copied, 1 copying" ("No projects yet"). */
export function mirrorSummary(peer) {
  const repos = Array.isArray(peer && peer.repos) ? peer.repos.filter((r) => r && typeof r === 'object') : [];
  if (!repos.length) return 'No projects yet';
  const order = [['copied', 'copied'], ['cloning', 'copying'], ['waiting', 'waiting'], ['needs-token', 'need a sign-in'], ['error', 'failed'], ['skipped', 'skipped']];
  const parts = [];
  for (const [state, word] of order) {
    const n = repos.filter((r) => r.state === state).length;
    if (n) parts.push(`${n} ${word}`);
  }
  return `${repos.length} project${repos.length === 1 ? '' : 's'}${parts.length ? `: ${parts.join(', ')}` : ''}`;
}

/** sync.mirror.get's entry for one peer (its engine machineId), or null. */
export function mirrorPeer(res, machineId) {
  const peers = res && typeof res === 'object' && Array.isArray(res.peers) ? res.peers : [];
  return (str(machineId) && peers.find((p) => p && typeof p === 'object' && p.machineId === machineId)) || null;
}

/* ------------------------------------------------------------------ the website (step 2) */
// The website's Code tab when the computer the page is on goes off (web/js/code.js). While connected
// it remembers each computer's open folder and caches its sync.links (slimLinks: no key, no code, no
// secret). When the page's computer is offline, the copy of that folder on another saved computer
// that is online comes from the two cached link lists (findCopy); [Open] (or the move by itself after
// 30 s, offlineAction) is app.machines.switchTo, which reloads the page on that computer, and on boot
// the Code tab opens the folder there (readSwitch, bootTargets). Once the first computer is online
// again: "<PC> is back." [Open on <PC>] (backOffer; never by itself).

/** ui.js store key (localStorage termpocket.code.folder.<machineId>): that computer's open folder {path, name, ws, at}. */
export const webFolderKey = (machineId) => `code.folder.${String(machineId || '')}`;
/** ui.js store key (localStorage termpocket.links.<machineId>): that computer's sync.links {at, links} (slimLinks). */
export const webLinksKey = (machineId) => `links.${String(machineId || '')}`;
/** ui.js store key (localStorage termpocket.alwayson.move): "Move to <Mac> when <PC> goes offline" (default on). */
export const WEB_MOVE_KEY = 'alwayson.move';
/** sessionStorage, written by app.machines.switchTo: {to, from, path, reason, at}; the Code tab reads it once on boot. */
export const SWITCH_KEY = 'termpocket.switch';
/** sessionStorage: the computer this page left because it was offline (its machine id). */
export const WEB_FROM_KEY = 'termpocket.alwayson.from';
/** sessionStorage: the Code tab's own note of the folder it switches to {to, path, ws, auto, at}. */
export const WEB_OPEN_KEY = 'termpocket.alwayson.open';
/** sessionStorage: this outage already moved the page by itself {pc, at} (once per outage). */
export const WEB_MOVED_KEY = 'termpocket.alwayson.moved';
/** Never a move by itself while the user typed this recently. */
export const TYPING_GUARD_MS = 3000;
/** How long the note after a switch stays ("You are on the copy on <Mac>. <PC> is offline."). */
export const BOOT_NOTE_MS = 6000;
/** A switch record older than this (or this far in the future) is not acted on. */
export const SWITCH_MAX_AGE_MS = 5 * 60 * 1000;
/** The link of the Mac hint on the Welcome page (webPairHint). */
export const PAIR_LINK_TEXT = 'Devices › Pair a device…';
const WEB_LINKS_MAX = 128;
const WS_ID_RE = /^[0-9a-f]{16}$/;
const linkOk = (l) => !!l && typeof l === 'object' && !!str(l.root) && !!splitPath(l.root)
  && !!l.peer && typeof l.peer === 'object' && !!str(l.peer.machineId);
const depthOf = (p) => { const s = splitPath(p); return s ? s.segs.length : 0; };
const within = (path, top) => mapPath(path, top, top) !== null;

/**
 * A computer's sync.links answer (or its links) as the website caches it: at most 128 links, each
 * only {ws, root, tags, peer: {machineId, name, ws}, lastGet, lastUp} (no state or detail texts).
 */
export function slimLinks(res) {
  const out = [];
  for (const l of listOf(res)) {
    if (out.length >= WEB_LINKS_MAX) break;
    if (!linkOk(l) || !str(l.ws)) continue;
    const peer = { machineId: l.peer.machineId, name: str(l.peer.name) };
    if (str(l.peer.ws)) peer.ws = l.peer.ws;
    const x = { ws: l.ws, root: l.root, tags: [...tagsOf(l)].slice(0, 8), peer };
    if (Number(l.lastGet) > 0) x.lastGet = Number(l.lastGet);
    if (Number(l.lastUp) > 0) x.lastUp = Number(l.lastUp);
    out.push(x);
  }
  return out;
}

/** The same absolute path (separators and a trailing one do not matter; Windows paths without case). */
export function samePath(a, b) {
  const x = splitPath(a);
  const y = splitPath(b);
  if (!x || !y || x.win !== y.win || x.lead !== y.lead || x.segs.length !== y.segs.length) return false;
  return x.segs.every((s, i) => (x.win ? s.toLowerCase() === y.segs[i].toLowerCase() : s === y.segs[i]));
}

/**
 * Where folder `path` of computer `fromId` is on computer `toId`, from the two computers' sync.links:
 * fromLinks (root = fromId's top folder of each repository, peer = toId) and toLinks (root = the
 * copy's top there, peer = fromId and its folder ws). The deepest repository top that holds the folder
 * wins (nested repositories, as in step 1); a folder that holds repositories goes to the outermost
 * one's copy. Either list may be missing: with fromId's links only, the copy's folder id is known
 * (peer.ws) but not its path; with toId's links only, the copy of folder `ws` (its top). Windows paths
 * compare without case.
 * → null (no copy known) or {path, top, ws, at}: path = the same folder on toId (null when it cannot
 * be told, or a name has no place there: "\" or ":" going to Windows), top = the copy's top folder of
 * that repository (or null), ws = toId's folder id of the copy (or null), at = when the copy last got
 * or sent changes (or null).
 */
export function findCopy({ path = null, ws = null, fromId = null, toId = null, fromLinks = null, toLinks = null } = {}) {
  if (!str(fromId) || !str(toId) || fromId === toId) return null;
  const froms = listOf(fromLinks).filter((l) => linkOk(l) && l.peer.machineId === toId);
  const tos = listOf(toLinks).filter((l) => linkOk(l) && str(l.ws) && l.peer.machineId === fromId);
  // toId's link of the same repository: a shared tag, or both folder ids pointing at each other.
  const counterpart = (f) => {
    let best = null;
    let bestScore = 0;
    for (const t of tos) {
      const tag = shareTag(f, t);
      const toWs = !!str(f.peer.ws) && t.ws === f.peer.ws;
      const fromWs = !!str(t.peer.ws) && t.peer.ws === f.ws;
      if (!tag && !(toWs && fromWs)) continue;
      const score = (tag ? 4 : 0) + (toWs ? 2 : 0) + (fromWs ? 1 : 0);
      if (score > bestScore) { best = t; bestScore = score; }
    }
    return best;
  };
  const answer = (f, t, mapped) => {
    const copyWs = t ? t.ws : (f && str(f.peer.ws)) || null;
    if (!t && !copyWs) return null;
    const at = Math.max(updatedAt(t) || 0, updatedAt(f) || 0);
    return { path: mapped || null, top: t ? t.root : null, ws: copyWs, at: at > 0 ? at : null };
  };
  const p = splitPath(path) ? path : null;
  if (p) {
    const holding = froms.filter((f) => within(p, f.root)).sort((a, b) => depthOf(b.root) - depthOf(a.root));
    for (const f of holding) {
      const t = counterpart(f);
      const r = answer(f, t, t ? mapPath(p, f.root, t.root) : null);
      if (r) return r;
    }
    const held = froms.filter((f) => (!str(ws) || f.ws === ws) && within(f.root, p))
      .sort((a, b) => depthOf(a.root) - depthOf(b.root));
    for (const f of held) {
      const r = answer(f, counterpart(f), null);
      if (r) return r;
    }
  }
  if (str(ws)) {
    const t = tos.filter((x) => x.peer.ws === ws).sort((a, b) => depthOf(a.root) - depthOf(b.root))[0];
    if (t) return answer(null, t, null);
  }
  return null;
}

/**
 * The switch record of app.machines.switchTo (sessionStorage termpocket.switch: a JSON text, or the
 * object) as the Code tab acts on it once on boot → null (none, not for this computer, too old, an
 * unknown reason) or {reason: 'user'|'offline'|'back', from (null: unknown, or this computer), path, at}.
 */
export function readSwitch(raw, { current = null, now = Date.now(), maxAgeMs = SWITCH_MAX_AGE_MS } = {}) {
  let r = raw;
  if (typeof r === 'string') {
    try { r = JSON.parse(r); } catch { return null; }
  }
  if (!r || typeof r !== 'object' || Array.isArray(r)) return null;
  if (!['user', 'offline', 'back'].includes(r.reason)) return null;
  if (str(r.to) && str(current) && r.to !== current) return null;
  const at = Number(r.at);
  const n = Number(now);
  const dated = Number.isFinite(at) && at > 0;
  if (dated && Number.isFinite(n) && Math.abs(n - at) > maxAgeMs) return null;
  return { reason: r.reason, from: str(r.from) && r.from !== current ? r.from : null, path: str(r.path) || null, at: dated ? at : null };
}

/**
 * The folders the Code tab tries to open after a switch, best first → [{path} | {ws}] (no repeats;
 * none after a switch by the user). First its own note of the copy (termpocket.alwayson.open, when it
 * is for this computer): the path, then the folder id. Then the switch's path (else the remembered
 * folder of the computer it came from) mapped through both computers' links (findCopy: the same
 * folder here, the copy's folder id, its top). Last, on the way back (or from an unknown computer),
 * the switch's path as it is: already a path of this computer. A path of the offline computer is
 * never opened as it is here: a folder with the same path is not its copy.
 */
export function bootTargets({ rec = null, note = null, current = null, fromFolder = null, fromLinks = null, hereLinks = null } = {}) {
  const out = [];
  const seen = new Set();
  const add = (kind, v) => {
    const ok = kind === 'ws' ? WS_ID_RE.test(str(v)) : !!splitPath(v);
    if (!ok || seen.has(`${kind}:${v}`)) return;
    seen.add(`${kind}:${v}`);
    out.push({ [kind]: v });
  };
  if (!rec || typeof rec !== 'object' || (rec.reason !== 'offline' && rec.reason !== 'back')) return out;
  if (note && typeof note === 'object' && str(current) && note.to === current) {
    add('path', note.path);
    add('ws', note.ws);
  }
  const folder = fromFolder && typeof fromFolder === 'object' && str(fromFolder.path) ? fromFolder : null;
  const src = str(rec.path) || (folder ? folder.path : '');
  if (src && str(rec.from) && rec.from !== current) {
    const fws = folder && samePath(folder.path, src) && WS_ID_RE.test(str(folder.ws)) ? folder.ws : null;
    const c = findCopy({ path: src, ws: fws, fromId: rec.from, toId: current, fromLinks, toLinks: hereLinks });
    if (c) {
      add('path', c.path);
      add('ws', c.ws);
      add('path', c.top);
    }
  }
  if (rec.reason === 'back' || !str(rec.from) || rec.from === current) add('path', rec.path);
  return out;
}

/**
 * What the Code tab does while the page's computer may be offline → {bar, move, wait}: bar 'none'
 * (online), 'offline' (no copy on a computer that is online: the app's offline bar says it) or
 * 'offer' ("Open the copy on <Mac>"); move = switch now without asking; wait = ms until it may (null:
 * it will not by itself). By itself only when the Code tab is shown, the setting is on, this outage
 * did not move the page yet, nothing is unsaved (busy), the computer has been offline for 30 s as
 * seen by this page (seenAt: this page's own clock, never a cached last-seen time; a time in the
 * future counts as now) and nothing was typed for 3 s.
 */
export function offlineAction({
  offline = false, seenAt = 0, now = Date.now(), shown = false, copy = null, auto = true, typedAt = 0,
  moved = false, busy = false, waitMs = OFFLINE_MOVE_MS, typingMs = TYPING_GUARD_MS,
} = {}) {
  if (!offline) return { bar: 'none', move: false, wait: null };
  if (!copy) return { bar: 'offline', move: false, wait: null };
  const n = Number(now);
  if (!shown || !auto || moved || busy || !Number.isFinite(n)) return { bar: 'offer', move: false, wait: null };
  let start = Number(seenAt);
  if (!Number.isFinite(start) || start <= 0 || start > n) start = n;
  let typed = Number(typedAt);
  if (!Number.isFinite(typed) || typed <= 0) typed = 0;
  else if (typed > n) typed = n;
  const left = Math.max(0, start + Math.max(0, Number(waitMs) || 0) - n,
    typed ? typed + Math.max(0, Number(typingMs) || 0) - n : 0);
  return left > 0 ? { bar: 'offer', move: false, wait: left } : { bar: 'offer', move: true, wait: 0 };
}

/** "<PC> is back." [Open on <PC>]: the page came here because `from` was offline, and its health says online. */
export function backOffer(from, current, health) {
  return !!str(from) && from !== current && !!health && typeof health === 'object' && health.online === true;
}

/** The offer: "WINDOWS-PC is offline. Open the copy on MACBOOK (updated 3 min ago)." */
export function offerText(pcName, toName, ago = '') {
  return `${nameOr(pcName, 'The PC')} is offline. Open the copy on ${nameOr(toName, 'the other computer')}${ago ? ` (updated ${ago})` : ''}.`;
}
/** After the switch: "You are on the copy on MACBOOK. WINDOWS-PC is offline." */
export const onCopyText = (hereName, pcName) => `You are on the copy on ${nameOr(hereName, 'this computer')}. ${nameOr(pcName, 'The PC')} is offline.`;
/** After the way back: "Back on WINDOWS-PC." */
export const backOnText = (pcName) => `Back on ${nameOr(pcName, 'the PC')}.`;
/** The folder of a switch could not be opened: "The folder was not found on MACBOOK." */
export const notFoundText = (name) => `The folder was not found on ${nameOr(name, 'this computer')}.`;
/** The button of the way back: "Open on WINDOWS-PC". */
export const openOnText = (pcName) => `Open on ${nameOr(pcName, 'the PC')}`;
/** The setting turned off from the note after a move by itself. */
export const ASK_FIRST_TEXT = 'The Code tab will ask first next time.';
/** … turned on again: "The Code tab will move by itself when WINDOWS-PC goes offline." */
export const moveOnText = (pcName) => `The Code tab will move by itself when ${nameOr(pcName, 'the PC')} goes offline.`;

/** The copy's age for the offer: "just now", "3 min ago", "2 h ago", else "at 02:05", "yesterday 14:02", "Mon 14:02", "Dec 3". */
export function updatedAgo(ms, now = Date.now()) {
  const t = Number(ms);
  const n = Number(now);
  if (!Number.isFinite(t) || t <= 0 || !Number.isFinite(n)) return '';
  const d = n - t;
  if (d < 60000) return 'just now';
  if (d < 3600000) return `${Math.floor(d / 60000)} min ago`;
  if (d < 12 * 3600000) return `${Math.floor(d / 3600000)} h ago`;
  const w = whenText(t, n);
  return /^\d/.test(w) ? `at ${w}` : w;
}

/** The Mac hint under "Keep a copy of every project" (Welcome page, pcs.js); PAIR_LINK_TEXT is the link. */
export const webPairHint = (label) => `To use ${inSentence(label)} from the website, pair your browser with it: ${PAIR_LINK_TEXT}, then on the website Computers › Add a computer…`;

/* ------------------------------------------------------------------ the server copy (step 3) */
// The website's Code tab when every computer is off: the copy of the projects kept encrypted on the
// server (srvcopy.js, source-server.js, code.js). Plain, short English.

/** sessionStorage: the tab is on the server copy ({group, tag}); a reload opens it again while the computers are off. */
export const SRV_KEY = 'termpocket.srv';
/** localStorage: "1" once a computer said that it has Server copy on (sync.web.get). */
export const SRV_OFFER_KEY = 'termpocket.vault.offer';
/** localStorage: the one-time hint toast was shown. */
export const SRV_HINT_KEY = 'termpocket.vault.hint';
/** localStorage: this browser is set up (vaultkey.js writes it). */
export const SRV_FLAG_KEY = 'termpocket.vault';

export const SRV_OPEN_TEXT = 'Open the server copy';
export const SRV_PICK_TEXT = 'Choose a project to open from the server copy';
export const SRV_EMPTY_TEXT = 'There is no server copy yet. Your computers make one while they are on.';
export const SRV_TOOBIG_TEXT = "Files over 1 MB can't be saved in the server copy.";
export const SRV_TOOMANY_TEXT = 'Too many unsent changes in this project. Wait until a computer has applied them.';
export const SRV_SCM_TEXT = 'Server copy: read-only. Commit and push on a computer.';
export const SRV_PHONE_TEXT = 'The server copy opens on a larger screen for now. Use a tablet or computer browser.';
export const SRV_TERM_NOTE = 'Terminals run on your computers. This is the last output they saved.';
export const SRV_OLD_TEXT = 'Your server sent an older copy than expected.';
export const SRV_EDITED_TEXT = 'edited here';
export const SRV_HOST_TEXT = 'the server copy';
export const SRV_STATUS_SUFFIX = ' You are on the server copy.';
export const SRV_SETUP_ITEM = 'Set up this browser for when your computers are off…';
export const SRV_MENU_ITEM = 'Server copy…';
export const SRV_HINT_TEXT = 'You can set up this browser to edit your files when your computers are off.';
export const SRV_LEAVE_TEXT = 'Leave the server copy';
export const SRV_CASE_TEXT = 'A file with the same name in other letter case is already here.';
export const SRV_PLACEHOLDER_EDIT_TEXT = 'This file is not in the server copy. It cannot be changed here.';

const listNames = (names) => {
  const list = (Array.isArray(names) ? names : []).map((n) => str(n).trim()).filter(Boolean);
  return [...new Set(list)];
};
const orList = (names) => {
  const l = listNames(names);
  if (!l.length) return 'a computer';
  if (l.length === 1) return l[0];
  return `${l.slice(0, -1).join(', ')} or ${l[l.length - 1]}`;
};
const changesText = (n) => (Number(n) === 1 ? '1 change' : `${Math.max(0, Math.floor(Number(n) || 0))} changes`);

/** The offer: "WINDOWS-PC and MACBOOK are offline. You can edit the server copy of your files." (1 name / 3+ names). */
export function srvOfferText(names) {
  const l = listNames(names);
  const who = l.length === 1 ? `${l[0]} is offline.` : l.length === 2 ? `${l[0]} and ${l[1]} are offline.` : 'Your computers are offline.';
  return `${who} You can edit the server copy of your files.`;
}

/** Every computer is off and this browser is not set up. */
export const srvSetupNote = () => 'To edit while your computers are off, set up this browser while your PC or Mac is on.';

/** A project in the pick list: "updated 5 min ago on WINDOWS-PC". */
export function srvPickDetail(at, pcName, now = Date.now()) {
  const ago = updatedAgo(at, now);
  return `${ago ? `updated ${ago}` : 'updated'} on ${nameOr(pcName, 'your computer')}`;
}

/** A computer is on again: "WINDOWS-PC is on again." · with edits: "… It is applying your 3 changes." */
export function srvBackText(pcName, pending = 0) {
  const pc = nameOr(pcName, 'Your computer');
  const n = Math.max(0, Math.floor(Number(pending) || 0));
  if (!n) return `${pc} is on again.`;
  return `${pc} is on again. It is applying ${n === 1 ? 'your change' : `your ${n} changes`}.`;
}

/** After leaving: "Your changes from the server copy are on WINDOWS-PC now." */
export const srvLeftText = (pcName) => `Your changes from the server copy are on ${nameOr(pcName, 'your computer')} now.`;

/** A web edit kept as a sibling copy: "'a.js' was also changed on WINDOWS-PC. Both versions are kept there: yours is in 'a (web).js'." */
export function srvKeptBothText(path, pcName, copy) {
  const base = (p) => str(p).split(/[\\/]/).filter(Boolean).pop() || str(p);
  return `'${base(path)}' was also changed on ${nameOr(pcName, 'your computer')}. Both versions are kept there: yours is in '${base(copy) || 'a copy'}'.`;
}

/** Why a file is a placeholder (tree flag ≠ "k"). */
export const SRV_FLAG_WHY = Object.freeze({
  binary: 'binary',
  large: 'over 1 MB',
  secret: 'a secret file like .env',
  lfs: 'Git LFS',
  link: 'a symbolic link',
  module: 'a submodule',
  name: 'its name is not allowed here',
  quota: 'your server has no room',
});

/** A placeholder: "This file is not in the server copy (binary). Open it when a computer is on." */
export function srvFlagText(flag) {
  const why = Object.prototype.hasOwnProperty.call(SRV_FLAG_WHY, flag) ? SRV_FLAG_WHY[flag] : '';
  return `This file is not in the server copy${why ? ` (${why})` : ''}. Open it when a computer is on.`;
}

/**
 * Edits kept in this browser because it was set up again: the relay lets a browser change only the
 * refs it made, and the one of this project is still the earlier device's until a computer takes it.
 */
export const SRV_HELD_TEXT = 'Waiting for your PC or Mac to take your earlier changes.';

/** Why a computer has not applied a change yet: the ack's `why` of how 'waiting' (C3). */
export const SRV_WAIT_WHY = Object.freeze({
  unreadable: 'Your PC or Mac could not read these changes.',
  missing: 'Your PC or Mac could not get these changes from your server.',
  odd: 'A folder or link on your PC or Mac is in the way.',
  sparse: 'These files are outside the sparse checkout on your PC or Mac.',
  orphan: 'Your PC or Mac cannot find this project.',
});
/** A `why` word this page does not know (a newer computer). */
export const SRV_WAIT_OTHER = 'Your PC or Mac could not apply these changes yet.';

/** An ack's `why` → its sentence. */
export function srvWaitText(why) {
  return Object.prototype.hasOwnProperty.call(SRV_WAIT_WHY, why) ? SRV_WAIT_WHY[why] : SRV_WAIT_OTHER;
}

/** The `why` words of the waiting edits → their sentences, 'unreadable' first, each once. */
const waitTexts = (reasons) => {
  const words = (Array.isArray(reasons) ? reasons : []).filter((w) => typeof w === 'string' && w);
  words.sort((a, b) => (b === 'unreadable') - (a === 'unreadable'));
  return [...new Set(words.map(srvWaitText))];
};

/**
 * The status bar's remote item on the server copy → {text, tooltip}.
 * st = edits.status(tag): {state, local, sent, waiting, waitFor:[names], by?, needs?:[names], held?,
 * reasons?:[ack why words]};
 * info = {project, at (the tree's changed), pc (its computer's name), old (an older copy than expected), error?}.
 */
export function srvStatusText(st, info = {}, now = Date.now()) {
  const s = st && typeof st === 'object' ? st : {};
  const i = info && typeof info === 'object' ? info : {};
  const ago = updatedAgo(i.at, now);
  let tooltip = `The server copy of ${nameOr(i.project, 'this project')}, updated ${ago || 'some time ago'} on ${nameOr(i.pc, 'your computer')}. No terminals, Git or Claude here: they come back when a computer is on.`;
  if (i.old) tooltip += ` ${SRV_OLD_TEXT}`;
  const needs = listNames(s.needs);
  if (needs.length) tooltip += ` ${needs.join(', ')} ${needs.length === 1 ? 'needs' : 'need'} TermPocket 2.3 to take your changes.`;
  const unsent = Math.max(0, Number(s.local) || 0);
  const why = waitTexts(s.reasons);
  if (why.length) {
    const n = Math.max(1, Math.floor(Number(s.waiting) || 0));
    tooltip += ` ${changesText(n)} ${n === 1 ? 'is' : 'are'} not applied yet. ${why.join(' ')}`;
  }
  let text;
  switch (s.state) {
    case 'uploading': text = '$(sync~spin) Saving to the server copy…'; break;
    case 'waiting':
      // Waiting does not help an edit the computers cannot read: the bar says so.
      if (why.includes(SRV_WAIT_WHY.unreadable)) text = `$(warning) ${SRV_WAIT_WHY.unreadable.slice(0, -1)}`;
      else text = `$(cloud-upload) Saved to the server copy · waiting for ${orList(s.waitFor)}`;
      break;
    case 'applied': text = `$(check) Saved to the server copy · on ${nameOr(s.by, orList(s.waitFor))}`; break;
    case 'local':
      if (s.held) {
        text = `$(cloud-offline) ${SRV_HELD_TEXT.slice(0, -1)}`;
        tooltip += ` ${SRV_HELD_TEXT} ${changesText(unsent)} ${unsent === 1 ? 'stays' : 'stay'} in this browser until then.`;
      } else text = `$(cloud-offline) ${changesText(unsent)} not sent yet`;
      break;
    case 'full': text = `$(warning) The server has no room · ${changesText(unsent)} kept in this browser`; break;
    case 'error':
      text = unsent ? `$(cloud-offline) ${changesText(unsent)} not sent yet` : '$(warning) Server copy';
      if (str(i.error)) tooltip += ` ${str(i.error)}`;
      break;
    default: text = '$(cloud) Server copy';
  }
  return { text, tooltip };
}

/* ------------------------------------------------------------------ handoff (2.4) */
// The desktop app continues the other computer's terminals and Claude conversations (feature
// `handoff`, sync.handoff.*): wbterminal.js lists that computer's shelf terminals of the open folder
// ("Terminals on WINDOWS-PC (off)", "Running on MACBOOK"; the rest only with "Show Other Terminals on
// This PC"), opens them read only (termview.js) until Enter, Continue here or Continue all, and shows
// the lease banners of this computer's Claude terminals (Take back, the hand-over). workbench.js maps the
// folder for the move (sync.handoff.map, planMove maps) and makes the back offer; scm.js lists the other
// worktrees of the repository. The website never shows Continue, leases or Take back. Plain, short
// English (spec C14); remote strings are rendered as text only.

/** sync.handoff.continue and takeBack are waited for this long (the services wait ≤ 120 s for the catch-up). */
export const CONTINUE_TIMEOUT_MS = 150000;
/** The window move waits this long while the copy is still catching up from the server. */
export const CATCHUP_WAIT_MS = 60000;
/** The lease banners are asked again this often while the panel is shown (and on sync.handoff.changed). */
export const LEASE_POLL_MS = 30000;
/** A hand-over request is waited for this long (the asker deletes it after 10 min). */
export const ASK_WAIT_MS = 10 * 60 * 1000;
/** sessionStorage (per window): the terminals this window continued [{from, id, term, at}] (readContinued). */
export const CONTINUED_KEY = 'termpocket.handoff.continued';
/** sessionStorage: the terminal the TERMINAL panel selects once (a continue that switched the window here). */
export const SELECT_KEY = 'termpocket.handoff.select';
const CONTINUED_MAX = 64;
const SID_RE = /^[0-9a-f-]{36}$/;

export const CONTINUE_HERE_TEXT = 'Continue here';
export const CONTINUE_ALL_TEXT = 'Continue all';
export const START_COPY_TEXT = 'Start a copy';
export const CONTINUE_ANYWAY_TEXT = 'Continue anyway';
export const TAKE_BACK_TEXT = 'Take back';
export const KEEP_BOTH_TEXT = 'Keep both';
export const HAND_OVER_TEXT = 'Hand over';
export const KEEP_HERE_TEXT = 'Keep here';
export const CANCEL_TEXT = 'Cancel';
export const KEEP_MINE_TEXT = "Keep this computer's version";
export const STAY_HERE_TEXT = 'Stay here';
export const SHOW_EARLIER_TEXT = 'Show earlier output';
export const KEPT_BOTH_TEXT = "This copy's conversation stays on this computer only.";
export const TERMINALS_OFF_TEXT = 'Terminal output is not kept on your server. Turn it on in Welcome › Keep working when a computer is off.';
/** [Ask MACBOOK to hand it over] */
export const askText = (name) => `Ask ${nameOr(name, 'the other computer')} to hand it over`;
/** [Continue WINDOWS-PC's version as a new conversation] */
export const newVersionText = (name) => `Continue ${nameOr(name, 'the other computer')}'s version as a new conversation`;
/** [Open WINDOWS-PC in a new window] (the back offer) */
export const openInNewWindowText = (name) => `Open ${nameOr(name, 'the PC')} in a new window`;

/** This computer's engine continues terminals: it lists the feature `handoff` (a features array). */
export const hasHandoff = (features) => Array.isArray(features) && features.includes('handoff');

const objOf = (v) => (v && typeof v === 'object' && !Array.isArray(v) ? v : {});
/** "at 14:05" today, else "yesterday 14:05" / "Mon 14:05" / "Dec 3" ('' without a time). */
function atWhen(ms, now) {
  const w = whenText(ms, now);
  if (!w) return '';
  return /^\d/.test(w) ? `at ${w}` : w;
}
const sp = (s) => (s ? ` ${s}` : '');

/** The shelf item's Claude conversation id (Claude's UUID), or null. */
export function claudeSid(item) {
  const c = objOf(objOf(item).claude);
  const sid = str(c.sessionId).toLowerCase();
  return SID_RE.test(sid) ? sid : null;
}

/**
 * The folders a shelf terminal was in, the one that counts first: Claude's last folder (a worktree after
 * EnterWorktree), Claude's start folder, the shell's folder. Only absolute paths, each once.
 */
export function shelfPaths(item) {
  const t = objOf(item);
  const c = objOf(t.claude);
  const out = [];
  for (const p of [c.lastCwd, c.cwd, t.cwd]) if (splitPath(p) && !out.some((x) => samePath(x, p))) out.push(p);
  return out;
}

/** The folder Continue maps (sync.handoff.continue maps the same one), or null. */
export const shelfPath = (item) => shelfPaths(item)[0] || null;

/**
 * Splits one computer's shelf terminals into this folder's (`mine`) and the rest (the user's decision of
 * 2026-12-26: the panel lists the terminals of the open folder; the others only with "Show Other
 * Terminals on This PC"). A terminal belongs here when its folder id is this folder's on that computer
 * (scope.pcWs, the 2.3 rule), or one of its folders is inside a root of this folder on that computer
 * (scope.remoteRoots: a window that shows that computer), or one of them maps (sync.handoff.map, in
 * scope.maps by path) into this folder or one of its worktree copies (scope.localWs, scope.localPaths).
 * Without a folder (scope.folder false) every terminal is this window's.
 * → {mine, rest}, each in the given order.
 */
export function splitShelf(items, scope = {}) {
  const list = (Array.isArray(items) ? items : []).filter((t) => t && typeof t === 'object');
  const sc = objOf(scope);
  if (!sc.folder) return { mine: list, rest: [] };
  const remote = (Array.isArray(sc.remoteRoots) ? sc.remoteRoots : []).filter((r) => splitPath(r));
  const localWs = new Set((Array.isArray(sc.localWs) ? sc.localWs : []).filter((w) => str(w)));
  const localPaths = (Array.isArray(sc.localPaths) ? sc.localPaths : []).filter((r) => splitPath(r));
  const maps = sc.maps instanceof Map ? sc.maps : new Map(Object.entries(objOf(sc.maps)));
  const mine = [];
  const rest = [];
  for (const t of list) {
    let here = !!str(sc.pcWs) && t.ws === sc.pcWs;
    for (const p of here ? [] : shelfPaths(t)) {
      if (remote.some((r) => within(p, r))) { here = true; break; }
      const ans = maps.get(p);
      if (mapOk(ans) && (localWs.has(ans.ws) || localPaths.some((r) => within(ans.path, r)))) { here = true; break; }
    }
    (here ? mine : rest).push(t);
  }
  return { mine, rest };
}

/**
 * Rows merged by sessionId: the shelf items whose conversation a terminal here holds → Map item id →
 * holder ({id, title}); holders = Map sid → {id, title} (this computer's terminals and leases).
 */
export function mergeBySid(items, holders) {
  const out = new Map();
  if (!(holders instanceof Map)) return out;
  for (const t of Array.isArray(items) ? items : []) {
    const sid = claudeSid(t);
    const hold = sid ? holders.get(sid) : null;
    if (hold && str(hold.id) && t && str(t.id)) out.set(t.id, hold);
  }
  return out;
}

/** The terminals this window continued (sessionStorage CONTINUED_KEY: a JSON text or the list). */
export function readContinued(raw) {
  let v = raw;
  if (typeof v === 'string') { try { v = JSON.parse(v); } catch { return []; } }
  return (Array.isArray(v) ? v : []).filter((r) => r && typeof r === 'object' && str(r.from) && str(r.id) && str(r.term))
    .map((r) => ({ from: r.from, id: r.id, term: r.term, at: Number(r.at) || 0 })).slice(-CONTINUED_MAX);
}

/** The list with `rec` added ({from, id, term, at}; the same shelf terminal once, newest last, ≤ 64). */
export function addContinued(list, rec) {
  const r = objOf(rec);
  const prev = readContinued(list).filter((x) => !(x.from === r.from && x.id === r.id) && x.term !== r.term);
  return readContinued([...prev, r]);
}

/** How many continued terminals still run here (sessions: this computer's pty.list; dormant/exited ones do not). */
export function continuedLive(list, sessions) {
  const live = new Set((Array.isArray(sessions) ? sessions : [])
    .filter((s) => s && typeof s === 'object' && str(s.id) && !s.exited && !s.dormant).map((s) => s.id));
  return new Set(readContinued(list).filter((r) => live.has(r.term)).map((r) => r.term)).size;
}

/** A tab of the other computer's terminal: "build · from WINDOWS-PC". */
export const shelfTabTitle = (title, pcName) => `${nameOr(title, 'Terminal')} · from ${nameOr(pcName, 'the PC')}`;

/** The panel section: "Terminals on WINDOWS-PC (off)" · "Running on MACBOOK" (that computer is on). */
export const shelfSectionText = (pcName, online = false) => (online
  ? `Running on ${nameOr(pcName, 'the other computer')}`
  : `Terminals on ${nameOr(pcName, 'the PC')} (off)`);

/** The group of its other terminals (Show Other Terminals on This PC): "Other terminals on WINDOWS-PC (off)". */
export const shelfOthersText = (pcName, online = false) => (online
  ? `Other terminals running on ${nameOr(pcName, 'the other computer')}`
  : `Other terminals on ${nameOr(pcName, 'the PC')} (off)`);

/** A row of the other computer that is on (read only, ≤ 5 min old): "· last output 14:02 · Claude". */
export function runningRowText(item, now = Date.now()) {
  const when = whenText(objOf(item).at, now);
  return `${when ? `· last output ${when}` : '· running'}${claudeSid(item) ? ' · Claude' : ''}`;
}

/**
 * The description of a shelf row: "· from 14:02 · Claude" (the computer is off), runningRowText (on),
 * "· Not from WINDOWS-PC's TermPocket" (written by another device: no Continue), or with a terminal
 * here that holds the same conversation (o.held {title}): "· Continue in your terminal build".
 */
export function shelfRowDesc(item, { pcName = '', online = false, held = null, now = Date.now() } = {}) {
  const t = objOf(item);
  if (t.trusted === false) return `· ${continueText('untrusted', { name: pcName })}`;
  if (held && typeof held === 'object') return `· ${continueText('sameHere', { title: held.title })}`;
  if (online) return runningRowText(t, now);
  const when = whenText(t.at, now);
  return `${when ? `· from ${when}` : '· last output'}${claudeSid(t) ? ' · Claude' : ''}`;
}

// The flags ptyd carries (crates/ptyd/src/claude.rs CARRIED) and what crosses computers (spec C11.5).
const FLAG_VALUE = new Set(['--model', '--permission-mode', '--add-dir', '--mcp-config', '--plugin-dir', '--agent',
  '--allowedTools', '--allowed-tools', '--disallowedTools', '--disallowed-tools']);
const FLAG_KEPT = new Set(['--model', '--permission-mode', '--dangerously-skip-permissions', '--agent',
  '--allowedTools', '--allowed-tools', '--disallowedTools', '--disallowed-tools']);

/**
 * What a Claude resume on this computer carries of the other computer's flags (the banner's preview of
 * the services' carry_args, C11.5): --mcp-config and --plugin-dir are dropped, --add-dir is kept only
 * when its folder maps to a folder here (mapped: Map or {path: local path}; rewritten), other flags
 * are dropped. → {kept: [tokens], dropped: [flag names, each once]}.
 */
export function carryPreview(args, mapped = null) {
  const list = (Array.isArray(args) ? args : []).filter((s) => typeof s === 'string').slice(0, 32);
  const look = (p) => (mapped instanceof Map ? mapped.get(p) : objOf(mapped)[p]);
  const kept = [];
  const dropped = [];
  const drop = (f) => { if (!dropped.includes(f)) dropped.push(f); };
  for (let i = 0; i < list.length; i++) {
    const tok = list[i];
    if (!tok.startsWith('--')) continue; // a value whose flag was not carried
    const eq = tok.indexOf('=');
    const flag = eq > 0 ? tok.slice(0, eq) : tok;
    let value = eq > 0 ? tok.slice(eq + 1) : null;
    if (value === null && FLAG_VALUE.has(flag) && i + 1 < list.length && !list[i + 1].startsWith('--')) value = list[++i];
    if (flag === '--add-dir') {
      const to = value !== null ? look(value) : null;
      if (typeof to === 'string' && splitPath(to)) kept.push(flag, to);
      else drop(flag);
      continue;
    }
    if (!FLAG_KEPT.has(flag)) { drop(flag); continue; }
    if (!FLAG_VALUE.has(flag)) kept.push(flag);
    else if (value !== null) kept.push(flag, value);
  }
  return { kept, dropped };
}

/** "Not carried: --mcp-config, --plugin-dir" ('' when nothing was dropped). */
export function carriedText(dropped) {
  const l = listNames(dropped);
  return l.length ? `Not carried: ${l.join(', ')}` : '';
}

/** The command line a Claude continue types: "claudea --resume … --model opus" (cmd: claudeLaunch, default claude). */
export function launchLine(cmd, kept = []) {
  const c = /^[A-Za-z0-9._-]{1,64}$/.test(str(cmd)) ? cmd : 'claude';
  const q = (s) => (/[\s"']/.test(s) ? `"${s.replace(/"/g, '\\"')}"` : s);
  const flags = (Array.isArray(kept) ? kept : []).filter((s) => typeof s === 'string' && s).map(q);
  return `${c} --resume …${flags.length ? ` ${flags.join(' ')}` : ''}`;
}

/**
 * The banner of a shelf terminal opened read only → its lines. o: {pcName, online, cmd (the launch
 * command for its config dir), kept, dropped (carryPreview), now}.
 *   shell:  "Last output from WINDOWS-PC at 14:02. Press Enter to continue here."
 *   Claude: "Claude conversation from WINDOWS-PC. Press Enter to continue it here. Runs: claudea --resume …
 *           --model opus" · "Not carried: --mcp-config" · "Claude may ask you to trust this folder the first time."
 *   on:     "Last output from MACBOOK at 14:02. It still runs on MACBOOK: this is a read-only copy."
 *   another device: "Not from WINDOWS-PC's TermPocket" and when the output is from.
 */
export function shelfTabBanner(item, { pcName = '', online = false, cmd = '', kept = [], dropped = [], now = Date.now() } = {}) {
  const t = objOf(item);
  const pc = nameOr(pcName, 'the PC');
  const last = `Last output from ${pc}${sp(atWhen(t.at, now))}.`;
  if (t.trusted === false) return [continueText('untrusted', { name: pc }), last];
  if (online) return [`${last} It still runs on ${pc}: this is a read-only copy.`];
  if (!claudeSid(t)) return [`${last} Press Enter to continue here.`];
  return [
    `Claude conversation from ${pc}. Press Enter to continue it here. Runs: ${launchLine(cmd, kept)}`,
    carriedText(dropped),
    'Claude may ask you to trust this folder the first time.',
  ].filter(Boolean);
}

const mbText = (bytes, digits) => {
  const v = Math.max(0, Number(bytes) || 0) / 1048576;
  return String(digits ? Math.round(v * 10) / 10 : Math.round(v));
};

/**
 * The texts of Continue (spec C14 U2) by kind: catchup {done, total} · conversation {done, total}
 * (bytes) · noCopy {here} · noCfg {cfg, here} · stale · tail {n} · offLive {name} · maybeRunning {name}
 * · sameHere {title} · busy · diverged · untrusted {name} · lease {name, at} · terminalsOff. '' for an
 * unknown kind.
 */
export function continueText(kind, o = {}) {
  const x = objOf(o);
  const name = nameOr(x.name, 'the other computer');
  switch (kind) {
    case 'catchup': {
      // "(2 of 5 projects)" only when there is more than one project (a Continue's own catch-up is 1).
      const total = Math.max(0, Math.floor(Number(x.total) || 0));
      const done = Math.min(total, Math.max(0, Math.floor(Number(x.done) || 0)));
      return total > 1 ? `Catching up from your server (${done} of ${total} projects)…` : 'Catching up from your server…';
    }
    case 'conversation': {
      const total = Number(x.total) || 0;
      if (!(total > 0)) return 'Getting the conversation…';
      const digits = total < 10 * 1048576 ? 1 : 0;
      return `Getting the conversation (${mbText(Math.min(Number(x.done) || 0, total), digits)} of ${mbText(total, digits)} MB)…`;
    }
    case 'noCopy': return `There is no copy of this folder on ${inSentence(x.here)}. The terminal starts in your home folder.`;
    case 'noCfg': return `The Claude settings folder ${nameOr(x.cfg, '.claude')} is not on ${inSentence(x.here)}. Using ~/.claude.`;
    case 'stale': return 'This copy may be missing the last changes.';
    case 'tail': {
      const n = Math.max(1, Math.floor(Number(x.n) || 0));
      return n === 1 ? 'The last line here never reached your server. It is saved as a copy.'
        : `The last ${n} lines here never reached your server. They are saved as a copy.`;
    }
    case 'offLive': return `${name} went off while Claude was running there. Its last messages may be missing.`;
    case 'maybeRunning': return `Claude may still be running on ${name}.`;
    case 'sameHere': return `Continue in your terminal ${nameOr(x.title, 'Terminal')}`;
    case 'busy': return 'Claude already runs this conversation in another terminal here.';
    case 'diverged': return 'This conversation changed on both computers.';
    case 'untrusted': return `Not from ${nameOr(x.name, 'the PC')}'s TermPocket`;
    case 'lease': return `Continued on ${name}${sp(atWhen(x.at, x.now))}`;
    case 'terminalsOff': return TERMINALS_OFF_TEXT;
    default: return '';
  }
}

// The note codes of sync.handoff.continue / takeBack answers (notes: [{code, text}]; a code alone, a
// text, or a list of them from an older answer). The services' codes: NO_COPY, NO_CFG, MAYBE_STALE,
// TAIL_SAVED, WENT_OFF, DIVERGED.
const NOTE_KINDS = {
  NO_COPY: 'noCopy', NOCOPY: 'noCopy', NO_CFG: 'noCfg', NOCFG: 'noCfg', CFG: 'noCfg', STALE: 'stale', CATCHUP: 'stale',
  MAYBE_STALE: 'stale', TAIL: 'tail', SAVED: 'tail', TAIL_SAVED: 'tail', OFF_LIVE: 'offLive', OFFLIVE: 'offLive',
  WENT_OFF: 'offLive', DIVERGED: 'diverged',
};
const noteParts = (note) => (Array.isArray(note) ? note : note == null ? [] : [note]).slice(0, 8);
const noteKind = (n) => {
  const code = typeof n === 'string' ? n : str(objOf(n).code);
  return /^[A-Z][A-Z_]*$/.test(code) && Object.prototype.hasOwnProperty.call(NOTE_KINDS, code) ? NOTE_KINDS[code] : null;
};

/** An answer's notes: `notes` ([{code, text}]), else the older `note` (a text, a code or a list), else none. */
export const notesOf = (ans) => {
  const a = objOf(ans);
  return Array.isArray(a.notes) ? a.notes : a.note != null ? a.note : [];
};

/**
 * The notes of a continue / takeBack answer → their sentences (each once). A note with a text is shown
 * as the services wrote it (the C14 text, with this computer's own word and the real settings folder);
 * only a code without a text becomes the C14 text here (o: {here, name} fill in this computer's label
 * and the other computer's name; an object note's own cfg / n / name win). A plain string that is not a
 * code is kept as it is. At most 300 characters each.
 */
export function noteTexts(note, o = {}) {
  const out = [];
  for (const n of noteParts(note)) {
    const kind = noteKind(n);
    let text = typeof n === 'string' ? (kind ? '' : n) : str(objOf(n).text);
    text = text.trim().slice(0, 300);
    if (!text && kind) {
      const x = objOf(n);
      text = continueText(kind, { ...objOf(o), ...x, cfg: x.cfg || x.cfgName || objOf(o).cfg, n: x.n || x.lines, name: x.name || objOf(o).name });
    }
    if (text && !out.includes(text)) out.push(text);
  }
  return out;
}

/** The answer's note says the conversation changed on both computers (the Diverged choice follows). */
export function isDivergedNote(note) {
  return noteParts(note).some((n) => noteKind(n) === 'diverged'
    || (typeof n === 'string' && n.startsWith(continueText('diverged'))));
}

/**
 * The texts of Take back by kind: getting {name} · holderLive {name} · waiting {name} · kept {name} ·
 * exitFirst · shellBusy · asks {name} (on the holder) · diverged.
 */
export function takeBackText(kind, o = {}) {
  const name = nameOr(objOf(o).name, 'the other computer');
  switch (kind) {
    case 'getting': return `Getting the newer conversation from ${name}…`;
    case 'holderLive': return `${name} is still running this conversation.`;
    case 'waiting': return `Waiting for ${name} to hand it over…`;
    case 'kept': return `${name} keeps this conversation.`;
    case 'exitFirst': return 'Exit Claude here first (type /exit), then press Take back.';
    case 'shellBusy': return 'Close the program in this terminal first, then Take back.';
    case 'asks': return `${name} asks to continue this conversation.`;
    case 'diverged': return continueText('diverged');
    default: return '';
  }
}

/**
 * The banner of a terminal here whose conversation is held elsewhere (a sync.handoff.leases entry
 * {id, sid, state, holder?, name?, at?, live?, kept?}, with `ask` {machineId, name, at} added from
 * sync.handoff.get claudeStatus.requests) → null (mine, waiting, or nothing to say) or
 * {text, actions: ['takeBack'|'continueHere'|'keepBoth'|'handOver'|'keepHere'], tone}. o.running: Claude
 * still runs here (the sleep case); kept: Keep both was chosen (the lease's `kept`, or o.kept as the
 * instant echo). A hand-over request (ask: {name} or {from: {name}}) on the holder comes first.
 */
export function leaseText(lease, { now = Date.now(), running = false, kept = false } = {}) {
  const l = objOf(lease);
  const ask = objOf(l.ask || l.asked);
  if ((l.state === 'mine' || !l.state) && (str(ask.name) || str(objOf(ask.from).name) || str(ask.machineId))) {
    return { text: takeBackText('asks', { name: str(ask.name) || objOf(ask.from).name }), actions: ['handOver', 'keepHere'], tone: 'info' };
  }
  if (kept || l.kept === true) return { text: KEPT_BOTH_TEXT, actions: [], tone: 'info' };
  const name = nameOr(l.name, 'the other computer');
  const w = sp(atWhen(l.at, now));
  switch (l.state) {
    case 'elsewhere':
      if (running) {
        return {
          text: `This conversation continued on ${name}${w}. Typing here makes two versions. Exit Claude here (type /exit), then press Take back.`,
          actions: ['takeBack'], tone: 'warn',
        };
      }
      return { text: `Continued on ${name}${w}`, actions: ['takeBack'], tone: 'info' };
    case 'held':
      return { text: `This conversation continued on ${name}${w}. Claude here was stopped mid-step.`, actions: ['takeBack', 'keepBoth'], tone: 'warn' };
    case 'unknown':
      return { text: 'Could not check if this conversation continued on another computer.', actions: ['continueHere'], tone: 'warn' };
    default: return null;
  }
}

/** The worktrees of git.worktrees {ws} other than this folder's own (no bare or prunable ones). */
export function otherWorktrees(res) {
  const list = Array.isArray(objOf(res).list) ? res.list : [];
  return list.filter((w) => w && typeof w === 'object' && !w.current && !w.bare && !w.prunable && splitPath(w.path));
}

const baseOf = (p) => { const s = splitPath(p); return s && s.segs.length ? s.segs[s.segs.length - 1] : ''; };

/** The Source Control section's title (D7). */
export const WORKTREES_TITLE = 'Other worktrees of this repository';

/**
 * A row of "Other worktrees of this repository": "app-fix · fix-login · 3 changes", "… · 2 commits not
 * pushed", "app-old · detached" (git.worktrees list entry {path, name, branch?, detached, changes, ahead}).
 */
export function worktreeRowText(w) {
  const x = objOf(w);
  const parts = [nameOr(x.name, baseOf(x.path) || 'worktree')];
  if (x.detached) parts.push('detached');
  else if (str(x.branch)) parts.push(x.branch);
  const ch = Math.max(0, Math.floor(Number(x.changes) || 0));
  if (ch) parts.push(ch >= 999 ? '999+ changes' : ch === 1 ? '1 change' : `${ch} changes`);
  const ah = Math.max(0, Math.floor(Number(x.ahead) || 0));
  if (ah) parts.push(ah === 1 ? '1 commit not pushed' : `${ah} commits not pushed`);
  return parts.join(' · ');
}

/** The linked worktree (not the main one, not this folder's own) that holds `path`, innermost first, or null. */
export function worktreeOf(path, list) {
  if (!splitPath(path)) return null;
  const wts = (Array.isArray(list) ? list : []).filter((w) => w && typeof w === 'object' && !w.main && !w.current && !w.bare && splitPath(w.path));
  const hits = wts.filter((w) => within(path, w.path)).sort((a, b) => depthOf(b.path) - depthOf(a.path));
  return hits[0] || null;
}

/**
 * A terminal tab's suffix (D7): " · worktree app-fix" when the first of `paths` (its folder, Claude's
 * last folder) that is inside a linked worktree is; '' otherwise. list: git.worktrees list entries.
 */
export function worktreeTabSuffix(paths, list) {
  for (const p of Array.isArray(paths) ? paths : [paths]) {
    const w = worktreeOf(p, list);
    if (w) return ` · worktree ${nameOr(w.name, baseOf(w.path) || 'worktree')}`;
  }
  return '';
}

/**
 * The checkout (any entry of git.worktrees: a linked worktree, the main one or this folder's own) a terminal
 * of this computer belongs to, or null: the one whose folder id it has, else the innermost one that holds
 * its folder (where it is now, where it was when the PC restarted, where it started).
 */
export function worktreeOfTerm(t, list) {
  const x = objOf(t);
  const wts = (Array.isArray(list) ? list : []).filter((w) => w && typeof w === 'object' && !w.bare && splitPath(w.path));
  const own = str(x.ws) ? wts.find((w) => w.ws === x.ws) : null;
  if (own) return own;
  for (const p of [x.cwdNow, objOf(x.dormant).lastCwd, x.cwd]) {
    if (typeof p !== 'string' || !splitPath(p)) continue;
    const hit = wts.filter((w) => within(p, w.path)).sort((a, b) => depthOf(b.path) - depthOf(a.path))[0];
    if (hit) return hit;
  }
  return null;
}

/** "Made worktree app-fix on branch fix-login, like on WINDOWS-PC." (a worktree copy made here) */
export const worktreeMadeText = (name, branch, pcName) => `Made worktree ${nameOr(name, 'worktree')} on branch ${nameOr(branch, 'main')}, like on ${nameOr(pcName, 'the PC')}.`;
/** "Waiting: branch fix-login is in use in another folder here." */
export const worktreeWaitText = (branch) => `Waiting: branch ${nameOr(branch, 'main')} is in use in another folder here.`;

/**
 * The back offer of a copy window that holds terminals continued here: "WINDOWS-PC is back. 2 terminals
 * you continued here keep running on this Mac." ([Stay here] [Open WINDOWS-PC in a new window]); with
 * none, backText. pc: a name or {name}; here: this computer's label ("This Mac").
 */
export function backOfferText(pc, n = 0, here = 'this computer') {
  const name = typeof pc === 'object' && pc ? pc.name : pc;
  const k = Math.max(0, Math.floor(Number(n) || 0));
  if (!k) return backText(name);
  return `${nameOr(name, 'The PC')} is back. ${k === 1 ? '1 terminal you continued here keeps' : `${k} terminals you continued here keep`} running on ${inSentence(here)}.`;
}
