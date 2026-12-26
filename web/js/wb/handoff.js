// "Keep working when a computer is off" (TermPocket 2.4, handoff spec C1 and the U1 rows of C14): the
// texts of the setup, the Welcome card, the problems, the away card, the server usage and the offline
// status, and the setup steps themselves (createSetup). DOM-free and import-free except ./sync.js, so
// agent/test/handoff.test.mjs runs it in plain Node. The rendering is handoff-ui.js.
//
// Setup (C1): on the first computer (the PC) Set up asks the one consent line, writes the decision
// (sync.handoff.set {on:false, terminals, claude, consent:true}; without on when handoff is already
// on, so a setup run again never turns it off), gets the sync key (sync_key_create, or
// sync_key_code when it has one), turns handoff on and shows the code. On the second computer (the
// Mac) the dialog checks that the PC is on and set up (or asks it to show its setup:
// sync.handoff.prompt), takes the typed code and the consent, writes the decision, compares the key
// with the PC's, sets it here, joins the server (pcs.js mirrorPrecheck), shows the download plan,
// turns the copies on on both computers and handoff on on both. A window that shows another PC never
// takes a code: it writes the flag handoff.setup and opens a window of this computer (window_open).

import { normalizeAnyCode, syncCodeKid, kidText, SYNC_LEN, COMPUTER_LEN, stillWorking } from './sync.js';

export const HANDOFF_FEATURE = 'handoff';
/** ui.js store keys (saved as termpocket.<key> in this app's storage). */
export const SNOOZE_KEY = 'handoff.snooze';
export const SETUP_KEY = 'handoff.setup';
export const ASKED_KEY = 'handoff.claudeAsked';
export const SNOOZE_MS = 7 * 24 * 3600 * 1000;
export const SETUP_MS = 2 * 60 * 1000;
export const PUBLISH_CAP = 96;
export const SPEED_MIN = 16;
export const SPEED_MAX = 10240;
export const LAUNCH_RE = /^[A-Za-z0-9._-]{1,64}$/;
export const CFG_RE = /^\.claude[A-Za-z0-9._-]{0,32}$/;
const KID_RE = /^[0-9a-f]{16}$/;
const MiB = 1024 * 1024;
const DAY = 24 * 3600 * 1000;
const ACTIVE_DAYS = 14;

export const TEXTS = Object.freeze({
  cardTitle: 'Keep working when a computer is off',
  problemsTitle: 'Sync problems',
  pcBanner: 'Continue your work on your other computers when this PC is off',
  consent: 'Your projects, terminal output and Claude conversations will be kept encrypted on your server. They can hold secrets you typed or printed.',
  turnOn: 'Turn on',
  filesOnly: 'Files only',
  cancel: 'Cancel',
  setUp: 'Set up',
  notNow: 'Not now',
  turnOff: 'Turn off',
  copy: 'Copy',
  done: 'Done',
  copyNow: 'Copy now',
  copyAll: 'Copy all',
  copyProjectsOnly: 'Copy its projects only',
  setUpNextTime: 'Set up for next time',
  codeLead: 'Your sync code:',
  codeHint: 'Type it on your other computer when it asks. It never goes through your server.',
  codeLabel: 'Sync code',
  show: 'Show',
  hide: 'Hide',
  noGit: 'Folders without Git are not copied.',
  moveHint: 'Turn on copies first.',
  keyLocked: 'The sync key is locked. Allow TermPocket in the keychain.',
  keyBroken: 'The sync key on this computer cannot be read. Enter the sync code again in Welcome › Upload/Get.',
  noKey: 'Set up the sync key first.',
  noServer: 'Set up your server first: Welcome › This PC › Relay.',
  slow: 'Uploading slowly (speed limit).',
  uploadLimit: 'Upload speed limit:',
  downloadLimit: 'Download speed limit:',
  kbs: 'KB/s',
  relayOld: 'Your server needs relay 1.3 or newer for terminals and Claude.',
  relayShort: 'Update your server to relay 1.5 to keep more conversations.',
  takeBack: 'Take back',
  takeBackAll: 'Take back all',
  noTerminalHere: 'This conversation has no terminal on this computer. Continue it from the TERMINAL panel.',
  open: 'Open',
  dismiss: 'Dismiss',
  save: 'Save',
  emptyIsClaude: '(empty = claude)',
  badLaunch: 'Use letters, digits, dot, dash or underscore (up to 64).',
  badSpeed: `Use a number from ${SPEED_MIN} to ${SPEED_MAX}.`,
});

/* ------------------------------------------------------------------ small helpers */

const str = (v) => (typeof v === 'string' ? v : '');
const num = (v) => { const n = Number(v); return Number.isFinite(n) && n > 0 ? n : 0; };
const nameOr = (v, def) => (str(v).trim() ? str(v).trim().slice(0, 64) : def);
const errText = (err) => (err && err.message) || String(err || 'Unknown error');
const pad2 = (n) => String(n).padStart(2, '0');
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];

/** "This Mac" → "this Mac" (inside a sentence). */
export function inSentence(label) {
  const s = nameOr(label, 'this computer');
  return /^This /.test(s) ? `t${s.slice(1)}` : s;
}

/** A time in a sentence: "14:05" today, "yesterday 14:05", "Tue 14:05" this week, else "Dec 3". */
export function clockText(ms, now = Date.now()) {
  const t = Number(ms);
  const n = Number(now);
  if (!Number.isFinite(t) || t <= 0 || !Number.isFinite(n)) return '';
  const a = new Date(t);
  const b = new Date(n);
  const hm = `${pad2(a.getHours())}:${pad2(a.getMinutes())}`;
  const day = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
  const days = Math.round((day(b) - day(a)) / DAY);
  if (days <= 0) return hm;
  if (days === 1) return `yesterday ${hm}`;
  if (days < 7) return `${DAYS[a.getDay()]} ${hm}`;
  if (a.getFullYear() === b.getFullYear()) return `${MONTHS[a.getMonth()]} ${a.getDate()}`;
  return `${MONTHS[a.getMonth()]} ${a.getDate()}, ${a.getFullYear()}`;
}

