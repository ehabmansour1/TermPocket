// Welcome › "Server copy for the website" (always-on step 3, PROTOCOL §10.15.2) of the desktop app,
// in windows of this computer while its TermPocket lists the feature `syncWeb` (welcome.js gives the
// slot). When every computer is off, the website opens the copy of the projects that the computers
// keep encrypted on the relay, and edits it; the edits reach the computers when they are on again.
//
//   createWebCopy({wb, conn, bridge, onRotate?, isShown?}) → {node, refresh(), render(), dispose()}
//       the card: the switch "Let the website edit my projects when my computers are off"
//       (sync.web.set here and, through bridge.pcCall, on every saved computer that has it: an older
//       TermPocket answers "unknown method" and is left alone; one that cannot be reached is set
//       when this page reaches it later), the status (sync.web.get), the website's changes that wait
//       for this computer, and the browsers that can open the copy (syncnet.webList) with Remove
//       (syncnet.webRemove). Turning it off while changes wait asks first.
//   applySwitch / loadWeb / webPending / removeWebBrowser: the calls behind the card (fakes in tests).
//   Pure helpers (agent/test/webcopy.test.mjs): webStatusText, budgetText, browserRowText,
//   pendingText, peersToSet and the texts welcome.js uses (rotate dialog, "<name> can now open …").
//
// The sync key and the sync code never pass through here: the website asks for the sync code itself
// (its Server copy panel). Remote strings (browser names, paths, details) are rendered with
// textContent only (h() children). No Tauri code; no DOM access at module level.

import { h, setChildren, store } from '../ui.js';
import { ci } from './base.js';
import { cacheGet } from '../routes.js';
import { kidText, agoText } from './sync.js';

export const WEB_FEATURE = 'syncWeb';
const GET_MS = 15000;
const SET_MS = 45000;          // turning off applies the website's waiting changes first (up to 30 s)
const LIST_MS = 15000;
const REMOVE_MS = 20000;
const PENDING_MS = 8000;       // the rotate dialog waits at most this long for sync.web.get
const PEER_RETRY_MS = 10 * 60 * 1000;
const PEER_PENDING_MAX_MS = 7 * 24 * 3600 * 1000;
const REFRESH_DEBOUNCE_MS = 400;
const MB = 1048576;
const LOCAL_ID = 'local';
const WEB_ID_RE = /^web_[0-9a-f]{20}$/;
const KID_RE = /^[0-9a-f]{16}$/i;
const FINAL = new Set(['saved', 'merged', 'same', 'copy', 'kept']);
const peerKey = (id) => `webcopy.peerPending.${id}`;

export const TITLE_TEXT = 'Server copy for the website';
export const SWITCH_TEXT = 'Let the website edit my projects when my computers are off';
export const LEAD_TEXT = 'Your computers keep a copy of your projects encrypted on your server. When they are all off, the website can open that copy and edit its text files. The edits reach this computer when it is on again.';
/** D9 (2.4): the website's page comes from your server, so whoever controls the server controls that page. */
export const WARN_TEXT = 'The website copy is served by your server. Anyone who controls your server can change that page and read what you open there. On a shared host, keep this off.';
export const SETUP_HINT = 'To set up a browser, open the website while this computer is on: Computers › Set up this browser for when your computers are off…';
export const REMOVED_TEXT = 'It still knows your sync code. To lock it out for good, rotate the sync key.';
export const STATE_TEXT = Object.freeze({
  off: 'Off on this computer.',
  old: 'Your server needs relay 1.4 for this.',
  nokey: 'Set up Upload/Get first: the copy is encrypted with your sync code.',
  full: 'Your server has no room for more copies.',
  partial: 'Some files are not in the copy (no room).',
});
const WHY_TEXT = {
  missing: 'its content is not on your server',
  odd: 'a folder or link is in the way',
  sparse: 'outside the sparse checkout',
  orphan: 'no matching project on this computer',
  unreadable: 'it cannot be opened here',
};
const ICON = { ok: 'cloud', warn: 'warning', err: 'error', off: 'circle-large-outline' };

