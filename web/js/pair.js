// Pairing in the phone app (PROTOCOL §10.13, §10.14): tokens per PC, the PC's machine id in the
// address (?m=), #pair= / #token= links, and the pairing screen.
//
// Storage (localStorage):
//   termpocket.token          the token of the PC this origin reached before it knew its id (legacy QR
//                             link #token=…). Copied, never moved: a rolled-back relay web/ or a stale
//                             service worker still finds it.
//   termpocket.token.<m>      the token for the PC with machine id <m> (a device token d_….… after
//                             pairing by code, or the copied master token)
//   termpocket.machine        the PC this origin last talked to
// The socket goes to /ws?m=<m> once the id is known (a relay with several PCs routes by it). The id
// is adopted only from a PC whose auth result lists the feature `devices` (an M3 engine): a PC that
// runs an older engine sits in the relay's legacy slot and is reached through /ws without m. A socket
// to /ws?m= that the relay closes with 4503 while the token is a master token is retried once
// without m (the PC went back to an older engine, or the relay was updated first).
//
// The pairing screen also has an "add" mode (Computers › Add a computer…, machines.js): the new
// machine's token is stored but the page stays on the machine it is on.
//
// Upload/Get codes (28 characters) and computer codes (38) are never taken as a token: a token is
// sent in the auth frame, which the relay can read, and those codes carry the sync key.

import { h, btn } from './ui.js';
import { icon } from './icons.js';
import { deviceName } from './device.js';
import {
  MACHINE_RE, DEVICE_TOKEN_RE, normalizeCode, formatCode, parsePairLink, pairSocketUrl, exchangeCode,
} from './pairing-client.js';
import { splitCode, normalizeAnyCode } from './wb/sync.js';

const TOKEN_KEY = 'termpocket.token';
const TOKEN_PREFIX = 'termpocket.token.';
const MACHINE_KEY = 'termpocket.machine';

/* ------------------------------------------------------------------ storage */

function read(key) {
  try { return globalThis.localStorage.getItem(key) || null; } catch { return null; }
}
function write(key, value) {
  try { globalThis.localStorage.setItem(key, value); } catch { /* storage unavailable */ }
}
function remove(key) {
  try { globalThis.localStorage.removeItem(key); } catch { /* ignore */ }
}
const validMachine = (m) => (typeof m === 'string' && MACHINE_RE.test(m) ? m : null);

// Another tab of this origin may move to another computer (machines.js writes termpocket.machine
// just before its reload, a pairing there writes it too). This page stays on its own computer: its
// socket keeps its address, so its token (and "forget the rejected token") must not follow the other
// tab. Only another tab's write fires a 'storage' event here: the value this page had is kept.
let pinnedMachine; // undefined: termpocket.machine as stored
try {
  const w = globalThis.window;
  if (w && typeof w.addEventListener === 'function') {
    w.addEventListener('storage', (e) => {
      if (!e || e.key !== MACHINE_KEY || pinnedMachine !== undefined) return;
      try { if (e.storageArea && e.storageArea !== globalThis.localStorage) return; } catch { /* ignore */ }
      pinnedMachine = validMachine(e.oldValue);
    });
  }
} catch { /* no window */ }

/** The machine id in the address bar (?m=…), or null. */
export function urlMachine() {
  try { return validMachine(new URLSearchParams(location.search || '').get('m')); } catch { return null; }
}

/** The PC this page talks to: ?m= from the address, else the stored machine, else null (not known yet). */
export function currentMachine() {
  return urlMachine() || (pinnedMachine !== undefined ? pinnedMachine : validMachine(read(MACHINE_KEY)));
}

/**
 * The token for the current PC: termpocket.token.<m> when the PC is known, else the legacy token.
 * Never the legacy token for a PC it was not learned for.
 */
export function getToken() {
  const m = currentMachine();
  if (m) return read(TOKEN_PREFIX + m);
  return read(TOKEN_KEY);
}