/** "at 14:05" today, else "yesterday 14:05" / "Tue 14:05" / "Dec 3" (clockText). */
function atText(ms, now) {
  const t = clockText(ms, now);
  return /^\d/.test(t) ? `at ${t}` : t;
}

/**
 * The safe line's "ago" (the tray's power.rs ago_text): "12 s ago", "3 min ago", "2 h ago", "1 day ago",
 * "4 days ago" ('' without a time).
 */
export function secondsAgo(ms, now = Date.now()) {
  const t = Number(ms);
  if (!Number.isFinite(t) || t <= 0) return '';
  const s = Math.floor(Math.max(0, Number(now) - t) / 1000);
  if (s < 60) return `${s} s ago`;
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  if (s < 2 * 86400) return '1 day ago';
  return `${Math.floor(s / 86400)} days ago`;
}

/** Bytes → "1,800" (MB = MiB, as the relay counts SYNC_QUOTA_MB). */
export function mbNumber(bytes) {
  const n = Math.round(num(bytes) / MiB);
  return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ',');
}

/**
 * The safe line's time left (the tray's power.rs eta_text): bytes left at kibps KB/s → ", about 20 min"
 * (at least 1), ", about 3 h" from 120 minutes on; '' when nothing is left or the speed is 0.
 */
export function etaText(bytes, kibps = 150) {
  const b = Math.floor(num(bytes));
  const rate = Math.floor(Math.max(0, Number(kibps) || 0)) * 1024;
  if (!b || !rate) return '';
  const mins = Math.max(1, Math.ceil(Math.ceil(b / rate) / 60));
  return mins < 120 ? `, about ${mins} min` : `, about ${Math.ceil(mins / 60)} h`;
}

/* ------------------------------------------------------------------ banners, snooze, the setup flag */

/** The PC banner: "Continue your work on your other computers when this PC is off" · [Set up] [Not now]. */
export const pcBannerText = () => TEXTS.pcBanner;

/**
 * The Mac banner, one line per PC whose work is not kept here, at most 2, then "and 1 more":
 * pcs = names (or {name}); here = this computer's label ("This Mac").
 */
export function macBannerText(pcs, here = 'This Mac') {
  const names = (Array.isArray(pcs) ? pcs : []).map((p) => nameOr(typeof p === 'string' ? p : p && p.name, 'your PC'));
  const lines = names.slice(0, 2).map((n) => `Your work on ${n} is not kept on ${inSentence(here)} yet`);
  if (names.length > 2) lines.push(`and ${names.length - 2} more`);
  return lines;
}

/** "Not now" hides the PC banner for 7 days. store: {get, set, del} (ui.js store). */
export function isSnoozed(store, now = Date.now()) {
  const t = Number(store && store.get(SNOOZE_KEY, 0));
  return Number.isFinite(t) && t > 0 && now >= t && now - t < SNOOZE_MS;
}
export function snooze(store, now = Date.now()) { if (store) store.set(SNOOZE_KEY, now); }

/** A window of another PC asks a window of this computer to open the Mac setup for saved PC `pc`. */
export function writeSetupFlag(store, pc, now = Date.now()) {
  if (store && str(pc)) store.set(SETUP_KEY, { pc, at: now });
}
/** The flag, when it is at most 2 minutes old (it is cleared either way) → the saved PC id, or null. */
export function takeSetupFlag(store, now = Date.now()) {
  if (!store) return null;
  const f = store.get(SETUP_KEY, null);
  if (f == null) return null;
  store.del(SETUP_KEY);
  if (!f || typeof f !== 'object' || !str(f.pc)) return null;
  const age = now - Number(f.at);
  return Number.isFinite(age) && age >= -5000 && age <= SETUP_MS ? f.pc : null;
}

/** sync.mirror.get's entry for one peer (its engine machineId), or null. */
export function peerOf(mirror, machineId) {
  const peers = mirror && typeof mirror === 'object' && Array.isArray(mirror.peers) ? mirror.peers : [];
  return (str(machineId) && peers.find((p) => p && typeof p === 'object' && p.machineId === machineId)) || null;
}

/**
 * Which banner a window of this computer shows (C1):
 *   features  this computer's engine features; handoff = its sync.handoff.get (null: not read);
 *   saved     the saved PCs [{id, name, machineId}] (not this computer); mirror = sync.mirror.get here;
 *   computers paired devices of kind computer (devices.list) here; snoozed = "Not now" is in force;
 *   pc        in a window of a saved PC: that PC (one line about it only).
 * → {kind: 'pc'|'mac'|null, pcs: [saved PC], lines: [text]}
 */
export function bannerState({ features = [], handoff = null, saved = [], mirror = null, computers = 0, snoozed = false, pc = null, here = 'This Mac' } = {}) {
  const none = { kind: null, pcs: [], lines: [] };
  if (!Array.isArray(features) || !features.includes(HANDOFF_FEATURE) || !handoff || typeof handoff !== 'object') return none;
  const on = handoff.on === true;
  const kept = (m) => on && !!(peerOf(mirror, m && m.machineId) || {}).on;
  if (pc) {
    if (kept(pc)) return none;
    return { kind: 'mac', pcs: [pc], lines: macBannerText([pc], here) };
  }
  const list = (Array.isArray(saved) ? saved : []).filter((m) => m && str(m.id) && str(m.machineId));
  if (list.length) {
    const pcs = list.filter((m) => !kept(m));
    return pcs.length ? { kind: 'mac', pcs, lines: macBannerText(pcs, here) } : none;
  }
  if (on || snoozed || !(Number(computers) > 0)) return none;
  return { kind: 'pc', pcs: [], lines: [pcBannerText()] };
}