const errText = (err) => (err && err.message) || String(err || 'Unknown error');
const cleanText = (s, max = 64) => String(s ?? '').replace(/[\u0000-\u001f\u007f]/g, ' ').replace(/\s+/g, ' ').trim().slice(0, max);
const count = (n) => { const v = Math.floor(Number(n)); return Number.isFinite(v) && v > 0 ? v : 0; };
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
const own = (o, k) => !!o && typeof o === 'object' && Object.prototype.hasOwnProperty.call(o, k);
const toMs = (ts) => { const n = Number(ts); if (!Number.isFinite(n) || n <= 0) return 0; return n < 1e12 ? n * 1000 : n; };

/** The connection's engine lists `feature` (auth result features, kept current by features.changed). */
export function hasFeature(conn, feature) {
  return !!(conn && conn.info && Array.isArray(conn.info.features) && conn.info.features.includes(feature));
}

/** "A, B and C". */
export function joinNames(names) {
  const list = (Array.isArray(names) ? names : []).map((n) => String(n)).filter(Boolean);
  if (list.length <= 1) return list[0] || '';
  return `${list.slice(0, -1).join(', ')} and ${list[list.length - 1]}`;
}

/* ------------------------------------------------------------------ status texts */

/** Bytes → "42 MB" · "less than 1 MB" · "1.5 GB" · "0 MB". */
export function mbText(bytes) {
  const n = Number(bytes);
  if (!Number.isFinite(n) || n <= 0) return '0 MB';
  if (n < MB) return 'less than 1 MB';
  const mb = n / MB;
  if (mb >= 1024) {
    const gb = mb / 1024;
    return `${gb >= 10 ? Math.round(gb) : Math.round(gb * 10) / 10} GB`;
  }
  return `${Math.round(mb)} MB`;
}

/** sync.web.get budget {limit, used, files} → "Uses 42 MB of 64 MB on your server" ('' when unknown). */
export function budgetText(budget) {
  const b = budget && typeof budget === 'object' ? budget : {};
  const used = Number(b.used);
  if (b.used === null || b.used === undefined || !Number.isFinite(used) || used < 0) return '';
  const limit = Number(b.limit);
  return Number.isFinite(limit) && limit > 0
    ? `Uses ${mbText(used)} of ${mbText(limit)} on your server`
    : `Uses ${mbText(used)} on your server`;
}

/** A project of sync.web.get that is not (fully) in the copy for another reason than room → text | ''. */
function projectProblem(p) {
  const name = cleanText(p.name, 128) || 'A project';
  if (p.state === 'too-big') return `${name} is too big for the copy (more than 20,000 files or 5,000 changed files).`;
  if (p.state === 'error') {
    const why = cleanText(p.why, 200);
    return `${name} could not be copied${why ? `: ${why}` : ''}.`;
  }
  return '';
}

/**
 * sync.web.get → the status lines [{tone: 'ok'|'warn'|'err'|'off', text}]: off, the relay is older
 * than 1.4, no sync key, no room, an error; else "Uses 42 MB of 64 MB on your server · 12 projects",
 * then "Some files are not in the copy (no room)." when a project is only partly kept, then the
 * projects that are too big or failed (at most 3).
 */
export function webStatusText(get) {
  const g = get && typeof get === 'object' ? get : null;
  if (!g) return [];
  const state = typeof g.state === 'string' && g.state ? g.state : (g.on === true ? 'ok' : 'off');
  if (g.on !== true || state === 'off') return [{ tone: 'off', text: STATE_TEXT.off }];
  if (state === 'old') return [{ tone: 'warn', text: STATE_TEXT.old }];
  if (state === 'nokey') return [{ tone: 'warn', text: STATE_TEXT.nokey }];
  const projects = Array.isArray(g.projects) ? g.projects.filter((p) => p && typeof p === 'object') : [];
  const n = projects.length;
  const sum = [budgetText(g.budget), n ? plural(n, 'project') : 'no projects yet'].filter(Boolean).join(' · ');
  const lines = [];
  if (state === 'ok' || state === 'partial') lines.push({ tone: 'ok', text: sum });
  else {
    if (state === 'full') lines.push({ tone: 'err', text: STATE_TEXT.full });
    else if (state === 'error') {
      const detail = cleanText(g.detail, 200);
      lines.push({ tone: 'err', text: detail ? `The copy could not be updated: ${detail}` : 'The copy could not be updated. TermPocket tries again later.' });
    } else lines.push({ tone: 'off', text: `Server copy: ${cleanText(state, 32)}` });
    lines.push({ tone: 'off', text: sum });
  }
  const partial = state === 'partial' || projects.some((p) => p.state === 'partial' || p.state === 'full');
  if (partial && state !== 'full') lines.push({ tone: 'warn', text: STATE_TEXT.partial });
  for (const t of projects.map(projectProblem).filter(Boolean).slice(0, 3)) lines.push({ tone: 'warn', text: t });
  return lines;
}

