// Work continues when the PC is off (always-on): the pure helpers of the desktop UI. A PC path mapped
// into the copy on this computer, the 30 s offline rule, the copy of a PC folder (this computer's
// sync.links: peer.machineId = the PC, peer.ws = the PC's folder), where each unsaved file goes when a
// window moves to the copy, and the texts of the copies (sync.mirror.get) and of the PC's shelf
// terminals (sync.shelf.list: their last output, read only). Used by apps/desktop/ui/workbench.js and
// switcher.js, pcs.js and wbterminal.js. No DOM access at module level (agent/test/alwayson.test.mjs
// imports it in Node).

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