/* ------------------------------------------------------------------ setup texts */

/**
 * The setup's steps: check · join · mirror · done (data: {pc, here, done, total}) and the Mac dialog's
 * lead (lead).
 */
export function setupStepText(step, { pc = 'the PC', here = 'This Mac', done = 0, total = 0 } = {}) {
  const name = nameOr(pc, 'the PC');
  const where = inSentence(here);
  switch (step) {
    case 'lead': return `Set up ${name} on ${where}. On ${name}, open Welcome and press Set up. Then type the sync code it shows.`;
    case 'check': return 'Checking the code…';
    case 'join': return 'Joining your server…';
    case 'mirror': return 'Turning on copies on both computers…';
    case 'done': {
      const t = Math.max(0, Math.floor(Number(total) || 0));
      const d = Math.min(t, Math.max(0, Math.floor(Number(done) || 0)));
      if (t > 0 && d >= t) return `Done. ${name}'s projects are copied to ${where}.`;
      return `Done. ${name}'s projects are being copied to ${where}${t > 0 ? ` (${d} of ${t})` : ''}.`;
    }
    default: return '';
  }
}

/**
 * A setup problem → its text. err: 'offline' | 'old' | 'notset' | 'kid' | 'length' | 'typo' | 'locked' |
 * 'broken' | 'noserver' | 'nokey', or an Error (E_SYNC_NOKEY → "Set up the sync key first.").
 */
export function setupErrorText(err, pcName = 'the PC', kid = null) {
  const pc = nameOr(pcName, 'the PC');
  const kind = typeof err === 'string' ? err : (err && err.code === 'E_SYNC_NOKEY' ? 'nokey' : null);
  switch (kind) {
    case 'offline': return `${pc} must be on to set this up. Turn it on, then try again.`;
    case 'old': return `Update TermPocket on ${pc} to 2.4 first.`;
    case 'notset': return `We opened the setup on ${pc}. Press Turn on there and type the code it shows.`;
    case 'kid': return typeof kid === 'string' && KID_RE.test(kid.toLowerCase())
      ? `This is not ${pc}'s sync code (it uses ${kidText(kid.toLowerCase())}).`
      : `This is not ${pc}'s sync code.`;
    case 'length': return `A sync code has ${SYNC_LEN} letters and digits (7 groups of 4).`;
    case 'typo': return 'That sync code has a typo. Check each group and try again.';
    case 'locked': return TEXTS.keyLocked;
    case 'broken': return TEXTS.keyBroken;
    case 'noserver': return TEXTS.noServer;
    case 'nokey': return TEXTS.noKey;
    default: return errText(err);
  }
}

/** A typed code → its 28 sync characters (a 38-character computer code: its last 28), or null. */
export function syncPartOf(text) {
  const s = normalizeAnyCode(text);
  if (!s) return null;
  if (s.length === SYNC_LEN) return s;
  if (s.length === COMPUTER_LEN) return s.slice(COMPUTER_LEN - SYNC_LEN);
  return null;
}

/** The code field's counter: "17 of 28" (38 once more than 28 are typed). */
export function codeCountText(text) {
  const s = String(text ?? '').toUpperCase().replace(/[^0-9A-Z]/g, '');
  return `${s.length} of ${s.length > SYNC_LEN ? COMPUTER_LEN : SYNC_LEN}`;
}

/** The PC's code in the dialog: "ABCD EFGH IJKL MNOP QRST UVWX YZ23" (7 groups of 4). */
export function codeGroups(code) {
  const s = normalizeAnyCode(code);
  return s && s.length === SYNC_LEN ? s.match(/.{4}/g).join(' ') : '';
}

/**
 * The download plan (step 8): {total, active, bytes}. From the PC's own sync.handoff.get (pcGet):
 * total = publish.checkouts, active = publish.active (the checkouts with a terminal or window, or used in
 * the last 14 days, C6.6; null when the PC does not say: the generic sentence), bytes 0 (no sizes in
 * 2.4). Only when the PC's entry of sync.mirror.get (peer) says which repositories are active (`active`,
 * or their time `at`/`lastUp`) are they counted from it, with their sizes when given.
 */
export function planFrom(peer, { now = Date.now(), pcGet = null } = {}) {
  const repos = peer && Array.isArray(peer.repos) ? peer.repos.filter((r) => r && typeof r === 'object') : [];
  const known = repos.some((r) => typeof r.active === 'boolean' || num(r.at) || num(r.lastUp));
  if (!known) {
    const pub = pcGet && pcGet.publish && typeof pcGet.publish === 'object' ? pcGet.publish : {};
    return { total: num(pub.checkouts), active: Number.isFinite(pub.active) ? pub.active : null, bytes: 0 };
  }
  const recent = (r) => {
    if (typeof r.active === 'boolean') return r.active;
    const t = Math.max(num(r.at), num(r.lastUp));
    return t > 0 && now - t <= ACTIVE_DAYS * DAY;
  };
  const act = repos.filter(recent);
  return { total: repos.length, active: act.length, bytes: act.reduce((s, r) => s + num(r.size), 0) };
}