/** Why a change from the website waits (C3 `why`) → plain words ('' for none or an unknown one). */
export function whyText(why) {
  return typeof why === 'string' && own(WHY_TEXT, why) ? WHY_TEXT[why] : '';
}

/** The files of sync.web.get edits that are not applied yet → [{path: 'project/rel', why}]. */
export function waitingFiles(edits) {
  const out = [];
  for (const e of Array.isArray(edits) ? edits : []) {
    if (!e || typeof e !== 'object' || e.state === 'applied') continue;
    const project = e.project && typeof e.project === 'object' ? cleanText(e.project.name, 128) : '';
    for (const f of Array.isArray(e.files) ? e.files : []) {
      if (!f || typeof f !== 'object' || typeof f.path !== 'string' || !f.path) continue;
      const how = typeof f.how === 'string' && f.how ? f.how : 'waiting';
      if (FINAL.has(how)) continue;
      const why = typeof f.why === 'string' && f.why ? f.why : (e.state === 'orphan' || e.state === 'unreadable' ? e.state : null);
      out.push({ path: project ? `${project}/${f.path}` : f.path, why });
    }
  }
  return out;
}

/**
 * "3 changes from the website are waiting: my-repo/src/a.js (outside the sparse checkout) and 2
 * more" ('' when nothing waits). `pending` (sync.web.get pending) is the count when the edits list
 * no files.
 */
export function pendingText(edits, pending = 0) {
  const files = waitingFiles(edits);
  // sync.web.get `pending` counts every file not applied yet (the edits' lists may be cut): the
  // same number as the question before turning off.
  const n = Math.max(files.length, count(pending));
  if (!n) return '';
  const head = `${plural(n, 'change')} from the website ${n === 1 ? 'is' : 'are'} waiting`;
  if (!files.length) return `${head} for this computer.`;
  const first = files[0];
  const why = whyText(first.why);
  return `${head}: ${first.path}${why ? ` (${why})` : ''}${n > 1 ? ` and ${n - 1} more` : ''}`;
}

/** Edits that this computer cannot open (another sync key?) → one sentence or ''. */
export function unreadableText(edits) {
  const names = [];
  for (const e of Array.isArray(edits) ? edits : []) {
    if (!e || typeof e !== 'object' || e.state !== 'unreadable') continue;
    const name = cleanText(e.browser && e.browser.name) || 'a browser';
    if (!names.includes(name)) names.push(name);
  }
  if (!names.length) return '';
  return `Changes from ${joinNames(names)} cannot be opened on this computer. That browser may use an old sync code.`;
}

/** Applied changes that kept both versions or kept the local file → at most `max` sentences. */
export function appliedNotes(edits, max = 3) {
  const out = [];
  for (const e of Array.isArray(edits) ? edits : []) {
    if (!e || typeof e !== 'object') continue;
    const project = e.project && typeof e.project === 'object' ? cleanText(e.project.name, 128) : '';
    for (const f of Array.isArray(e.files) ? e.files : []) {
      if (out.length >= max) return out;
      if (!f || typeof f !== 'object' || typeof f.path !== 'string' || !f.path) continue;
      const path = project ? `${project}/${f.path}` : f.path;
      if (f.how === 'copy' && typeof f.copy === 'string' && f.copy) out.push(`Both versions of ${path} are kept: the website's is in '${f.copy}'.`);
      else if (f.how === 'kept') out.push(`${path} was deleted on the website but changed here: it is kept.`);
    }
  }
  return out;
}