/** Store a token for PC `m` (or as the legacy token when m is null). */
export function setToken(token, m = currentMachine()) {
  if (typeof token !== 'string' || !token) return;
  const id = validMachine(m);
  write(id ? TOKEN_PREFIX + id : TOKEN_KEY, token);
}

/** Replace the address with ?m=<id> (other query parameters kept, the hash emptied). */
function setUrlMachine(id) {
  try {
    const params = new URLSearchParams(location.search || '');
    if (id) params.set('m', id); else params.delete('m');
    const q = params.toString();
    history.replaceState(history.state, '', `${location.pathname}${q ? `?${q}` : ''}`);
  } catch { /* ignore */ }
}

/**
 * The PC with machine id `id` answered the legacy token: copy that token to termpocket.token.<id>
 * (the legacy key stays), remember the machine and put ?m=<id> into the address.
 */
export function rememberMachine(id) {
  const m = validMachine(id);
  if (!m) return false;
  const legacy = read(TOKEN_KEY);
  if (legacy) write(TOKEN_PREFIX + m, legacy);
  write(MACHINE_KEY, m);
  pinnedMachine = undefined;
  setUrlMachine(m);
  return true;
}

/**
 * After the first auth without a known machine: adopt the PC's machine id only when it is an M3 PC
 * (auth result `features` include `devices`). Returns true when it did.
 */
export function maybeRememberMachine(info) {
  if (currentMachine()) return false;
  if (!info || typeof info !== 'object' || !Array.isArray(info.features) || !info.features.includes('devices')) return false;
  return rememberMachine(info.machineId);
}

/**
 * The PC rejected the token: remove termpocket.token.<m>, and the legacy token too when it holds the
 * same value (or when the PC is not known: then the legacy token was the one in use).
 */
export function forgetToken(m = currentMachine()) {
  const id = validMachine(m);
  const legacy = read(TOKEN_KEY);
  if (!id) { remove(TOKEN_KEY); return; }
  const token = read(TOKEN_PREFIX + id);
  remove(TOKEN_PREFIX + id);
  if (legacy && token && legacy === token) remove(TOKEN_KEY);
}

/**
 * Menu › Forget this device: remove this PC's token and the legacy token too (a master token copied
 * there before this device was paired by code must not stay behind on a device the user "forgot").
 */
export function forgetDevice(m = currentMachine()) {
  const id = validMachine(m);
  if (id) remove(TOKEN_PREFIX + id);
  remove(TOKEN_KEY);
  resetFallback();
}

/**
 * Store the result of a pairing exchange ({token, machineId}) and point the page at that PC.
 * add: Computers › Add a computer…: only the token is stored, the page stays where it is (needs the
 * machine id). → true when stored.
 */
export function storePairing({ token, machineId } = {}, { add = false } = {}) {
  if (typeof token !== 'string' || !token) return false;
  const m = validMachine(machineId);
  if (add) {
    if (!m) return false;
    write(TOKEN_PREFIX + m, token);
    return true;
  }
  if (m) {
    write(TOKEN_PREFIX + m, token);
    write(MACHINE_KEY, m);
    pinnedMachine = undefined;
    setUrlMachine(m);
  } else {
    write(TOKEN_KEY, token);
  }
  resetFallback();
  return true;
}

/** A token pasted or opened through a #token= link: for the PC in the address, else as the legacy token. */
function storeLinkToken(token) {
  const m = urlMachine();
  pinnedMachine = undefined;
  if (m) { write(TOKEN_PREFIX + m, token); write(MACHINE_KEY, m); return; }
  // An old-style link reaches whatever PC this origin serves: forget the stored machine so the next
  // auth learns it again.
  write(TOKEN_KEY, token);
  remove(MACHINE_KEY);
}

/* ------------------------------------------------------------------ the 4503 fallback (old PCs) */

const fallback = { tried: false, active: false };

/**
 * A socket to /ws?m=<m> was closed: should the page retry once without m? Yes only for a relay's
 * 4503 (PC offline / unknown PC) while the token for m is a master token (a device token belongs to
 * an M3 PC, which always registers with its id), and only once per page load.
 */