/** "14 projects. 5 are active (about 300 MB) and are copied now. The other 9 are listed with [Copy]." */
export function downloadPlanText(plan) {
  const p = plan && typeof plan === 'object' ? plan : {};
  const total = Math.floor(num(p.total));
  const active = p.active == null ? null : Math.max(0, Math.min(total, Math.floor(Number(p.active) || 0)));
  if (!total || active == null) return 'The active projects are copied now. The others are listed with [Copy].';
  const size = num(p.bytes) >= MiB ? ` (about ${mbNumber(p.bytes)} MB)` : '';
  const head = `${plural(total, 'project')}.`;
  if (!active) return `${head} None is active now. They are listed with [Copy].`;
  const rest = total - active;
  const are = active === 1 ? 'is' : 'are';
  const mid = active === total
    ? `${total === 1 ? 'It is' : 'All are'} active${size} and ${are} copied now.`
    : `${active} ${are} active${size} and ${are} copied now.`;
  return `${head} ${mid}${rest ? ` The other ${rest} ${rest === 1 ? 'is' : 'are'} listed with [Copy].` : ''}`;
}

/** The first copy pass (step 10), from this computer's sync.mirror.get entry of the PC → {done, total, finished}. */
export function copyProgress(peer) {
  const repos = peer && Array.isArray(peer.repos) ? peer.repos.filter((r) => r && typeof r === 'object') : [];
  const counted = repos.filter((r) => ['waiting', 'cloning', 'copied', 'error', 'needs-token'].includes(r.state));
  const done = counted.filter((r) => r.state === 'copied').length;
  const busy = counted.some((r) => r.state === 'waiting' || r.state === 'cloning');
  return { done, total: counted.length, finished: !!peer && !!peer.on && !busy };
}

/* ------------------------------------------------------------------ the card */

/** "On · Terminal output: on · Claude conversations: on" (null while off). */
export function cardStateText(get) {
  if (!get || get.on !== true) return null;
  const w = (b) => (b ? 'on' : 'off');
  return `On · Terminal output: ${w(get.terminals === true)} · Claude conversations: ${w(get.claude === true)}`;
}

/** "Your server: 412 MB of 1,800 MB used." / full; '' when the usage is not known. */
export function usageText(server) {
  const s = server && typeof server === 'object' ? server : null;
  if (!s || !num(s.quota)) return '';
  if (s.full === true || num(s.used) >= num(s.quota)) {
    return `Your server is full (${mbNumber(s.used)} of ${mbNumber(s.quota)} MB). New changes are not uploaded. Free space on the server or raise SYNC_QUOTA_MB.`;
  }
  return `Your server: ${mbNumber(s.used)} MB of ${mbNumber(s.quota)} MB used.`;
}

/** The relay's line: an old relay (< 1.3), or one without short refs (1.4). '' when nothing to say. */
export function relayText(relay) {
  const r = relay && typeof relay === 'object' ? relay : null;
  if (!r) return '';
  if (r.state === 'old') return TEXTS.relayOld;
  if (r.state === 'noserver') return TEXTS.noServer;
  if (r.state === 'nokey') return TEXTS.noKey;
  if (r.state === 'ok' && r.short === false) return TEXTS.relayShort;
  return '';
}

/** "Uploading slowly (speed limit)." while the upload pacer makes uploads wait; else ''. */
export function speedText(speed) {
  return speed && typeof speed === 'object' && num(speed.busyMs) > 0 ? TEXTS.slow : '';
}

/** "Copying your projects to your server: 3 of 14 (one at a time)." while a checkout is seeded; else ''. */
export function seedingText(publish) {
  const s = publish && publish.seeding && typeof publish.seeding === 'object' ? publish.seeding : null;
  if (!s || !num(s.total)) return '';
  return `Copying your projects to your server: ${Math.min(num(s.done), num(s.total))} of ${num(s.total)} (one at a time).`;
}

/**
 * The safe line (card, the PC's setup Done), the same rule as the tray's (power.rs safe_line):
 * "Everything is on your server · last upload 12 s ago", or "Still copying to your server: 3 of 14
 * projects, about 20 min. Keep this PC on until it says done." The checkouts left are publish.pending
 * (it counts the unseeded ones too: max(pending, unseeded) when one is missing); the time from the bytes
 * left and the upload speed limit (speed.kibps, 150 when not known).
 */
export function safeText(publish, speed, now = Date.now()) {
  const p = publish && typeof publish === 'object' ? publish : {};
  const left = Math.floor(Math.max(num(p.pending), num(p.unseeded)));
  if (left > 0) {
    const total = Math.max(Math.floor(num(p.checkouts)), left);
    const k = speed && typeof speed === 'object' ? speed.kibps : null;
    const kibps = Number.isInteger(k) && k >= 0 ? k : 150;
    return `Still copying to your server: ${total - left} of ${plural(total, 'project')}${etaText(p.bytesLeft, kibps)}. Keep this PC on until it says done.`;
  }
  const ago = secondsAgo(p.lastUp, now);
  return `Everything is on your server${ago ? ` · last upload ${ago}` : ''}`;
}

/** "96 projects are copied. Older ones are not." when the publish cap cut some; else ''. */
export function overCapText(publish) {
  const p = publish && typeof publish === 'object' ? publish : {};
  return num(p.checkouts) > PUBLISH_CAP && num(p.linked) >= PUBLISH_CAP ? `${PUBLISH_CAP} projects are copied. Older ones are not.` : '';
}

/** A typed speed limit → KB/s (16..10240), or null. */
export function speedValue(text) {
  const s = String(text ?? '').trim();
  if (!/^\d{1,5}$/.test(s)) return null;
  const n = Number(s);
  return n >= SPEED_MIN && n <= SPEED_MAX ? n : null;
}

/** "Which command starts Claude for .claude-glm on this computer?" */
export const claudeQuestionText = (cfgName) => `Which command starts Claude for ${str(cfgName)} on this computer?`;