/** A syncnet.webList browser → {name, sub: "key bdf3 01ef · seen 2 h ago"}. */
export function browserRowParts(b, now = Date.now()) {
  const o = b && typeof b === 'object' ? b : {};
  const name = cleanText(o.name) || 'A browser';
  const notes = [];
  if (typeof o.kid === 'string' && KID_RE.test(o.kid)) notes.push(kidText(o.kid));
  const seen = toMs(o.lastSeen) ? agoText(toMs(o.lastSeen), now) : '';
  notes.push(seen ? `seen ${seen}` : 'not used yet');
  return { name, sub: notes.join(' · ') };
}

/** "<name> · key bdf3 01ef · seen 2 h ago". */
export function browserRowText(b, now = Date.now()) {
  const p = browserRowParts(b, now);
  return `${p.name} · ${p.sub}`;
}

/** A syncnet.devices row that is a browser device (relay 1.4 kind, or its web_ machine id). */
export function isBrowserDevice(d) {
  return !!d && typeof d === 'object' && (d.kind === 'browser' || (typeof d.machineId === 'string' && WEB_ID_RE.test(d.machineId)));
}

/** "The website has 3 changes waiting for this computer. Turn this off anyway?" */
export function offPendingText(n) {
  return `The website has ${plural(count(n), 'change')} waiting for this computer. Turn this off anyway?`;
}
export const OFF_PENDING_DETAIL = 'They are applied first when possible.';

/** The Rotate sync key dialog's extra sentence while the website's changes wait ('' for none). */
export function rotatePendingText(n) {
  const k = count(n);
  if (!k) return '';
  return `The website has ${plural(k, 'change')} that no computer has applied yet. They are saved on this computer as copies first.`;
}

/** The notice after a browser was set up through this computer. */
export function enrolledText(name) {
  return `${cleanText(name) || 'A browser'} can now open the server copy.`;
}

/* ------------------------------------------------------------------ the other computers */

/**
 * The saved computers (machines_list) on which the switch is set too → [{id, name}]: not this
 * computer, one per engine. `features`: what is known of each saved computer's features (id →
 * string[], or a function id → string[]|undefined); one known without `syncWeb` is left out, an
 * unknown one is tried (bridge.pcCall gives no features: an older TermPocket answers "unknown
 * method" and is then known without it).
 */
export function peersToSet(machines, features = {}) {
  const known = (id) => (typeof features === 'function' ? features(id) : own(features, id) ? features[id] : undefined);
  const ids = new Set();
  const engines = new Set();
  const out = [];
  for (const m of Array.isArray(machines) ? machines : []) {
    if (!m || typeof m !== 'object' || typeof m.id !== 'string' || !m.id || m.id === LOCAL_ID || m.local === true || ids.has(m.id)) continue;
    const f = known(m.id);
    if (Array.isArray(f) && !f.includes(WEB_FEATURE)) continue;
    const engine = typeof m.machineId === 'string' && m.machineId ? m.machineId : null;
    if (engine && engines.has(engine)) continue;
    ids.add(m.id);
    if (engine) engines.add(engine);
    out.push({ id: m.id, name: cleanText(m.name) || 'PC' });
  }
  return out;
}

/**
 * sync.web.set {on} on a saved computer (bridge.pcCall) → {how: 'ok'|'old'|'later'|'err', state?, why?}.
 * old: an older TermPocket (it is remembered in `known` without syncWeb); later: not reached (tried
 * again); err: it answered with an error.
 */