export function fallbackWithoutMachine(close) {
  if (fallback.tried || !close || close.code !== 4503) return false;
  if (!currentMachine()) return false;
  const token = getToken();
  if (!token || DEVICE_TOKEN_RE.test(token)) return false;
  fallback.tried = true;
  fallback.active = true;
  return true;
}
/** True while the page talks to /ws without m after fallbackWithoutMachine(). */
export const usingFallback = () => fallback.active;
/** Go back to /ws?m= (the fallback was refused, or reached another PC). It is not tried again. */
export function endFallback() { fallback.active = false; }
/** Forget the fallback state (a new pairing; tests). */
export function resetFallback() { fallback.tried = false; fallback.active = false; }

/** The phone socket: /ws?m=<m> when the PC is known (and not in the 4503 fallback), else /ws. */
export function phoneSocketUrl() {
  const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
  const m = fallback.active ? null : currentMachine();
  return `${proto}//${location.host}/ws${m ? `?m=${encodeURIComponent(m)}` : ''}`;
}

/* ------------------------------------------------------------------ links */

/**
 * Reads a pairing link from the address and strips it from the address bar (history, screenshots):
 *   #token=…  → {token} (stored at once: for the PC in the address, else as the legacy token)
 *   #pair=…   → {pair: code|null, machineId?} (the caller runs the exchange)
 *   otherwise → null
 */
