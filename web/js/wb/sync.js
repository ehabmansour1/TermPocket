// Upload / Get (M4 §12) for the desktop workbench: the shared sync model of a folder window and the
// pure helpers the Source Control view, the status bar, the editor, the Welcome page and Add a PC
// use (codes, times, chips, counts, the RV31 branch-name rule, the live-Get nonce), and the texts
// and checks of auto-sync (autosync.js: Continue on this Mac, the sync status item).
//
//   syncModel(wb)  singleton on wb.__wbcSync: {status, error, loading, busy, refresh({fetch}),
//                  on(fn), onChanged(fn), run(label, fn), …} over sync.status of the window's
//                  folder. Refreshes on sync.changed, on git.changed (debounced 1 s), on ready, on
//                  window focus (with fetch, at most every 15 s) and every 2 minutes while visible
//                  when the server cannot push.
//
// The PWA has no Upload/Get UI, but its pairing screen (pair.js) imports this module for
// splitCode() and normalizeAnyCode() only, to refuse Upload/Get and computer codes (so it is in
// sw.js CORE). The Upload/Get UI is desktop-only: scm.js, statusbar.js and the editor reach this
// module through c-common.js loadSyncLib(), which loads it only in the desktop app (wb.app.syncKey);
// welcome.js and pcs.js (desktop only) import it directly, autosync.js through loadSyncLib() too.
//
// No DOM access at module level (the agent's unit tests import this file in Node).

import { CODE_ALPHABET } from '../pairing-client.js';
import { offlineText, routeLabel } from '../routes.js';

const CODE_CHARS = new Set(CODE_ALPHABET);
export const PAIR_LEN = 10;
export const SYNC_LEN = 28;
export const COMPUTER_LEN = PAIR_LEN + SYNC_LEN;

const GIT_DEBOUNCE_MS = 1000;
const FOCUS_GAP_MS = 15000;
const POLL_MS = 2 * 60 * 1000;

/* ------------------------------------------------------------------ codes (§3.2) */

/**
 * Typed text → canonical code characters, or null when anything is left that is not in the
 * alphabet. Uppercase; "-", spaces and "·" removed; O→0, I→1, L→1 (as the M3 pairing code).
 */
export function normalizeAnyCode(text) {
  if (typeof text !== 'string' && typeof text !== 'number') return null;
  const s = String(text).toUpperCase().replace(/[-\s\u00b7]/g, '').replace(/O/g, '0').replace(/[IL]/g, '1');
  if (!s) return null;
  for (const ch of s) if (!CODE_CHARS.has(ch)) return null;
  return s;
}

/**
 * A typed code → {pair, sync}: 10 characters = an M3 pairing code only, 28 = a sync code only,
 * 38 = a computer pairing code (both: the first 10 are the pairing code). Anything else → both null.
 * Only `pair` may ever be sent to another PC (pair.exchange); `sync` stays on this computer.
 */
export function splitCode(text) {
  const s = normalizeAnyCode(text);
  if (!s) return { pair: null, sync: null };
  if (s.length === PAIR_LEN) return { pair: s, sync: null };
  if (s.length === SYNC_LEN) return { pair: null, sync: s };
  if (s.length === COMPUTER_LEN) return { pair: s.slice(0, PAIR_LEN), sync: s.slice(PAIR_LEN) };
  return { pair: null, sync: null };
}

/** What is wrong with a typed code for Add a PC (null when it splits into a pairing code). */
export function codeProblem(text) {
  const raw = String(text ?? '').trim();
  if (!raw) return 'Enter the pairing code shown on the PC (XXXXX-XXXXX).';
  const s = normalizeAnyCode(raw);
  if (!s) return 'That code has characters that are not in a pairing code.';
  const { pair, sync } = splitCode(s);
  if (pair) return null;
  if (sync) return 'That is a sync code: enter it in Welcome › Upload/Get › Enter sync code. To add a PC, use the code its Pair a device… page shows.';
  return `That code has ${s.length} characters: a pairing code has 10 (or 38 with the sync key).`;
}