export async function setPeer(bridge, m, on, known = {}) {
  if (!bridge || typeof bridge.pcCall !== 'function') return { how: 'old', why: 'not supported here' };
  try {
    const r = await bridge.pcCall(m.id, (call) => call('sync.web.set', { on: on === true }, { timeout: SET_MS }));
    if (known && typeof known === 'object') known[m.id] = [WEB_FEATURE];
    return { how: 'ok', state: r && typeof r.state === 'string' ? r.state : null };
  } catch (err) {
    const msg = errText(err);
    const code = err && typeof err.code === 'string' ? err.code : '';
    if (code === 'E_NOMETHOD' || /unknown method/i.test(msg)) {
      if (known && typeof known === 'object') known[m.id] = [];
      return { how: 'old' };
    }
    if (code && code !== 'E_NOROUTE') return { how: 'err', why: msg };
    return { how: 'later', why: msg };
  }
}

/** The note after the switch: what was done here and on each other computer → {tone, text}. */
export function switchNote(on, peers) {
  const word = on ? 'on' : 'off';
  const list = (Array.isArray(peers) ? peers : []).filter((p) => p && typeof p === 'object');
  const done = list.filter((p) => p.how === 'ok').map((p) => p.name);
  const parts = [done.length ? `Server copy is ${word} here and on ${joinNames(done)}.` : `Server copy is ${word} for this computer.`];
  let tone = 'ok';
  for (const p of list) {
    const t = peerText(p, on);
    if (t) { parts.push(t); tone = 'warn'; }
  }
  return { tone, text: parts.join(' ') };
}

/** One other computer's problem after the switch ('' when there is none). */
function peerText(p, on) {
  const name = p.name || 'That PC';
  if (p.how === 'ok') return on && p.state === 'nokey' ? `${name} has no sync key yet: set up Upload/Get there.` : '';
  if (p.how === 'old') return `${name} runs an older TermPocket: update it to use this there.`;
  if (p.how === 'later') return `${name} could not be reached. It is tried again later.`;
  if (p.how === 'err') return `Not changed on ${name}: ${cleanText(p.why, 200).replace(/[.\s]+$/, '') || 'it refused'}.`;
  return '';
}

/** The default record of the other computers not reached yet (localStorage, per saved computer). */
const pendingStore = {
  get: (id) => store.get(peerKey(id), null),
  set: (id, on, at) => store.set(peerKey(id), { on: on === true, at }),
  del: (id) => store.del(peerKey(id)),
};

/**
 * The switch: off while the website's changes wait asks first (`dialog` as wb.dialog → index;
 * `pendingNow`: the card's last count, used when sync.web.get does not answer now); then
 * sync.web.set {on} here (its answer is sync.web.get's) and on each saved computer (peersToSet; a
 * refused pairing is skipped; one that answered "unknown method" before is tried again: it may have
 * been updated since). → {cancelled, answer, peers: [{id, name, how, …}]}. A computer not reached
 * is remembered in `pending` and tried again later (retryPeers).
 */
export async function applySwitch({
  on, conn, bridge, dialog, known = {}, rejected = (id) => !!(cacheGet(id) || {}).rejected,
  pending = pendingStore, now = () => Date.now(), pendingNow = 0,
} = {}) {
  const want = on === true;
  if (!want) {
    let cur = null;
    try { cur = await conn.request('sync.web.get', {}, { timeout: GET_MS }); } catch { cur = null; }
    const n = cur && typeof cur === 'object' ? count(cur.pending) : count(pendingNow);
    if (n > 0) {
      const i = await dialog({ message: offPendingText(n), detail: OFF_PENDING_DETAIL, buttons: ['Turn Off', 'Cancel'], type: 'warning', cancelId: 1 });
      if (i !== 0) return { cancelled: true, answer: null, peers: [] };
    }
  }
  const answer = await conn.request('sync.web.set', { on: want }, { timeout: SET_MS });
  let list = [];
  try { list = await bridge.machinesList(); } catch { list = []; }
  const peers = [];
  for (const m of peersToSet((Array.isArray(list) ? list : []).filter((x) => x && !rejected(x.id)))) {
    const r = await setPeer(bridge, m, want, known);
    if (r.how === 'later') pending.set(m.id, want, now());
    else pending.del(m.id);
    peers.push({ id: m.id, name: m.name, ...r });
  }
  return { cancelled: false, answer: answer && typeof answer === 'object' ? answer : null, peers };
}