/**
 * The config dir names to ask about (once each): seen on a shelf or in local terminals
 * (sync.handoff.get claudeDirs), not the default .claude, with no command set and not asked before.
 */
export function claudeAsks(get, asked = []) {
  const g = get && typeof get === 'object' ? get : {};
  const launch = g.claudeLaunch && typeof g.claudeLaunch === 'object' ? g.claudeLaunch : {};
  const done = new Set(Array.isArray(asked) ? asked : []);
  const out = [];
  for (const d of Array.isArray(g.claudeDirs) ? g.claudeDirs : []) {
    const n = d && str(d.cfgName);
    if (!n || n === '.claude' || !CFG_RE.test(n) || str(d.cmd) || str(launch[n]) || done.has(n) || out.includes(n)) continue;
    out.push(n);
  }
  return out;
}

/** A typed launch command → '' (empty = claude), the command, or null (not allowed). */
export function launchValue(text) {
  const s = String(text ?? '').trim();
  if (!s) return '';
  return LAUNCH_RE.test(s) ? s : null;
}

/* ------------------------------------------------------------------ problems */

const PROBLEM_FALLBACK = {
  paused: (p) => `${p}: paused.`,
  conflict: (p) => `${p}: files changed on both computers.`,
  error: (p) => `${p}: could not be copied.`,
  clone: (p) => `${p}: could not be copied.`,
  token: (p) => `${p}: not copied, it needs a GitHub sign-in.`,
  noremote: (p) => `${p}: not copied, it has no remote.`,
  notcopied: (p) => `${p}: not copied yet.`,
  full: () => 'Your server is full. New changes are not uploaded.',
  old: () => TEXTS.relayOld,
  nokey: () => TEXTS.noKey,
  budget: () => 'Your server is nearly full for conversations: some changes were not kept today.',
};

/**
 * The other computer a problem row is about: the name of the `peers` entry (sync.handoff.get peers)
 * whose machineId is the row's, else pcName (the only peer), else "the other computer".
 */
export function problemPcName(p, { pcName = '', peers = [] } = {}) {
  const mid = p && typeof p === 'object' ? str(p.machineId) : '';
  const hit = mid && Array.isArray(peers) ? peers.find((x) => x && typeof x === 'object' && x.machineId === mid) : null;
  return nameOr(hit && hit.name, nameOr(pcName, 'the other computer'));
}

/**
 * One problem (sync.handoff.get problems[] {kind, project?, text, action?, machineId?, entry?, at}) →
 * {text, actions: [{action, label}]}. The engine writes the text (C14 rows); it is only made up here when
 * missing. [Follow <PC>]: problemPcName (opts {pcName, peers}); [Copy] on a worktree row is [Make it again].
 */
export function problemText(p, opts = {}) {
  const x = p && typeof p === 'object' ? p : {};
  const project = x.project && typeof x.project === 'object' ? nameOr(x.project.name, 'A project') : 'A project';
  const make = PROBLEM_FALLBACK[x.kind];
  const text = str(x.text).trim() || (make ? make(project) : `${project}: a sync problem.`);
  const label = (a) => {
    switch (a) {
      case 'open': return TEXTS.open;
      case 'signin': return 'Sign in';
      case 'details': return 'Details';
      case 'retry': return 'Try again';
      case 'follow': return `Follow ${problemPcName(x, opts)}`;
      case 'copy': return x.kind === 'worktree' ? 'Make it again' : TEXTS.copy;
      case 'remove': return 'Remove here';
      default: return '';
    }
  };
  const acts = [];
  if (str(x.action) && label(x.action)) acts.push(x.action);
  if (x.kind === 'paused' && x.action === 'follow' && x.project && str(x.project.ws)) acts.push('open');
  return { text, actions: acts.map((a) => ({ action: a, label: label(a) })) };
}

/**
 * The question before [Remove here] (C14): "Remove the copy of worktree app-fix here?" · "Its files that
 * are not on WINDOWS-PC are deleted. The branch stays." [Remove here] [Cancel]. <PC>: the peers entry
 * of the row's machineId, else "the other computer". → wb.dialog options.
 */
export function removeHereDialog(p, { peers = [] } = {}) {
  const x = p && typeof p === 'object' ? p : {};
  const name = x.project && typeof x.project === 'object' ? nameOr(x.project.name, '') : '';
  return {
    message: name ? `Remove the copy of worktree ${name} here?` : 'Remove the copy of this worktree here?',
    detail: `Its files that are not on ${problemPcName(x, { peers })} are deleted. The branch stays.`,
    buttons: ['Remove here', TEXTS.cancel],
    type: 'warning',
    cancelId: 1,
  };
}

/** The problems list: rows in the engine's order, the "not copied yet" ones last, [Copy all] when ≥ 2 of them. */
export function problemRows(problems, opts = {}) {
  const list = (Array.isArray(problems) ? problems : []).filter((p) => p && typeof p === 'object');
  const later = list.filter((p) => p.kind === 'notcopied');
  const rows = [...list.filter((p) => p.kind !== 'notcopied'), ...later].map((p) => ({ problem: p, ...problemText(p, opts) }));
  return { rows, copyAll: later.length >= 2 };
}

/* ------------------------------------------------------------------ while you were away */

/**
 * sync.handoff.away → the card: {title, rows: [{text, action?: 'takeBack', sid?, machineId?}],
 * takeBack: [sid] (Take back all: the holders are offline or released), needs: n, empty}.
 * here = this computer's name ("WINDOWS-PC was off from 14:00 to 18:30").
 */