/** 'XXXX…' (28) → 'XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX'; anything else is returned as typed. */
export function formatSyncCode(code) {
  const s = normalizeAnyCode(code);
  if (!s || s.length !== SYNC_LEN) return String(code ?? '');
  return s.match(/.{4}/g).join('-');
}

/** 38 characters → 'XXXXX-XXXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX-XXXX'; else as typed. */
export function formatComputerCode(code) {
  const s = normalizeAnyCode(code);
  if (!s || s.length !== COMPUTER_LEN) return String(code ?? '');
  return `${s.slice(0, 5)}-${s.slice(5, 10)}-${formatSyncCode(s.slice(PAIR_LEN))}`;
}

/**
 * A 28-character sync code → its 16 key bytes and the 2 check characters, or null when it is not
 * 28 alphabet characters or its 2 padding bits are not 0 (§3.2: 128 bits in 26 characters, MSB first).
 */
export function decodeSyncCode(code) {
  const s = normalizeAnyCode(code);
  if (!s || s.length !== SYNC_LEN) return null;
  const key = new Uint8Array(16);
  let acc = 0;
  let bits = 0;
  let at = 0;
  for (let i = 0; i < 26; i++) {
    acc = (acc << 5) | CODE_ALPHABET.indexOf(s[i]);
    bits += 5;
    while (bits >= 8 && at < 16) {
      bits -= 8;
      key[at++] = (acc >> bits) & 0xff;
    }
    acc &= (1 << bits) - 1;
  }
  if (at !== 16 || bits !== 2 || acc !== 0) return null;
  return { key, check: s.slice(26) };
}

/**
 * The key id of a sync code without storing it (Add a PC compares it with this computer's key):
 * → {kid: 16 hex, ok: the check characters match} or null for a malformed code. WebCrypto (§3.1):
 * K_index = HKDF-SHA256(salt "termpocket-sync v1", K, info "index", 32), kid = HMAC(K_index, "kid")[0..8].
 */