/**
 * The other computers not reached at the last switch, once more (each at most every 10 minutes).
 * `localOn`: the switch on this computer now (sync.web.get on); nothing is tried while it is not
 * known, and a record that no longer matches it is dropped (the switch was changed since, maybe
 * from another computer, which set the others itself): an old "on" never turns a computer on again.
 */
export async function retryPeers({
  bridge, localOn, known = {}, tried = new Map(), rejected = (id) => !!(cacheGet(id) || {}).rejected,
  pending = pendingStore, now = () => Date.now(), onDone = () => {},
} = {}) {
  if (typeof localOn !== 'boolean') return;
  if (!bridge || typeof bridge.pcCall !== 'function' || typeof bridge.machinesList !== 'function') return;
  let list = [];
  try { list = await bridge.machinesList(); } catch { return; }
  for (const m of peersToSet(list, known)) {
    const p = pending.get(m.id);
    if (!p || typeof p !== 'object') continue;
    const t = now();
    if (!(Number(p.at) > 0) || t - Number(p.at) > PEER_PENDING_MAX_MS || (p.on === true) !== localOn) { pending.del(m.id); continue; }
    if (rejected(m.id) || t - (tried.get(m.id) || 0) < PEER_RETRY_MS) continue;
    tried.set(m.id, t);
    const r = await setPeer(bridge, m, p.on === true, known);
    if (r.how === 'later') continue;
    // A switch made while this call ran wrote its own record: keep that one.
    const cur = pending.get(m.id);
    if (cur && typeof cur === 'object' && (cur.at !== p.at || cur.on !== p.on)) continue;
    pending.del(m.id);
    onDone({ id: m.id, name: m.name, on: p.on === true, ...r });
  }
}

/** The note after a retry reached a computer. */
export function retryNote(r) {
  if (!r) return null;
  const t = peerText(r, r.on);
  if (t) return { tone: 'warn', text: t };
  return { tone: 'ok', text: `Server copy is ${r.on ? 'on' : 'off'} for ${r.name || 'that PC'} too.` };
}

/* ------------------------------------------------------------------ the calls */

/**
 * sync.web.get, then syncnet.webList (it asks the relay) only while the server copy is on here and
 * `browsers` is true → {get, error, browsers?, browsersError?}. Off: browsers null without asking
 * the relay; no status, or `browsers` false: the browsers keys are left out (the card keeps its list).
 */
export async function loadWeb(conn, { browsers = true } = {}) {
  const out = { get: null, error: '' };
  try {
    const g = await conn.request('sync.web.get', {}, { timeout: GET_MS });
    if (g && typeof g === 'object') out.get = g;
    else out.error = 'TermPocket sent no status.';
  } catch (err) {
    out.error = errText(err);
  }
  if (!out.get) return out;
  if (out.get.on !== true) return { ...out, browsers: null, browsersError: '' };
  if (!browsers) return out;
  try {
    const v = await conn.request('syncnet.webList', {}, { timeout: LIST_MS });
    const list = Array.isArray(v) ? v : v && Array.isArray(v.browsers) ? v.browsers : [];
    out.browsers = list.filter((x) => x && typeof x === 'object' && typeof x.id === 'string' && x.id);
    out.browsersError = '';
  } catch (err) {
    out.browsers = null;
    out.browsersError = errText(err);
  }
  return out;
}

/** The website's changes not applied yet (sync.web.get pending; 0 without the server copy or on errors). */
export async function webPending(conn) {
  if (!hasFeature(conn, WEB_FEATURE)) return 0;
  try {
    const r = await conn.request('sync.web.get', {}, { timeout: PENDING_MS });
    return r && typeof r === 'object' ? count(r.pending) : 0;
  } catch {
    return 0;
  }
}

/** syncnet.webRemove {id}: the browser device leaves the relay (it still knows the sync code). */
export function removeWebBrowser(conn, id) {
  return conn.request('syncnet.webRemove', { id: String(id || '') }, { timeout: REMOVE_MS });
}

/* ------------------------------------------------------------------ the card */