export function captureFromHash() {
  const hash = location.hash || '';
  const tm = /(?:^#|[&?])token=([^&]+)/.exec(hash);
  const pm = /(?:^#|[&?])pair=([^&]+)/.exec(hash);
  if (!tm && !pm) return null;
  try {
    history.replaceState(history.state, '', location.pathname + location.search);
  } catch { /* ignore */ }
  if (pm) {
    let raw = pm[1];
    try { raw = decodeURIComponent(raw); } catch { /* keep it */ }
    const out = { pair: normalizeCode(raw) };
    const m = urlMachine();
    if (m) out.machineId = m;
    return out;
  }
  let token = '';
  try { token = decodeURIComponent(tm[1]).trim(); } catch { token = tm[1].trim(); }
  if (!token || isSyncCodeLike(token)) return null;
  storeLinkToken(token);
  return { token };
}

/** Accepts a raw token or a #token= link and returns the token (or null). */
export function parseTokenInput(text) {
  const s = String(text || '').trim();
  if (!s) return null;
  const m = /[#&?]token=([^&\s]+)/.exec(s);
  if (m) {
    try { return decodeURIComponent(m[1]); } catch { return m[1]; }
  }
  if (/\s/.test(s)) return null;
  return s;
}

const RAW_TOKEN_RE = /^[A-Za-z0-9_~+/=-]{16,512}$/;
/** Text shown like an Upload/Get or computer code: 5+ groups of code characters ("XXXX-XXXX-…"). */
const CODE_GROUPS_RE = /^[0-9A-Za-z]{4,5}(?:[-\s\u00b7]+[0-9A-Za-z]{2,5}){4,}$/;
/** A master token as the PC makes it: 32 random bytes, base64url (43 characters). */
const MASTER_TOKEN_RE = /^[A-Za-z0-9_-]{43}$/;
export const SYNC_CODE_REFUSED = 'This is an Upload/Get code. Use it on a computer, not here.';

/**
 * True for an Upload/Get code (28 characters), a computer code (38: pairing code + sync code) or
 * text written like one with a typo (5+ groups of code characters). Such text is never a token.
 */
export function isSyncCodeLike(text) {
  const s = String(text ?? '').trim();
  if (!s) return false;
  // A master token with exactly 5 "-" and no "_" or "u" would read as a 38-character computer code
  // (about 1 in 13,000 of them). Codes are shown in capitals: a mixed-case 43-character text is a
  // master token, never a code typed in.
  if (MASTER_TOKEN_RE.test(s) && /[a-z]/.test(s) && /[A-Z]/.test(s)) return false;
  if (splitCode(s).sync) return true;
  return CODE_GROUPS_RE.test(s) && normalizeAnyCode(s) != null;
}

/**
 * What the user typed into the pairing screen:
 *   {type:'code', code}                     a pairing code
 *   {type:'link', code, machineId?}         a #pair= link of this origin
 *   {type:'navigate', href}                 a #pair= link of another address (opened there)
 *   {type:'token', token}                   a #token= link or a raw token
 *   {type:'refused', text}                  an Upload/Get or computer code (never stored or sent)
 *   null                                    not understood
 */
export function classifyPairInput(text, here = location.origin) {
  const s = String(text || '').trim();
  if (!s) return null;
  if (/[#&?]token=/.test(s)) {
    const token = parseTokenInput(s);
    if (token && isSyncCodeLike(token)) return { type: 'refused', text: SYNC_CODE_REFUSED };
    return token ? { type: 'token', token } : null;
  }
  const code = normalizeCode(s);
  if (code) return { type: 'code', code };
  if (/#pair=|:\/\//i.test(s)) {
    const link = parsePairLink(s);
    if (!link || !link.code) return null;
    if (link.origin === here) return link.machineId ? { type: 'link', code: link.code, machineId: link.machineId } : { type: 'link', code: link.code };
    const q = link.machineId ? `?m=${encodeURIComponent(link.machineId)}` : '';
    return { type: 'navigate', href: `${link.origin}/${q}#pair=${formatCode(link.code)}` };
  }
  // A raw token: a device token, or a master token (≥16 characters, no dots: never a host name).
  if (DEVICE_TOKEN_RE.test(s)) return { type: 'token', token: s };
  // Before the raw token pattern, which an Upload/Get code or a computer code matches too.
  if (isSyncCodeLike(s)) return { type: 'refused', text: SYNC_CODE_REFUSED };
  if (RAW_TOKEN_RE.test(s)) return { type: 'token', token: s };
  return null;
}

/** 'phone' on a touch device, else 'browser' (the kind sent with pair.exchange). */
export function deviceKind() {
  try {
    return globalThis.matchMedia && globalThis.matchMedia('(pointer: coarse)').matches ? 'phone' : 'browser';
  } catch { return 'browser'; }
}

/** The text shown for a failed exchange (PairError). */
export function pairErrorText(err) {
  const code = err && err.code;
  const msg = (err && err.message) || String(err || 'Pairing failed');
  const sentence = (t) => (t ? t.charAt(0).toUpperCase() + t.slice(1) + (/[.!?]$/.test(t) ? '' : '.') : '');
  switch (code) {
    case 'E_PAIR':
      return /already used/i.test(msg) ? sentence(msg) : 'That code is wrong or has expired. Make a new one on your PC (TermPocket tray › Pair a device…).';
    case 'E_DENIED':
    case 'E_BUSY':
      return sentence(msg);
    case 'E_BADPARAM':
      return 'That is not a valid pairing code (10 letters and digits, like 7KQ2M-X9PDA).';
    case 'E_OLDPC':
      return 'That PC runs an older TermPocket without pairing codes. Update it, or open the pairing link it shows (#token=…).';
    case 'E_UNKNOWNCODE':
      return 'No PC reached through this address is showing that code. Check the code, or make a new one on your PC.';
    case 'E_OFFLINE':
      return 'Your PC is offline. Start TermPocket on it (or wake it) and try again.';
    case 'E_NOROUTE':
      return `Cannot reach your PC: ${msg}`;
    case 'E_TIMEOUT':
      return 'Your PC did not answer in time. Try again.';
    case 'E_CANCELLED':
      return '';
    default:
      return sentence(msg);
  }
}

/* ------------------------------------------------------------------ the pairing screen */

let current = null;

/**
 * Show the full-screen pairing screen.
 * @param {{ error?: string, onPaired: (r: {machineId: string|null, name?: string}) => void,
 *           pair?: {code: string|null, machineId?: string}, onCancel?: () => void,
 *           mode?: 'pair'|'add' }} opts
 *   pair: a #pair= link opened at boot: the exchange starts at once.
 *   onCancel: shows "Not now" ("Cancel" when adding): the device still has a pairing to go back to.
 *   mode 'add': Computers › Add a computer…: pairing codes only; the token is stored for the new
 *   machine and the page is not pointed at it (storePairing add).
 * @returns {{ close(): void }}
 */
export function showPairScreen({ error, onPaired, pair = null, onCancel = null, mode = 'pair' }) {
  if (current) current.close();
  const adding = mode === 'add';
  const input = h('input', {
    class: 'input mono pair-input', type: 'text', placeholder: 'Pairing code or link',
    autocomplete: 'off', spellcheck: false, autocapitalize: 'characters', enterKeyHint: 'go',
    'aria-label': 'Pairing code or link',
  });
  const errEl = h('div', { class: 'pair-error', role: 'alert', hidden: !error }, error || '');
  const waitText = h('span', { class: 'pair-wait-text' }, '');
  let abort = null;
  const cancelBtn = btn('Cancel', { variant: 'ghost', small: true, onClick: () => { if (abort) abort.abort(); } });
  const waitEl = h('div', { class: 'pair-wait', role: 'status', hidden: true },
    h('span', { class: 'pair-spinner', 'aria-hidden': 'true' }), waitText, cancelBtn);
  const goBtn = btn('Connect', { variant: 'primary', iconName: 'link', onClick: () => submit(), cls: 'pair-go' });

  const showError = (text) => {
    errEl.hidden = !text;
    errEl.textContent = text || '';
  };
  const setBusy = (busy, text = '') => {
    input.disabled = busy;
    goBtn.disabled = busy;
    waitEl.hidden = !busy;
    waitText.textContent = text;
    el.classList.toggle('waiting', busy);
  };

  async function runExchange(code, machineId) {
    showError('');
    abort = typeof AbortController === 'function' ? new AbortController() : null;
    setBusy(true, adding ? 'Connecting…' : 'Connecting to your PC…');
    try {
      const url = await pairSocketUrl(location.origin, machineId ? { machineId, code } : { code });
      const r = await exchangeCode({
        url,
        code,
        name: deviceName(),
        kind: deviceKind(),
        signal: abort ? abort.signal : undefined,
        onWaiting: (w) => { waitText.textContent = `Waiting for approval on ${w.pc || (adding ? 'that computer' : 'your PC')}… Press Allow there.`; },
      });
      if (adding) {
        if (!storePairing({ token: r.token, machineId: r.machineId }, { add: true })) {
          setBusy(false);
          showError('That computer runs an older TermPocket. Update it, then try again.');
          return;
        }
      } else {
        storePairing({ token: r.token, machineId: r.machineId });
      }
      api.close();
      onPaired({ machineId: r.machineId, name: r.name });
    } catch (err) {
      if (!current || current !== api) return;
      setBusy(false);
      showError(pairErrorText(err));
      input.focus();
    } finally {
      abort = null;
    }
  }

  function submit() {
    const what = classifyPairInput(input.value);
    if (!what) {
      showError(input.value.trim()
        ? 'That doesn’t look like a pairing code (XXXXX-XXXXX) or a pairing link.'
        : adding ? 'Type the pairing code the other computer shows.' : 'Type the pairing code your PC shows.');
      input.focus();
      return;
    }
    if (what.type === 'refused') {
      // A sync key: do not keep it on the screen either.
      input.value = '';
      showError(what.text);
      input.focus();
      return;
    }
    if (adding && what.type !== 'code' && what.type !== 'link') {
      showError('Type the pairing code here (like 7KQ2M-X9PDA).');
      input.focus();
      return;
    }
    if (what.type === 'navigate') { location.assign(what.href); return; }
    if (what.type === 'token') {
      storeLinkToken(what.token);
      resetFallback();
      api.close();
      onPaired({ machineId: urlMachine() });
      return;
    }
    runExchange(what.code, what.machineId);
  }
  input.addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); submit(); } });

  const host = location.host || 'this PC';
  const self = deviceKind() === 'phone' ? 'this phone' : 'this browser';
  const steps = adding
    ? h('ol', { class: 'pair-steps' },
      h('li', null, h('span', { class: 'step-n' }, '1'), h('div', null,
        h('b', null, 'On the other computer: TermPocket › Pair a device…'),
        h('span', { class: 'pair-sub' }, 'It shows a code like ', h('code', null, '7KQ2M-X9PDA'), '.'))),
      h('li', null, h('span', { class: 'step-n' }, '2'), h('div', null,
        h('b', null, 'Type the code here'))),
      h('li', null, h('span', { class: 'step-n' }, '3'), h('div', null,
        h('b', null, 'Press Allow on that computer'))))
    : h('ol', { class: 'pair-steps' },
      h('li', null, h('span', { class: 'step-n' }, '1'), h('div', null,
        h('b', null, 'On your PC: TermPocket tray › Pair a device…'),
        h('span', { class: 'pair-sub' }, 'It shows a code like ', h('code', null, '7KQ2M-X9PDA'), ' and a QR code. Without the TermPocket app, open ',
          h('code', null, 'http://localhost:8765/pair'), ' on the PC.'))),
      h('li', null, h('span', { class: 'step-n' }, '2'), h('div', null,
        h('b', null, 'Scan the QR code, or type the code here'),
        h('span', { class: 'pair-sub' }, 'If you started TermPocket from the home screen, type the code here: a scanned link opens the browser, which keeps its own pairing.'))),
      h('li', null, h('span', { class: 'step-n' }, '3'), h('div', null,
        h('b', null, 'Press Allow on the PC'),
        h('span', { class: 'pair-sub' }, 'The PC asks before it adds this device. Older PCs show a pairing link with ', h('code', null, '#token='), ': paste that link here.'))));
  const el = h('div', { class: 'pair-screen', role: 'dialog', 'aria-modal': 'true', 'aria-labelledby': 'pair-title' },
    h('div', { class: 'pair-inner' },
      h('div', { class: 'pair-logo', 'aria-hidden': 'true' }, h('span', { class: 'pair-prompt' }, '>'), h('span', { class: 'pair-cursor' }, '_')),
      h('h1', { id: 'pair-title', class: 'pair-title' }, adding ? 'Add a computer' : 'Pair with your PC'),
      h('p', { class: 'pair-lead' }, adding
        ? `Pair ${self} with another computer, for example your Mac. This page stays on the computer it is on until you switch.`
        : 'TermPocket drives your terminals, VS Code and desktop from this device. Your PC shows a one-time code to pair it.'),
      steps,
      h('div', { class: 'pair-form' }, input, goBtn),
      typeof onCancel === 'function'
        ? h('div', { class: 'pair-alt' }, btn(adding ? 'Cancel' : 'Not now', { variant: 'ghost', small: true, onClick: () => { api.close(); onCancel(); } }))
        : null,
      waitEl,
      errEl,
      h('div', { class: 'pair-foot' }, icon('lock', { size: 14 }),
        h('span', null, 'The pairing is stored only on this device · ', h('span', { class: 'mono' }, host)))));

  document.body.append(el);
  document.body.classList.add('pairing');
  requestAnimationFrame(() => el.classList.add('in'));
  const api = {
    close() {
      if (current !== api) return;
      current = null;
      if (abort) abort.abort();
      document.body.classList.remove('pairing');
      el.remove();
    },
  };
  current = api;
  if (pair && typeof pair === 'object') {
    if (pair.code) {
      input.value = formatCode(pair.code);
      runExchange(pair.code, pair.machineId);
    } else {
      showError('That pairing link is not valid. Type the code your PC shows.');
    }
  }
  return api;
}

export function isPairScreenOpen() {
  return current != null;
}