export async function syncCodeKid(code, subtle = globalThis.crypto && globalThis.crypto.subtle) {
  const d = decodeSyncCode(code);
  if (!d) return null;
  if (!subtle) throw new Error('No WebCrypto in this window.');
  const enc = new TextEncoder();
  const prefix = enc.encode('termpocket-sync-code\n');
  const buf = new Uint8Array(prefix.length + 16);
  buf.set(prefix, 0);
  buf.set(d.key, prefix.length);
  const sum = new Uint8Array(await subtle.digest('SHA-256', buf));
  const ten = (sum[0] << 2) | (sum[1] >> 6);
  const check = CODE_ALPHABET[(ten >> 5) & 31] + CODE_ALPHABET[ten & 31];
  const ikm = await subtle.importKey('raw', d.key, 'HKDF', false, ['deriveBits']);
  const index = await subtle.deriveBits({ name: 'HKDF', hash: 'SHA-256', salt: enc.encode('termpocket-sync v1'), info: enc.encode('index') }, ikm, 256);
  const hk = await subtle.importKey('raw', index, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
  const mac = new Uint8Array(await subtle.sign('HMAC', hk, enc.encode('kid')));
  const kid = Array.from(mac.slice(0, 8), (x) => x.toString(16).padStart(2, '0')).join('');
  return { kid, ok: check === d.check };
}

/** kid (16 hex) → 'key bdf3 01ef'. */
export function kidText(kid) {
  const k = typeof kid === 'string' ? kid.toLowerCase().replace(/[^0-9a-f]/g, '') : '';
  if (k.length < 8) return 'key ?';
  return `key ${k.slice(0, 4)} ${k.slice(4, 8)}`;
}

/**
 * The pairing step of Add a PC: split the typed code and run `exchange(pairCode)` with the
 * 10-character pairing part only. → {result, sync} (sync = the 28-character part or null).
 */
export async function pairWithCode(text, exchange) {
  const { pair, sync } = splitCode(text);
  if (!pair) {
    const err = new Error(codeProblem(text) || 'Enter the pairing code shown on the PC (XXXXX-XXXXX).');
    err.code = 'E_BADPARAM';
    throw err;
  }
  const result = await exchange(pair);
  return { result, sync };
}

/* ------------------------------------------------------------------ time */

const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad2 = (n) => String(n).padStart(2, '0');
const dayStart = (d) => new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();

/**
 * "just now", "5 min ago", "3 h ago", "yesterday", "Mon 12:40", "Dec 3", "Dec 3, 2025" (local time).
 * A time in the future (clock skew between PCs) counts as just now; no time → ''.
 */
export function agoText(ms, now = Date.now()) {
  const t = Number(ms);
  const n = Number(now);
  if (!Number.isFinite(t) || t <= 0 || !Number.isFinite(n)) return '';
  const d = n - t;
  if (d < 60000) return 'just now';
  if (d < 3600000) return `${Math.floor(d / 60000)} min ago`;
  const a = new Date(t);
  const b = new Date(n);
  const days = Math.round((dayStart(b) - dayStart(a)) / 86400000);
  if (d < 12 * 3600000 || days <= 0) return `${Math.floor(d / 3600000)} h ago`;
  if (days === 1) return 'yesterday';
  if (days < 7) return `${DAYS[a.getDay()]} ${pad2(a.getHours())}:${pad2(a.getMinutes())}`;
  if (a.getFullYear() === b.getFullYear()) return `${MONTHS[a.getMonth()]} ${a.getDate()}`;
  return `${MONTHS[a.getMonth()]} ${a.getDate()}, ${a.getFullYear()}`;
}

/* ------------------------------------------------------------------ chips and texts */

const CHIP_TEXT = {
  have: 'have', clean: 'clean', merge: 'merge', conflict: 'conflict', markers: 'markers',
  check: 'comparing…', expired: 'expired', outside: 'outside',
};

/** The chip text of a StreamFile state (§12.2; never colour alone). */
export function chipText(state) {
  return Object.prototype.hasOwnProperty.call(CHIP_TEXT, state) ? CHIP_TEXT[state] : String(state ?? '');
}

/** The tooltip of a stream file's chip (`name` = the PC that uploaded it). */
export function chipTip(file, name = 'the other PC') {
  const f = file && typeof file === 'object' ? file : {};
  const who = String(name || 'the other PC');
  const why = typeof f.reason === 'string' && f.reason ? f.reason : '';
  switch (f.state) {
    case 'have': return 'You already have this version';
    case 'clean': return f.op === 'delete' ? `Deleted on ${who}: Get deletes it here` : `Changed only on ${who}: Get writes it here`;
    case 'merge': return `Changed here and on ${who} in different places: Get merges both`;
    case 'conflict': return why ? `Conflict: ${why}` : `Changed here and on ${who} in the same lines: Get asks what to keep`;
    case 'markers': return 'Edit the file and remove the <<<<<<< ||||||| ======= >>>>>>> lines';
    case 'check': return 'comparing…';
    case 'expired': return `Ask ${who} to upload it again`;
    case 'outside': return why || 'not in this folder';
    default: return why;
  }
}

const SKIP_TEXT = {
  secret: 'looks like a secret', large: 'larger than 8 MB', lfs: 'Git LFS', symlink: 'symbolic link',
  submodule: 'submodule', unmerged: 'unmerged (resolve the conflict first)', name: 'a file name Upload cannot send',
};

/** "not uploaded: looks like a secret" style text of a skip reason. */
export function skipText(reason) {
  return Object.prototype.hasOwnProperty.call(SKIP_TEXT, reason) ? SKIP_TEXT[reason] : String(reason || 'skipped');
}

/** Bytes → whole MB for the server lines. */
const mb = (n) => Math.max(0, Math.round((Number(n) || 0) / 1048576));
const capital = (s) => (s ? s.charAt(0).toUpperCase() + s.slice(1) : s);

/**
 * The one-line text of a SyncStatus.server state that is not ok (§4.2), or '' for ok.
 * The server's own `detail` is used when it has one.
 */
export function serverText(server) {
  const s = server && typeof server === 'object' ? server : {};
  const detail = typeof s.detail === 'string' && s.detail.trim() ? s.detail.trim() : '';
  switch (s.state) {
    case 'ok': return '';
    case 'none': return detail ? capital(detail) : 'Upload needs your server: pair this computer with a code (Welcome › PCs), or set up your relay (docs/relay.md).';
    case 'old': return 'Your server does not have Upload/Get yet: update the relay to 1.2 (docs/relay.md).';
    case 'off': return detail ? capital(detail) : 'Upload/Get is turned off on your server (docs/relay.md).';
    case 'unreachable': return `Your server cannot be reached${detail ? `: ${detail}` : ''}.`;
    case 'revoked': return 'Your server refused this computer (HTTP 401): it was removed from Upload/Get.';
    case 'full': {
      if (s.quota) {
        const ttl = Number(s.ttlDays) > 0 ? Number(s.ttlDays) : null;
        return `Your server's sync space is full (${mb(s.used)} of ${mb(s.quota)} MB)${ttl ? `: uploads older than ${ttl} days are removed automatically` : ''}.`;
      }
      return detail ? capital(detail) : "Your server's disk is almost full.";
    }
    default: return detail ? capital(detail) : '';
  }
}

/** The SyncStatus → {up, down}: changed files not uploaded, and files to Get (Σ stream.down). */
export function counts(status) {
  let up = 0;
  let down = 0;
  const repos = status && Array.isArray(status.repos) ? status.repos : [];
  for (const r of repos) {
    if (!r || typeof r !== 'object') continue;
    up += Math.max(0, Number(r.up) || 0);
    for (const s of Array.isArray(r.streams) ? r.streams : []) down += Math.max(0, Number(s && s.down) || 0);
  }
  return { up, down };
}

/* ------------------------------------------------------------------ availability */

const isVscWb = (wb) => !wb || typeof wb.can !== 'function' || !!wb.can('vscode');

/**
 * Upload/Get UI at all? Not for a VS Code source, not without the desktop host's key API
 * (the PWA), not when the window's PC does not advertise the `sync` feature (an older PC), never
 * with a read-only Git (the server copy, source-server.js: CAPS.GIT_READONLY 'gitReadOnly').
 */
export function syncOn(wb) {
  if (isVscWb(wb)) return false;
  const src = wb.source;
  if (src && Array.isArray(src.caps) && src.caps.includes('gitReadOnly')) return false;
  const app = wb.app;
  if (!app || !app.syncKey) return false;
  const info = app.conn && app.conn.info;
  return !!(info && Array.isArray(info.features) && info.features.includes('sync'));
}

/**
 * "Switch in Terminal" types `git switch <branch>` (not run): only for branch names that are safe
 * on any shell's command line (RV31). Others get a Copy button instead.
 */
export function switchCommandOk(branch) {
  return typeof branch === 'string' && branch.length > 0 && branch.length <= 200
    && /^[A-Za-z0-9._/-]+$/.test(branch) && !branch.startsWith('-');
}

/** A fresh live-Get nonce: 32 lowercase hex from crypto.getRandomValues (RV2). */
export function newNonce(cryptoImpl = globalThis.crypto) {
  if (!cryptoImpl || typeof cryptoImpl.getRandomValues !== 'function') throw new Error('No secure random numbers in this window.');
  const b = cryptoImpl.getRandomValues(new Uint8Array(16));
  return Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
}

/**
 * Did a call only run out of time while the PC keeps working (RV27)? The engine answers E_TIMEOUT
 * when tp-services is slow; the workbench's own timer rejects with "Timed out waiting for the PC".
 */
export function stillWorking(err) {
  if (!err) return false;
  if (err.code === 'E_TIMEOUT') return true;
  return /timed out waiting for the pc/i.test(String(err.message || ''));
}

/**
 * wb.app.syncPeers.list() → quick pick items for "Get directly from an online PC…": online first
 * ("DESKTOP-PC · Tailscale"), then offline ("… is offline since 12:40"), then refused pairings.
 */
export function peerItems(list, now = Date.now()) {
  const peers = (Array.isArray(list) ? list : []).filter((p) => p && typeof p.id === 'string' && p.id);
  const rank = (p) => (p.state === 'rejected' ? 2 : p.online ? 0 : 1);
  return peers
    .map((p) => ({ ...p, name: String(p.name || '').trim() || 'A PC' }))
    .sort((a, b) => rank(a) - rank(b) || a.name.localeCompare(b.name))
    .map((p) => {
      let description;
      if (p.state === 'rejected') description = 'pairing refused: pair again';
      else if (p.online) description = routeLabel(p.route) || 'online';
      else description = offlineText(p.name, p.lastSeen, now);
      return { label: p.name, description, icon: p.online ? 'vm' : 'debug-disconnect', value: p };
    });
}

/* ------------------------------------------------------------------ auto-sync (Continue on this Mac) */

/** The last part of a path ('C:\\a\\app.js', '/a/app.js' → 'app.js'). */
function lastPart(p) {
  const parts = String(p ?? '').split(/[\\/]+/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : String(p ?? '');
}

/** 'app.js', 'app.js and 1 other file', 'app.js and 2 other files' (absolute paths in). */
export function filesText(paths) {
  const list = (Array.isArray(paths) ? paths : []).filter((p) => typeof p === 'string' && p);
  if (!list.length) return 'a file';
  const first = lastPart(list[0]);
  const more = list.length - 1;
  if (!more) return first;
  return `${first} and ${more} other ${more === 1 ? 'file' : 'files'}`;
}

/** A Link's peer name ("the other computer" without one). */
export function peerName(link) {
  const peer = link && typeof link === 'object' && link.peer && typeof link.peer === 'object' ? link.peer : {};
  return (typeof peer.name === 'string' && peer.name.trim()) || 'the other computer';
}

/** The status bar text of a Link (`sync.links`, updated by `sync.auto` events). */
export function autoStatusText(link, now = Date.now()) {
  const l = link && typeof link === 'object' ? link : {};
  const peer = peerName(l);
  switch (l.state) {
    case 'uploading':
    case 'getting':
      return `$(sync~spin) Syncing with ${peer}…`;
    case 'conflict': {
      const n = Array.isArray(l.conflicts) ? l.conflicts.length : 0;
      return `$(warning) Sync paused: ${n === 1 ? '1 conflict' : n ? `${n} conflicts` : 'conflicts'}`;
    }
    case 'held': {
      const first = Array.isArray(l.held) && l.held.length ? lastPart(l.held[0]) : 'a file';
      return `$(circle-slash) Sync waiting: unsaved ${first}`;
    }
    case 'branch':
      return `$(git-branch) Sync paused: ${peer} is on ${l.detail || 'another branch'}`;
    case 'offline':
    case 'noserver':
      return '$(cloud-offline) Sync waiting for the server';
    case 'error':
      return '$(error) Sync failed';
    default: {
      const at = Math.max(Number(l.lastUp) || 0, Number(l.lastGet) || 0);
      const ago = at ? agoText(at, now) : '';
      return `$(sync) Synced with ${peer}${ago ? ` · ${ago}` : ''}`;
    }
  }
}

/** The status item's tooltip: the error's detail, else what auto-sync does. */
export function autoStatusTip(link) {
  const l = link && typeof link === 'object' ? link : {};
  if (l.state === 'error' && typeof l.detail === 'string' && l.detail) return l.detail;
  const peer = peerName(l);
  return `Auto-sync is on: what you save here goes to ${peer}, and ${peer}'s changes come here when it is safe. Click for options.`;
}

/** The link of `links` with the PC `pcEngineId` for a repository with one of `tags`, or null. */
export function pickLinkFor(links, pcEngineId, tags) {
  if (typeof pcEngineId !== 'string' || !pcEngineId) return null;
  const want = new Set((Array.isArray(tags) ? tags : []).filter((t) => typeof t === 'string' && t));
  if (!want.size) return null;
  for (const l of Array.isArray(links) ? links : []) {
    if (!l || typeof l !== 'object' || !l.peer || l.peer.machineId !== pcEngineId) continue;
    if (typeof l.ws !== 'string' || !l.ws) continue;
    if ((Array.isArray(l.tags) ? l.tags : []).some((t) => want.has(t))) return l;
  }
  return null;
}

/**
 * The folder name `git.clone` gives a repository: the address's last part without `.git`
 * ('https://h/o/my-repo.git' → 'my-repo', 'git@h:o/r' → 'r'); '' when there is none.
 */
export function cloneTargetName(url) {
  const trimmed = String(url ?? '').trim().replace(/\/+$/, '');
  const parts = trimmed.split(/[/:]/);
  const last = parts.length ? parts[parts.length - 1] : '';
  return /\.git$/i.test(last) ? last.slice(0, -4) : last;
}

/** `scheme://user:secret@host/…` → `scheme://host/…`; `user@host:path` and paths unchanged. */
export function stripUserinfo(url) {
  const s = String(url ?? '');
  const m = /^([A-Za-z][A-Za-z0-9+.-]*:\/\/)([^/]*)(.*)$/.exec(s);
  if (!m) return s;
  const at = m[2].lastIndexOf('@');
  return at < 0 ? s : `${m[1]}${m[2].slice(at + 1)}${m[3]}`;
}

const CONTINUE_FEATURES = ['sync', 'syncAuto', 'gitClone'];

/**
 * Why Continue on This Mac cannot start, or null. Checked in the order the user can fix them:
 * an older TermPocket, no sync key, different sync keys, no repository, no remote (with `repo`).
 *   pcStatus       the PC's sync.status (null before it is asked: only the features are checked)
 *   localKey       app.syncKey.status() of this computer
 *   pcFeatures / localFeatures   the engines' feature lists
 *   pcName, here   'WINDOWS-PC', 'This Mac'
 * → {code: 'old-pc'|'old-here'|'nokey'|'kid'|'norepo'|'noremote', text} | null
 */
export function continueProblem({ pcStatus = null, localKey = null, pcFeatures = [], localFeatures = [], pcName = 'the PC', here = 'This Mac', repo = null } = {}) {
  const has = (list, f) => Array.isArray(list) && list.includes(f);
  const lower = here.replace(/^This\b/, 'this');
  if (!CONTINUE_FEATURES.every((f) => has(pcFeatures, f))) return { code: 'old-pc', text: `${pcName} runs an older TermPocket: update it.` };
  if (!CONTINUE_FEATURES.every((f) => has(localFeatures, f))) return { code: 'old-here', text: `Update TermPocket on ${lower}.` };
  if (!pcStatus) return null;
  const pk = pcStatus.key && typeof pcStatus.key === 'object' ? pcStatus.key : {};
  const lk = localKey && typeof localKey === 'object' ? localKey : {};
  if (pk.state !== 'set' || lk.state !== 'set') {
    return { code: 'nokey', text: `Continue on ${here} uses Upload/Get. Turn it on in Welcome › Upload/Get on both computers.` };
  }
  if (pk.kid && lk.kid && pk.kid !== lk.kid) {
    return { code: 'kid', text: `${here} and ${pcName} use different sync keys. Enter ${pcName}'s sync code here (Welcome › Upload/Get).` };
  }
  const repos = Array.isArray(pcStatus.repos) ? pcStatus.repos : [];
  if (!repos.length || pcStatus.available === false) return { code: 'norepo', text: `Continue on ${here} works for folders in a Git repository.` };
  if (repo && !(repo.remote && typeof repo.remote.url === 'string' && repo.remote.url)) {
    const name = lastPart(repo.root) || 'This repository';
    return {
      code: 'noremote',
      text: `${name} has no remote on ${pcName}. Publish it first (Source Control › Publish to GitHub…), or keep working in ${pcName}'s folder.`,
    };
  }
  return null;
}

/* ------------------------------------------------------------------ the model */

const errText = (err) => (err && (err.message || String(err))) || 'Unknown error';

/**
 * The window's Upload/Get state (one per workbench). Everything stays null while !syncOn(wb).
 * → {status, error, loading, busy, on(fn) → off, onChanged(fn) → off, refresh({fetch}), run(label, fn),
 *    repoFor(path), stream(id), streamFile(path), dispose()}
 */
export function syncModel(wb) {
  if (wb.__wbcSync) return wb.__wbcSync;
  const subs = new Set();
  const changedSubs = new Set();
  const offs = [];
  let status = null;
  let error = null;
  let loading = false;
  let busy = null;          // {label} while this window runs an Upload / Get / Undo
  let inflight = null;      // the running refresh
  let again = null;         // {fetch} of a refresh asked for while one runs
  let gitTimer = 0;
  let pollTimer = 0;
  let lastFocus = 0;
  let disposed = false;

  const emit = () => { for (const fn of [...subs]) { try { fn(model); } catch (err) { console.error(err); } } };
  const alive = () => {
    if (disposed) return false;
    const root = wb.root;
    if (typeof Element === 'function' && root instanceof Element && !root.isConnected) { dispose(); return false; }
    return true;
  };

  async function load(fetch) {
    if (!syncOn(wb) || !wb.windowId) {
      const had = status || error;
      status = null;
      error = null;
      if (had) emit();
      return;
    }
    loading = true;
    emit();
    try {
      const r = await wb.call('sync.status', fetch ? { refresh: true } : {});
      status = r && typeof r === 'object' ? r : null;
      error = status ? null : 'unexpected answer from the PC';
    } catch (err) {
      error = errText(err);
    }
    loading = false;
    emit();
  }

  /** Refresh now; while one runs, one more follows it (fetch if any caller asked for it). */
  function refresh({ fetch = false } = {}) {
    if (!alive()) return Promise.resolve();
    if (inflight) {
      again = { fetch: !!(fetch || (again && again.fetch)) };
      return inflight;
    }
    inflight = (async () => {
      try {
        await load(!!fetch);
        while (again && !disposed) {
          const next = again;
          again = null;
          await load(next.fetch);
        }
      } finally {
        inflight = null;
      }
    })();
    return inflight;
  }

  const onWin = (ev, fn) => {
    if (typeof wb.onVsc !== 'function') return;
    try { const off = wb.onVsc(ev, (p) => { if (alive()) fn(p); }); if (typeof off === 'function') offs.push(off); } catch { /* ignore */ }
  };
  onWin('sync.changed', (p) => {
    const payload = p && typeof p === 'object' ? p : {};
    for (const fn of [...changedSubs]) { try { fn(payload); } catch (err) { console.error(err); } }
    refresh();
  });
  onWin('git.changed', () => {
    clearTimeout(gitTimer);
    gitTimer = setTimeout(() => { if (alive()) refresh(); }, GIT_DEBOUNCE_MS);
  });
  try { if (typeof wb.onWindowChange === 'function') { const off = wb.onWindowChange(() => { status = null; error = null; emit(); refresh(); }); if (typeof off === 'function') offs.push(off); } } catch { /* ignore */ }
  const conn = wb.app && wb.app.conn;
  if (conn && typeof conn.on === 'function') {
    const a = conn.on('ready', () => { if (alive()) refresh(); });
    const b = conn.on('features.changed', () => { if (alive()) { emit(); refresh(); } });
    if (typeof a === 'function') offs.push(a);
    if (typeof b === 'function') offs.push(b);
  }
  if (typeof window !== 'undefined' && typeof window.addEventListener === 'function') {
    const onFocus = () => {
      if (!alive() || Date.now() - lastFocus < FOCUS_GAP_MS) return;
      lastFocus = Date.now();
      refresh({ fetch: true });
    };
    window.addEventListener('focus', onFocus);
    offs.push(() => window.removeEventListener('focus', onFocus));
    pollTimer = setInterval(() => {
      if (!alive()) return;
      const visible = typeof document === 'undefined' || document.visibilityState !== 'hidden';
      if (visible && status && status.server && status.server.push === false) refresh({ fetch: true });
    }, POLL_MS);
  }

  function dispose() {
    if (disposed) return;
    disposed = true;
    clearTimeout(gitTimer);
    clearInterval(pollTimer);
    for (const off of offs.splice(0)) { try { off(); } catch { /* ignore */ } }
    subs.clear();
    changedSubs.clear();
    if (wb.__wbcSync === model) wb.__wbcSync = null;
  }

  const norm = (p) => String(p || '').replace(/\//g, '\\').replace(/\\+$/, '').toLowerCase();

  const model = {
    get status() { return status; },
    get error() { return error; },
    get loading() { return loading; },
    /** This window's running operation {label}, or the PC's (status.busy) as {label, op, root}. */
    get busy() {
      if (busy) return busy;
      const b = status && status.busy;
      if (b && typeof b === 'object') {
        const label = b.op === 'upload' ? 'Uploading…' : b.op === 'get' ? 'Getting…' : b.op === 'undo' ? 'Undoing Get…' : 'Exporting…';
        return { label, op: b.op, root: b.root, remote: true };
      }
      return null;
    },
    on(fn) { subs.add(fn); return () => subs.delete(fn); },
    get repos() { return status && Array.isArray(status.repos) ? status.repos : []; },
    refresh,
    onChanged(fn) { changedSubs.add(fn); return () => changedSubs.delete(fn); },
    /** Run an operation with `label` shown as busy (status bar, Source Control). */
    async run(label, fn) {
      const mine = { label: String(label || 'Working…') };
      busy = mine;
      emit();
      try {
        return await fn();
      } finally {
        if (busy === mine) busy = null;
        emit();
      }
    },
    /** The repository of `path` (longest root wins), else the first. */
    repoFor(path) {
      const p = norm(path);
      let best = null;
      for (const r of model.repos) {
        const root = norm(r.root);
        if ((p === root || p.startsWith(`${root}\\`)) && (!best || root.length > norm(best.root).length)) best = r;
      }
      return best || model.repos[0] || null;
    },
    /** {repo, stream} of a stream id. */
    stream(id) {
      for (const r of model.repos) {
        for (const s of Array.isArray(r.streams) ? r.streams : []) if (s && s.id === id) return { repo: r, stream: s };
      }
      return null;
    },
    /** The newest actionable stream entry of a file: {repo, stream, file} or null. */
    streamFile(path) {
      const p = norm(path);
      let best = null;
      for (const r of model.repos) {
        for (const s of Array.isArray(r.streams) ? r.streams : []) {
          for (const f of Array.isArray(s.files) ? s.files : []) {
            if (norm(f.path) !== p) continue;
            if (!best || (Number(s.at) || 0) > (Number(best.stream.at) || 0)) best = { repo: r, stream: s, file: f };
          }
        }
      }
      return best;
    },
    dispose,
  };
  wb.__wbcSync = model;
  refresh();
  return model;
}