function button(label, { primary = false, disabled = false, title, onClick } = {}) {
  return h('button', {
    type: 'button', class: ['wb-btn', primary ? 'primary' : 'secondary', 'small'], disabled, title: title || null,
    onClick: (e) => { if (!e.currentTarget.disabled && onClick) onClick(e); },
  }, label);
}
function statusRow(icon, tone, text) {
  return h('div', { class: ['tpw-row', `tone-${tone}`] }, ci(icon), h('span', null, text));
}

/**
 * The Welcome card. wb: {notify, dialog}; conn: this computer's own connection (sync.web.*,
 * syncnet.web*, events sync.web.changed and syncnet.web); bridge: machinesList(), pcCall(id, fn);
 * onRotate(): the Upload/Get card's "Rotate sync key…" (shown after a browser was removed);
 * isShown(): the Welcome page is visible (events refresh the card only then).
 */
export function createWebCopy({ wb, conn, bridge, onRotate = null, isShown = () => true } = {}) {
  const node = h('section', { class: ['tpw-card', 'tpw-sync', 'tpw-webcopy'] });
  const st = { get: null, error: '', browsers: null, browsersError: '', loading: false, busy: '', note: null, removed: false };
  const known = {};            // saved id → what is known of its features (this session)
  const tried = new Map();     // saved id → last retry
  const removing = new Set();
  let seq = 0;
  let timer = 0;
  let soonAll = false;         // a pending event refresh also reads the browsers
  let retrying = false;
  let disposed = false;

  function run(p) {
    Promise.resolve(p).catch((err) => wb.notify(errText(err), { severity: 'error' }));
  }

  /** browsers: also syncnet.webList (the relay); status events read only sync.web.get (local). */
  async function refresh({ browsers = true } = {}) {
    if (disposed) return;
    clearTimeout(timer);
    soonAll = false;
    const my = ++seq;
    st.loading = true;
    render();
    const r = await loadWeb(conn, { browsers: browsers || (st.browsers == null && !st.browsersError) });
    if (disposed || my !== seq) return;
    Object.assign(st, r, { loading: false });
    render();
    // Not while the switch runs: it sets the other computers itself.
    const localOn = st.get && typeof st.get.on === 'boolean' ? st.get.on : null;
    if (!retrying && !st.busy && localOn !== null) {
      retrying = true;
      retryPeers({ bridge, localOn, known, tried, onDone: (x) => { st.note = retryNote(x); render(); } })
        .catch((err) => console.warn('[termpocket] server copy on the other computers', errText(err)))
        .finally(() => { retrying = false; });
    }
  }
  /** Events: refresh soon while the page is shown (welcome.js refreshes the card on each show). */
  function soon(all) {
    if (disposed) return;
    let shown = true;
    try { shown = isShown(); } catch { shown = true; }
    if (!shown) return;
    clearTimeout(timer);
    soonAll = soonAll || all === true;
    timer = setTimeout(() => { refresh({ browsers: soonAll }).catch(() => {}); }, REFRESH_DEBOUNCE_MS);
  }

  async function toggle(want) {
    if (st.busy) return;
    st.busy = want ? 'Turning on…' : 'Turning off…';
    st.note = null;
    render();
    try {
      const res = await applySwitch({
        on: want, conn, bridge, dialog: (o) => wb.dialog(o), known, pendingNow: st.get ? st.get.pending : 0,
      });
      if (res.cancelled) return;
      for (const p of res.peers) tried.set(p.id, Date.now());
      if (res.answer) st.get = res.answer;
      st.note = switchNote(want, res.peers);
    } catch (err) {
      st.note = { tone: 'err', text: errText(err) };
    } finally {
      st.busy = '';
      render();
      refresh().catch(() => {});
    }
  }

  async function removeBrowser(b) {
    const name = cleanText(b.name) || 'this browser';
    const i = await wb.dialog({
      message: `Remove ${name} from the server copy?`,
      detail: 'It can no longer open the copy of your projects on your server.',
      buttons: ['Remove', 'Cancel'], type: 'warning', cancelId: 1,
    });
    if (i !== 0) return;
    removing.add(b.id);
    st.note = null;
    render();
    try {
      await removeWebBrowser(conn, b.id);
      st.removed = true;
    } catch (err) {
      st.note = { tone: 'err', text: `Could not remove ${name}: ${errText(err)}` };
    } finally {
      removing.delete(b.id);
      render();
      refresh().catch(() => {});
    }
  }

  function render() {
    if (disposed) return;
    const g = st.get;
    const on = !!(g && g.on === true);
    const busy = !!st.busy;
    const box = h('input', { type: 'checkbox', role: 'switch', checked: on, 'aria-checked': on ? 'true' : 'false', disabled: busy || !g });
    box.addEventListener('change', () => run(toggle(!!box.checked)));
    const nodes = [
      h('h2', null, TITLE_TEXT),
      h('label', { class: 'tpw-check' }, box, h('span', null, SWITCH_TEXT, busy ? h('span', { class: 'tpw-note' }, ` — ${st.busy}`) : null)),
      h('p', { class: 'tpw-note' }, LEAD_TEXT),
      h('p', { class: ['tpw-note', 'tpw-web-warn'] }, WARN_TEXT),
    ];
    if (!g) nodes.push(st.error && !st.loading ? statusRow('error', 'err', `Server copy: ${st.error}`) : statusRow('sync', 'off', 'Checking…'));
    else {
      for (const l of webStatusText(g)) nodes.push(statusRow(ICON[l.tone] || 'info', l.tone, l.text));
      const waiting = pendingText(g.edits, g.pending);
      if (waiting) nodes.push(statusRow('cloud-upload', 'warn', waiting));
      const odd = unreadableText(g.edits);
      if (odd) nodes.push(statusRow('warning', 'warn', odd));
      for (const t of appliedNotes(g.edits)) nodes.push(statusRow('info', 'off', t));
    }
    if (st.note) nodes.push(h('p', { class: ['tpw-result', `tone-${st.note.tone}`] }, st.note.text));
    // The browsers that can open the copy.
    const list = Array.isArray(st.browsers) ? st.browsers : null;
    if (list && list.length) {
      nodes.push(h('div', { class: 'tpw-sub-h' }, 'Browsers that can open the copy'));
      nodes.push(h('ul', { class: 'tpw-list tpw-sync-devices' }, list.map((b) => {
        const p = browserRowParts(b);
        return h('li', { class: 'tpw-sync-device' },
          ci('window'),
          h('span', { class: 'tpw-entry-text' }, h('span', { class: 'tpw-entry-label' }, p.name), h('span', { class: 'tpw-entry-sub' }, p.sub)),
          button('Remove', { disabled: removing.has(b.id), title: `${p.name} can no longer open the server copy`, onClick: () => run(removeBrowser(b)) }));
      })));
    } else if (on && st.browsersError && !(g && g.state === 'old')) {
      nodes.push(h('p', { class: 'tpw-note' }, `Browsers: ${st.browsersError}`));
    } else if (on && list) {
      nodes.push(h('p', { class: 'tpw-note' }, SETUP_HINT));
    }
    if (st.removed) {
      nodes.push(h('div', { class: 'tpw-offer' },
        h('p', null, REMOVED_TEXT),
        h('div', { class: 'tpw-actions' },
          typeof onRotate === 'function' ? button('Rotate sync key…', { onClick: () => { st.removed = false; render(); run(onRotate()); } }) : null,
          button('Hide', { onClick: () => { st.removed = false; render(); } }))));
    }
    setChildren(node, nodes);
  }

  const offs = [];
  try {
    offs.push(conn.on('sync.web.changed', () => soon(false)));
    offs.push(conn.on('syncnet.web', () => soon(true)));
    offs.push(conn.on('ready', () => soon(true)));
  } catch { /* a connection without events */ }
  render();

  return {
    node,
    /** Read the status and the browsers now (the Welcome page was shown). */
    refresh: () => refresh(),
    render,
    dispose() {
      disposed = true;
      clearTimeout(timer);
      for (const off of offs.splice(0)) { try { if (typeof off === 'function') off(); } catch { /* ignore */ } }
    },
  };
}