export function awayText(away, { here = 'This computer', now = Date.now() } = {}) {
  const a = away && typeof away === 'object' ? away : {};
  const peers = (Array.isArray(a.peers) ? a.peers : []).filter((p) => p && typeof p === 'object');
  const from = clockText(a.since, now);
  const to = clockText(a.until || now, now);
  const who = nameOr(here, 'This computer');
  const title = `While you were away${from ? ` (${who} was off from ${from} to ${to})` : ''}`;
  const rows = [];
  const free = [];
  let needs = 0;
  for (const peer of peers) {
    const name = nameOr(peer.name, 'Your other computer');
    const projects = (Array.isArray(peer.projects) ? peer.projects : []).filter((x) => x && typeof x === 'object');
    const files = projects.reduce((s, x) => s + Math.floor(num(x.files)), 0);
    const touched = projects.filter((x) => num(x.files) || num(x.commits)).length;
    if (files) rows.push({ text: `${name} changed ${plural(files, 'file')} in ${plural(touched, 'project')}` });
    for (const x of projects) {
      const c = Math.floor(num(x.commits));
      const b = str(x.fromBranch) || str(x.branch);
      if (c) rows.push({ text: `${plural(c, 'commit')}${b ? ` on ${b}` : ''}` });
    }
    for (const c of Array.isArray(peer.conversations) ? peer.conversations : []) {
      if (!c || typeof c !== 'object' || !str(c.sid)) continue;
      const title2 = nameOr(c.title, 'a conversation');
      rows.push({ text: `Claude continued "${title2}" on ${nameOr(c.name, name)}`, action: 'takeBack', sid: c.sid, machineId: str(c.holder) || str(peer.machineId) });
      if (c.live !== true) free.push(c.sid);
    }
    needs += Math.floor(typeof peer.problems === 'number' ? num(peer.problems) : (Array.isArray(peer.problems) ? peer.problems.length : 0));
  }
  return { title, rows, takeBack: free.length >= 2 ? free : [], needs, needsText: needs ? `${plural(needs, 'project')} ${needs === 1 ? 'needs' : 'need'} you` : '', empty: !rows.length && !needs };
}

/**
 * sync.handoff.leases → true when terminal `id`'s conversation is this computer's ("mine"): a Take back
 * that ran out of time (sync.js stillWorking) may have brought it back all the same.
 */
export function leaseIsMine(leases, id) {
  const terms = leases && typeof leases === 'object' && Array.isArray(leases.terms) ? leases.terms : [];
  return id != null && terms.some((l) => !!l && typeof l === 'object' && String(l.id) === String(id) && l.state === 'mine');
}

/**
 * sync.handoff.takeBack of terminal `id` (C11.3) through `call(method, params, opts)`, and its answer:
 * out of time (sync.js stillWorking), the same call again with retry waits for the first one and gets its
 * answer or its error, so nothing is downloaded twice. The answer's notes say what the install did (a
 * copy that was saved, R3C3): the caller shows them.
 */
export async function takeBackAnswer(call, id, timeout = 150000) {
  try {
    return await call('sync.handoff.takeBack', { id }, { timeout });
  } catch (err) {
    if (!stillWorking(err)) throw err;
    return call('sync.handoff.takeBack', { id, retry: true }, { timeout });
  }
}

/* ------------------------------------------------------------------ a PC that is off */

/** "WINDOWS-PC is off since 12:40." (a window of that PC, Welcome). */
export function offSinceText(pcName, since, now = Date.now()) {
  const pc = nameOr(pcName, 'The PC');
  const t = clockText(since, now);
  return t ? `${pc} is off since ${t}.` : `${pc} is off.`;
}

/**
 * The status bar of a window whose PC is off. pc: {name, lastSeen, lastChange?, catchingUp?, allIn?};
 * link: this computer's copy of the folder (sync.links entry) or null (then no copy here).
 *   "WINDOWS-PC was last seen at 14:05. Last change received at 14:02." · "… All changes received."
 *   (allIn: this computer's catch-up is complete, sync.handoff.get catchUp done ≥ total > 0) ·
 *   "… (catching up…)" · "WINDOWS-PC is off. Its work was not copied to this Mac." (no copy)
 */
export function offlineStatusText(pc, link, { now = Date.now(), here = 'This Mac' } = {}) {
  const p = pc && typeof pc === 'object' ? pc : {};
  const name = nameOr(p.name, 'The PC');
  if (!link || typeof link !== 'object') return `${name} is off. Its work was not copied to ${inSentence(here)}.`;
  const seen = clockText(p.lastSeen, now);
  const change = num(p.lastChange) || Math.max(num(link.lastGet), num(link.lastUp));
  const parts = [seen ? `${name} was last seen ${atText(p.lastSeen, now)}.` : `${name} is off.`];
  if (change) parts.push(`Last change received ${atText(change, now)}.`);
  if (p.catchingUp === true) parts.push('(catching up…)');
  else if (p.allIn === true) parts.push('All changes received.');
  return parts.join(' ');
}

/** sync.handoff.get catchUp → {catchingUp, allIn} for offlineStatusText (both false when not known). */
export function catchUpState(get) {
  const cu = get && typeof get === 'object' && get.catchUp && typeof get.catchUp === 'object' ? get.catchUp : null;
  const total = cu ? num(cu.total) : 0;
  const done = cu ? num(cu.done) : 0;
  return { catchingUp: total > 0 && done < total, allIn: total > 0 && done >= total };
}

/** A folder of a PC that is off: "WINDOWS-PC is off, so this folder cannot open." / no copy here. */
export function offlineFolderText(pcName, hasCopy, here = 'This Mac') {
  const pc = nameOr(pcName, 'The PC');
  return hasCopy ? `${pc} is off, so this folder cannot open.` : `${pc} is off. Its work was not copied to ${inSentence(here)}.`;
}
export const openCopyLabel = (here = 'This Mac') => `Open the copy on ${inSentence(here)}`;

