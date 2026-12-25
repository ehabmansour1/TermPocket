// Work continues when the PC is off (always-on): the pure helpers of the desktop UI. A PC path mapped
// into the copy on this computer, the 30 s offline rule, the copy of a PC folder (this computer's
// sync.links: peer.machineId = the PC, peer.ws = the PC's folder), where each unsaved file goes when a
// window moves to the copy, and the texts of the copies (sync.mirror.get) and of the PC's shelf
// terminals (sync.shelf.list: their last output, read only). Used by apps/desktop/ui/workbench.js and
// switcher.js, pcs.js and wbterminal.js; the website's Code tab (web/js/code.js, step 2) uses the
// helpers at the end, and the texts of the server copy (step 3: code.js, scm.js, srvterm.js,
// source-server.js) close the file. No DOM access at module level (agent/test/alwayson.test.mjs and
// alwayson-web.test.mjs import it in Node).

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
 * → {target, puts: [{path, ws, to}], left: [path]}: target = the copy to switch to (the one holding the
 * folder's first root, else the one most files go to, else the first), null when there is no copy;
 * each put = the copy's ws and the path there; left = files with no place (no copy, or the PC's top
 * folder for them is not known — the window then must not move without asking).
 */
export function planMove({ paths = [], pcLinks = null, localLinks = [], pcEngineId = null, thisEngineId = null, pcWs = null, roots = [] } = {}) {
  const files = (Array.isArray(paths) ? paths : []).filter((p) => typeof p === 'string' && p);
  const copies = copiesOf(localLinks, pcEngineId, pcWs);
  if (!copies.length) return { target: null, puts: [], left: files };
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
    if (!done) left.push(path);
  }
  const root0 = (Array.isArray(roots) ? roots : []).find((r) => typeof r === 'string' && r) || null;
  let target = null;
  if (root0) {
    // The innermost repository holding the root, else one inside the folder.
    const hit = pairs.find((pr) => mapPath(root0, pr.top, pr.copy.root)) || pairs.find((pr) => mapPath(pr.top, root0, pr.top));
    if (hit) target = hit.copy;
  }
  if (!target && counts.size) target = [...counts.entries()].sort((a, b) => b[1] - a[1])[0][0];
  return { target: target || copies[0], puts, left };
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