/**
 * The copy on this computer of a folder of the PC `engineId` (its ws, and its path when known):
 * sync.handoff.map first, then this computer's sync.links. call = this computer's engine.
 * → {ws, path, caughtUp} or null.
 */
export async function findCopy(call, { engineId, ws = null, path = null } = {}) {
  if (typeof call !== 'function' || !str(engineId)) return null;
  if (str(path)) {
    try {
      const m = await call('sync.handoff.map', { machineId: engineId, path }, { timeout: 15000 });
      if (m && typeof m === 'object' && m.how !== 'none' && str(m.ws)) return { ws: m.ws, path: str(m.path) || null, caughtUp: m.caughtUp !== false };
    } catch { /* an older engine: the links below */ }
  }
  if (!str(ws)) return null;
  try {
    const r = await call('sync.links', {}, { timeout: 15000 });
    const links = r && Array.isArray(r.links) ? r.links : [];
    const l = links.find((x) => x && typeof x === 'object' && str(x.ws) && x.peer && x.peer.machineId === engineId && x.peer.ws === ws);
    return l ? { ws: l.ws, path: str(l.root) || null, caughtUp: true } : null;
  } catch { return null; }
}

/* ------------------------------------------------------------------ the setup (C1) */

const codeOf = (err) => (err && typeof err.code === 'string' ? err.code : '');
const isOld = (err) => codeOf(err) === 'E_NOMETHOD' || /unknown method/i.test(errText(err));
const isGone = (err) => ['E_NOROUTE', 'E_OFFLINE', 'E_TIMEOUT'].includes(codeOf(err)) || /could not reach|not reachable|offline/i.test(errText(err));

/**
 * createSetup(deps) → {pcSetup, macStart, macFinish, pairFinish, progress, askLocal}
 * deps:
 *   call(method, params, opts)          this computer's engine
 *   pcCall(pcId, method, params, opts)  the PC's engine (bridge.pcCall)
 *   syncKey {status, create, code, set} the host's key commands (wb.app.syncKey)
 *   invoke(cmd, args)                   Tauri (window_open)
 *   now()                               ms
 *   store {get, set, del}               the setup flag
 *   ask(what, data) → answer            'consent' → 'on'|'files'|null; 'replaceKey' → boolean;
 *                                       'plan' {plan, text} → boolean
 *   precheck(pc) → null | text | {text, sync}  the same relay and a server here (pcs.js mirrorPrecheck)
 *   mirrorBoth(pc, on) → {ok, why?, pending?}  sync.mirror.set here and on the PC
 *   online(pc) → boolean                the PC answers now
 *   hasRelay() → boolean                this computer uses a relay (for "Set up your server first")
 *   codeKid(code) → {kid, ok}|null      (sync.js syncCodeKid)
 *   step(name, data)                    progress of the steps (check · join · mirror · done)
 *   here                                this computer's label ("This Mac"), or a function
 * pc = {id (saved id), name, machineId (its engine)}. Answers {ok, …} or {ok:false, error, text} or
 * {ok:false, cancelled:true}; other errors are thrown.
 */
export function createSetup(deps = {}) {
  const d = {
    now: () => Date.now(),
    ask: async () => null,
    precheck: async () => null,
    mirrorBoth: async () => ({ ok: true }),
    online: () => true,
    hasRelay: () => true,
    codeKid: (code) => syncCodeKid(code),
    step: () => {},
    here: 'This computer',
    store: null,
    invoke: null,
    ...deps,
  };
  const here = () => (typeof d.here === 'function' ? d.here() : d.here);
  const nameOf = (pc) => nameOr(pc && pc.name, 'the PC');
  const fail = (error, pc, extra) => ({ ok: false, error, text: setupErrorText(error, nameOf(pc), extra) });
  const cancelled = () => ({ ok: false, cancelled: true });
  const onPc = (pc, m, p, o) => d.pcCall(pc.id, m, p || {}, o || { timeout: 15000 });
  const step = (name, data = {}) => { try { d.step(name, data); } catch { /* the dialog is gone */ } };

  async function consent(choice) {
    const c = choice || await d.ask('consent', {});
    return c === 'on' || c === 'files' ? c : null;
  }
  /**
   * Step 2/4: the decision first (works without the key; local callers only). When handoff is
   * already on here (the setup run again, another PC, a new pairing) the choice is written without
   * `on`: it stays on, as do its links and the terminal shelf, also when a later step stops.
   */
  async function decide(choice) {
    const all = choice === 'on';
    let get = null;
    try { get = await d.call('sync.handoff.get', {}, { timeout: 15000 }); } catch { get = null; }
    const params = get && get.on === true ? { terminals: all, claude: all, consent: true } : { on: false, terminals: all, claude: all, consent: true };
    return d.call('sync.handoff.set', params, { timeout: 20000 });
  }

  /** The PC (steps 1-4): consent → decision → key (create or show) → on. → {ok, code, kid, choice} */
  async function pcSetup({ choice = null } = {}) {
    const c = await consent(choice);
    if (!c) return cancelled();
    await decide(c);
    let key;
    try { key = await d.syncKey.status(); } catch (err) { key = { state: 'error', detail: errText(err) }; }
    if (key && key.state === 'locked') return fail('locked');
    let server = null;
    try { server = await d.call('syncnet.status', {}, { timeout: 15000 }); } catch { server = null; }
    if (server && server.state === 'none' && !d.hasRelay()) return fail('noserver');
    let r;
    if (key && key.state === 'set') r = await d.syncKey.code();
    else if (key && key.state === 'none') r = await d.syncKey.create();
    else return fail('broken');
    const code = r && typeof r.code === 'string' ? r.code : '';
    await d.call('sync.handoff.set', { on: true }, { timeout: 20000 });
    const kid = (r && str(r.kid)) || (key && str(key.kid)) || null;
    return { ok: true, choice: c, code, kid: kid ? kid.toLowerCase() : null };
  }

  /** The PC's sync.handoff.get, or a setup problem. */
  async function pcState(pc) {
    try {
      return { get: await onPc(pc, 'sync.handoff.get', {}) };
    } catch (err) {
      if (isOld(err)) return { problem: { ...fail('old', pc), old: true } };
      if (isGone(err)) return { problem: fail('offline', pc) };
      throw err;
    }
  }

  /** The Mac, when the dialog opens (steps 1-2) → {ok, state: 'ready'|'prompted', kid, text?} or a problem. */
  async function macStart(pc) {
    if (!(await d.online(pc))) return fail('offline', pc);
    const s = await pcState(pc);
    if (s.problem) return s.problem;
    const get = s.get;
    const kid = get && str(get.kid) ? get.kid.toLowerCase() : null;
    if (!get || get.on !== true || !kid) {
      try { await onPc(pc, 'sync.handoff.prompt', {}); } catch { /* the text says what to do there */ }
      return { ok: true, state: 'prompted', kid: null, text: setupErrorText('notset', nameOf(pc)) };
    }
    return { ok: true, state: 'ready', kid };
  }

  /** Steps 7-9: the server, the plan, the copies on both computers, handoff on on both. */
  async function finishCopies(pc, choice, pcGet) {
    step('join');
    const problem = await d.precheck(pc);
    if (problem) return { ok: false, error: 'precheck', text: typeof problem === 'string' ? problem : str(problem.text), sync: !!(problem && problem.sync) };
    let mirror = null;
    try { mirror = await d.call('sync.mirror.get', {}, { timeout: 15000 }); } catch { mirror = null; }
    const plan = planFrom(peerOf(mirror, pc.machineId), { now: d.now(), pcGet });
    if (!await d.ask('plan', { plan, text: downloadPlanText(plan) })) return cancelled();
    step('mirror');
    const m = await d.mirrorBoth(pc, true);
    if (m && m.ok === false && !m.pending) return { ok: false, error: 'mirror', text: str(m.why) || 'The copies could not be turned on.' };
    await d.call('sync.handoff.set', { on: true }, { timeout: 20000 });
    let note = '';
    try { await onPc(pc, 'sync.handoff.set', { on: true }, { timeout: 20000 }); } catch (err) {
      note = isOld(err) ? `Update TermPocket on ${nameOf(pc)} to 2.4 to continue terminals and Claude there. Files are already copied.` : `${nameOf(pc)}: ${errText(err)}`;
    }
    step('done', { done: 0, total: plan.active || 0 });
    return { ok: true, choice, plan, note: m && m.pending ? str(m.why) || note : note };
  }

  /** The Mac, after the code was typed and Turn on / Files only pressed (steps 3-9). */
  async function macFinish(pc, { code = '', choice = null } = {}) {
    const s = syncPartOf(code);
    if (!s) return fail('length', pc);
    let parsed = null;
    try { parsed = await d.codeKid(s); } catch { parsed = null; }
    if (!parsed || !parsed.ok || !str(parsed.kid)) return fail('typo', pc);
    const c = await consent(choice);
    if (!c) return cancelled();
    step('check');
    await decide(c);
    const st = await pcState(pc);
    if (st.problem) return st.problem;
    const pcKid = st.get && str(st.get.kid) ? st.get.kid.toLowerCase() : null;
    if (!st.get || st.get.on !== true || !pcKid) return fail('notset', pc);
    const kid = parsed.kid.toLowerCase();
    if (kid !== pcKid) return fail('kid', pc, pcKid);
    let key;
    try { key = await d.syncKey.status(); } catch { key = { state: 'error' }; }
    if (key && key.state === 'locked') return fail('locked', pc);
    const same = key && key.state === 'set' && str(key.kid).toLowerCase() === kid;
    if (!same) {
      if (key && (key.state === 'set' || key.state === 'error')) {
        if (!await d.ask('replaceKey', { pc })) return { ok: false, error: 'kept', text: `Not set up: ${inSentence(here())} keeps its own sync key, so it cannot read ${nameOf(pc)}'s work.` };
      }
      await d.syncKey.set(s);
    }
    return finishCopies(pc, c, st.get);
  }

  /** After a 38-character pairing (pcs.js setUpSync set the key): consent, decision, steps 7-9. */
  async function pairFinish(pc, { choice = null } = {}) {
    const c = await consent(choice);
    if (!c) return cancelled();
    await decide(c);
    const st = await pcState(pc);
    if (st.problem) return st.problem;
    return finishCopies(pc, c, st.get);
  }

  /** Step 10: how far the first copy pass is → {done, total, finished, text}. */
  async function progress(pc) {
    let mirror = null;
    try { mirror = await d.call('sync.mirror.get', {}, { timeout: 15000 }); } catch { mirror = null; }
    const p = copyProgress(peerOf(mirror, pc.machineId));
    return { ...p, text: setupStepText('done', { pc: nameOf(pc), here: here(), done: p.done, total: p.total }) };
  }

  /** In a window of another PC: the setup opens in a window of this computer (the flag, then window_open). */
  async function askLocal(pc) {
    writeSetupFlag(d.store, pc && pc.id, d.now());
    if (typeof d.invoke !== 'function') throw new Error('Open a window of this computer to set this up.');
    return d.invoke('window_open', { machineId: 'local', ws: null });
  }

  return { pcSetup, macStart, macFinish, pairFinish, progress, askLocal, decide };
}
