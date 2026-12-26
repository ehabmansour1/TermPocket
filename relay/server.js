// TermPocket relay (optional, self-hosted) — runs on a public server you control (a VPS or any host that
// can run Node.js behind an HTTPS reverse proxy) so phones/laptops can reach the PC without opening any
// port at home. Tailscale is the default way to connect; the relay is for devices without Tailscale.
//
//   phone/laptop ──wss /ws?m=<id>──► relay ◄──wss /agent?m=<id> (control)── the agent's relay client (agent/src/relayClient.js) ──► agent :8765/ws
//                                       ◄──wss /agent/data?id=…&m=<id>──┘ (one data socket per client)
//
// The relay is a dumb, authenticated pipe: every client connection is spliced 1:1 onto a data socket
// that the PC bridge opens on request, and the bridge splices that onto a fresh local /ws connection
// to the agent. The agent's own token auth (first message) still protects everything end to end.
// The relay additionally serves the PWA static files so they don't use the PC's upload bandwidth.
//
// Relay 1.1 (PROTOCOL.md §10.14) serves several PCs: each registers on /agent?m=<machineId> (plus
// &default=0 for a PC that must never become the default); clients pick one with /ws?m=<machineId>.
// A client without m reaches the default machine when it is online, else the PC registered without m
// (an agent older than 1.1: the "legacy slot") when it is online, else the offline default (4503).
// /ws?pair=<tag> reaches the PC that announced that pairing tag. An m or pair client is never routed to
// another PC. Agents older than 1.1 keep working (legacy slot), as do clients without m.
//
// Config (env or .env file next to this script):
//   RELAY_KEY   shared secret the PC bridge must present (required, ≥ 32 chars)
//   PORT        listen port (required; the port your reverse proxy forwards to)
//   HOST        listen address (default 127.0.0.1). The relay speaks plain HTTP/WebSocket: put an HTTPS
//               reverse proxy (nginx, Caddy, your host's web panel) in front of it for wss://
//   WEB_ROOT    static PWA dir (default ./web — copy the repository's web/ folder there)
//   RELAY_DATA  folder for machines.json (default ./data; created with mode 0700). Not writable, or inside
//               WEB_ROOT: the state is kept in memory only (a WARN line says so).
//   RELAY_DEFAULT_MACHINE  fixed default machine id (empty = the first PC that registered without default=0)
//   RELAY_MAX_MACHINES     max known machine ids, online + remembered (1–256, default 16)
//   SYNC, SYNC_QUOTA_MB, SYNC_TTL_DAYS, SYNC_MIN_FREE_MB, SYNC_MAX_OBJ, SYNC_SWEEP_MS, SYNC_MAX_DEVICES
//               Relay 1.2 Upload/Get storage under RELAY_DATA/sync (sync.js; PROTOCOL.md §10.16). SYNC=0 turns
//               it off; it is off as well when RELAY_DATA is memory-only.
//   VAULT_QUOTA_MB  Relay 1.3: the vault's share of SYNC_QUOTA_MB (default 256): encrypted named refs whose
//               objects are kept (the catalogue of each computer's projects, the terminals' last output).
//   WEB_DEVICE_MB, WEB_UPLOAD_MB, SYNC_MAX_BROWSERS  Relay 1.4: browser devices (the website's server copy):
//               what one browser may keep in the vault (32), store in one UTC day (128) and how many there may
//               be (8).
//   UPDATES, UPDATES_FEED, UPDATES_POLL_MIN, UPDATES_MAX_MB
//               Relay 1.5 / TermPocket 2.4: mirrors the desktop app's updates under RELAY_DATA/updates (updates.js;
//               PROTOCOL.md §10.20): reads UPDATES_FEED (default the project's GitHub desktop-updates/latest.json)
//               every UPDATES_POLL_MIN minutes (10), keeps packages up to UPDATES_MAX_MB (150) each, and tells the
//               PCs at once. UPDATES=0 turns it off; it is off as well when RELAY_DATA is memory-only.
//   UPDATES_TEST_POLL_MS  tests only (50-600000): the first poll and the interval in ms, and http:// allowed to
//               127.0.0.1 / [::1] / localhost. Never set it on a real relay.
//
// The PC side is configured in <agent config dir>/relay.json: { "url": "wss://pc.example.com", "key": "<RELAY_KEY>" }.

import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { fileURLToPath } from 'node:url';
import { WebSocketServer } from 'ws';
import { createSync } from './sync.js';
import { createUpdates } from './updates.js';

const HERE = path.dirname(fileURLToPath(import.meta.url));
loadDotEnv(path.join(HERE, '.env'));

const MACHINE_RE = /^[0-9A-Za-z_-]{8,64}$/;
const TAG_RE = /^[0-9a-f]{32}$/;
/** The slot of a PC that registered without m (an agent older than 1.1). Cannot match MACHINE_RE. */
const LEGACY = '~legacy';

const KEY = process.env.RELAY_KEY || '';
const PORT = Number(process.env.PORT || 0);
const HOST = process.env.HOST || '127.0.0.1';
const WEB_ROOT = path.resolve(HERE, process.env.WEB_ROOT || 'web');
const RELAY_DATA = path.resolve(HERE, process.env.RELAY_DATA || 'data');
const VERSION = readVersion();

if (KEY.length < 32) { console.error('RELAY_KEY missing or too short'); process.exit(1); }
if (!PORT) { console.error('PORT missing'); process.exit(1); }

const ENV_DEFAULT = (process.env.RELAY_DEFAULT_MACHINE || '').trim() || null;
if (ENV_DEFAULT !== null && !MACHINE_RE.test(ENV_DEFAULT)) {
  console.error('RELAY_DEFAULT_MACHINE must be a machine id (8-64 characters of 0-9 A-Z a-z _ -), or empty');
  process.exit(1);
}
const MAX_MACHINES = readMaxMachines();

const MAX_PAYLOAD = 16 * 1024 * 1024;
const PAIR_TIMEOUT_MS = 15_000;          // bridge must open the data socket within this
const MAX_PENDING_BYTES = 4 * 1024 * 1024; // client bytes buffered before the data socket exists
const HIGH_WATER = 8 * 1024 * 1024;      // pause the source when the destination buffers this much
const LOW_WATER = 1 * 1024 * 1024;
const MAX_CLIENTS = 64;                  // all PCs together
const MAX_CLIENTS_PER_MACHINE = 32;
const CONN_RATE = { windowMs: 60_000, max: 60 }; // new client sockets per IP per minute
const AGENT_FAIL_RATE = { windowMs: 600_000, max: 10 };
const MAX_TAGS = 3;                      // pairing tags per PC
const TAG_TTL_MS = 11 * 60_000;          // a pairing code lives 10 minutes on the PC

const log = (lvl, ...a) => console.log(new Date().toISOString(), lvl, ...a);

function loadDotEnv(file) {
  try {
    for (const line of fs.readFileSync(file, 'utf8').split(/\r?\n/)) {
      const m = /^\s*([A-Z0-9_]+)\s*=\s*(.*?)\s*$/.exec(line);
      if (m && process.env[m[1]] === undefined) process.env[m[1]] = m[2].replace(/^['"]|['"]$/g, '');
    }
  } catch { /* optional */ }
}

function readVersion() {
  try {
    const v = JSON.parse(fs.readFileSync(path.join(HERE, 'package.json'), 'utf8')).version;
    if (typeof v === 'string' && v) return v;
  } catch { /* falls through */ }
  return '1.5.0';
}

function readMaxMachines() {
  const raw = (process.env.RELAY_MAX_MACHINES || '').trim();
  if (!raw) return 16;
  const n = Number(raw);
  if (!Number.isInteger(n) || n < 1 || n > 256) {
    console.error('RELAY_MAX_MACHINES must be a whole number from 1 to 256');
    process.exit(1);
  }
  return n;
}

function keyMatches(given) {
  if (typeof given !== 'string') return false;
  const a = crypto.createHash('sha256').update(given).digest();
  const b = crypto.createHash('sha256').update(KEY).digest();
  return crypto.timingSafeEqual(a, b);
}

// The relay sits behind the host's reverse proxy, so the socket peer is the proxy. Trust only the
// LAST X-Forwarded-For hop (the one the proxy appended) and only when the peer is loopback: earlier
// hops are whatever the client sent and would let it pick its own rate-limit key.
function clientIp(req) {
  const peer = (req.socket.remoteAddress || '').replace(/^::ffff:/, '');
  const loop = peer === '127.0.0.1' || peer === '::1';
  const xff = req.headers['x-forwarded-for'];
  if (loop && typeof xff === 'string' && xff.trim()) {
    const hops = xff.split(',').map((h) => h.trim()).filter(Boolean);
    if (hops.length) return hops[hops.length - 1];
  }
  const xri = req.headers['x-real-ip'];
  if (loop && typeof xri === 'string' && xri.trim()) return xri.trim();
  return peer || 'unknown';
}

function makeLimiter({ windowMs, max }) {
  const hits = new Map();
  setInterval(() => {
    const now = Date.now();
    for (const [k, v] of hits) if (now - v.start > windowMs) hits.delete(k);
  }, windowMs).unref();
  return {
    blocked(k) { const v = hits.get(k); return !!v && Date.now() - v.start <= windowMs && v.n >= max; },
    hit(k) {
      const now = Date.now();
      const v = hits.get(k);
      if (!v || now - v.start > windowMs) hits.set(k, { start: now, n: 1 }); else v.n++;
    },
  };
}
const connLimiter = makeLimiter(CONN_RATE);
const agentFailLimiter = makeLimiter(AGENT_FAIL_RATE);

/** `machine` for logs: "legacy" or the last 6 characters of the id (ids are not secret, but keep logs short). */
const label = (key) => (key === LEGACY ? 'legacy' : `…${key.slice(-6)}`);

// ---------------------------------------------------------------- persisted state (RELAY_DATA/machines.json)

/** Is `child` the folder `parent` or inside it (case-insensitive where the file system usually is)? */
function isInside(child, parent) {
  const fold = (p) => (process.platform === 'win32' || process.platform === 'darwin' ? p.toLowerCase() : p);
  const c = fold(path.resolve(child));
  const p = fold(path.resolve(parent));
  return c === p || c.startsWith(p.endsWith(path.sep) ? p : p + path.sep);
}

const STATE_FILE = path.join(RELAY_DATA, 'machines.json');
const DATA_IN_WEB = isInside(RELAY_DATA, WEB_ROOT);
const persist = prepareDataDir();
/** machines[id] = { first, lastSeen } (ms). `default` is never LEGACY. */
let state = { v: 1, default: null, machines: Object.create(null) };
let lastSaveWarn = 0;

function prepareDataDir() {
  if (DATA_IN_WEB) {
    log('WARN', `RELAY_DATA (${RELAY_DATA}) is inside WEB_ROOT: the machine list is kept in memory only (set RELAY_DATA to a folder outside ${WEB_ROOT})`);
    return false;
  }
  try {
    fs.mkdirSync(RELAY_DATA, { recursive: true, mode: 0o700 });
    fs.accessSync(RELAY_DATA, fs.constants.W_OK);
    return true;
  } catch (e) {
    log('WARN', `RELAY_DATA (${RELAY_DATA}) is not writable (${e.code || e.message}): the machine list is kept in memory only, so the default PC is chosen again after a restart`);
    return false;
  }
}

function loadState() {
  if (!persist) return;
  let text;
  try {
    text = fs.readFileSync(STATE_FILE, 'utf8');
  } catch (e) {
    if (e.code !== 'ENOENT') log('WARN', `cannot read ${STATE_FILE} (${e.code || e.message}); starting with an empty machine list`);
    return;
  }
  let raw = null;
  try { raw = JSON.parse(text.replace(/^\uFEFF/, '')); } catch { raw = null; }
  if (!raw || typeof raw !== 'object' || Array.isArray(raw) || !raw.machines || typeof raw.machines !== 'object' || Array.isArray(raw.machines)) {
    const bad = `${STATE_FILE}.corrupt`;
    try { fs.renameSync(STATE_FILE, bad); } catch { /* best effort */ }
    log('WARN', `${STATE_FILE} is not valid; moved it to ${path.basename(bad)} and started with an empty machine list`);
    return;
  }
  const num = (v) => (Number.isFinite(v) && v >= 0 ? Math.floor(v) : null);
  const machinesIn = Object.create(null);
  for (const [id, e] of Object.entries(raw.machines)) {
    if (!MACHINE_RE.test(id) || !e || typeof e !== 'object') continue;
    machinesIn[id] = { first: num(e.first), lastSeen: num(e.lastSeen) };
  }
  state = {
    v: 1,
    default: typeof raw.default === 'string' && MACHINE_RE.test(raw.default) ? raw.default : null,
    machines: machinesIn,
  };
}

/** Atomic write (tmp + rename, 0600). On register, unregister, default change and eviction only. */
function saveState() {
  if (!persist) return;
  const tmp = `${STATE_FILE}.${process.pid}.tmp`;
  try {
    fs.writeFileSync(tmp, `${JSON.stringify(state, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
    fs.renameSync(tmp, STATE_FILE);
  } catch (e) {
    try { fs.rmSync(tmp, { force: true }); } catch { /* ignore */ }
    if (Date.now() - lastSaveWarn > 60_000) {
      lastSaveWarn = Date.now();
      log('WARN', `cannot write ${STATE_FILE} (${e.code || e.message}); the machine list stays in memory`);
    }
  }
}

loadState();

// ---------------------------------------------------------------- static files

const MIME = {
  '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.mjs': 'text/javascript; charset=utf-8',
  '.css': 'text/css; charset=utf-8', '.json': 'application/json', '.webmanifest': 'application/manifest+json',
  '.svg': 'image/svg+xml', '.png': 'image/png', '.ico': 'image/x-icon', '.woff2': 'font/woff2', '.txt': 'text/plain; charset=utf-8',
};
const NO_CACHE = new Set(['/index.html', '/sw.js', '/manifest.webmanifest']);

function securityHeaders(res) {
  res.setHeader('X-Content-Type-Options', 'nosniff');
  res.setHeader('Referrer-Policy', 'no-referrer');
  res.setHeader('X-Frame-Options', 'DENY');
  res.setHeader('Strict-Transport-Security', 'max-age=31536000');
  // A relay is a private door to someone's PC: keep it out of search engines and link previews.
  // Set RELAY_ALLOW_INDEXING=1 to opt out.
  if (process.env.RELAY_ALLOW_INDEXING !== '1') res.setHeader('X-Robots-Tag', 'noindex, nofollow, noarchive, nosnippet');
}

const ROBOTS_TXT = 'User-agent: *\nDisallow: /\n';

function serveStatic(req, res) {
  let pathname;
  try { pathname = decodeURIComponent(new URL(req.url, 'http://x').pathname); } catch { res.writeHead(400).end(); return; }
  if (pathname === '/') pathname = '/index.html';
  if (pathname.includes('\0') || pathname.includes('\\') || pathname.split('/').some(s => s === '..' || s.startsWith('.'))) {
    res.writeHead(404).end('not found'); return;
  }
  const file = path.join(WEB_ROOT, pathname);
  if (!file.startsWith(WEB_ROOT + path.sep)) { res.writeHead(404).end('not found'); return; }
  // Never serve the relay's state folder (nothing is written there in that case, but an older file may be).
  if (DATA_IN_WEB && isInside(file, RELAY_DATA)) { res.writeHead(404).end('not found'); return; }
  fs.stat(file, (err, st) => {
    if (err || !st.isFile()) { res.writeHead(404).end('not found'); return; }
    const etag = `"${st.size.toString(16)}-${Math.floor(st.mtimeMs).toString(16)}"`;
    res.setHeader('Content-Type', MIME[path.extname(file).toLowerCase()] || 'application/octet-stream');
    res.setHeader('ETag', etag);
    res.setHeader('Cache-Control', NO_CACHE.has(pathname) ? 'no-cache' : 'public, max-age=3600');
    if (req.headers['if-none-match'] === etag) { res.writeHead(304).end(); return; }
    res.writeHead(200, { 'Content-Length': st.size });
    if (req.method === 'HEAD') { res.end(); return; }
    fs.createReadStream(file).pipe(res);
  });
}

// ---------------------------------------------------------------- routing state

const machines = new Map();   // key (machine id or LEGACY) → { ws, ip, since, mayDefault, tags: Set<string> } (online control sockets)
const pairTags = new Map();   // tag → { key, until }
const pending = new Map();    // id → { client, machine: key, queue, bytes, timer, onMsg }
const perMachine = new Map(); // key → open client count
let clientCount = 0;

// Relay 1.2: /sync/v1 (Upload/Get; the vault since 1.3; browser devices since 1.4). createSync touches no file;
// start() runs once the port is ours.
const sync = createSync({
  dataDir: persist ? path.join(RELAY_DATA, 'sync') : null,
  env: process.env,
  keyMatches,
  clientIp,
  makeLimiter,
  log,
  notify: (msg, exceptMachine) => {
    for (const [k, m] of machines) if (k !== LEGACY && k !== exceptMachine && m.ws.readyState === 1) m.ws.send(JSON.stringify(msg));
  },
  // GET /sync/v1/vault lists the sync computers with these (as /healthz?m= answers).
  isOnline: (m) => machines.has(m),
  lastSeen: (m) => (machines.has(m) ? Date.now() : (state.machines[m]?.lastSeen ?? null)),
});

// Relay 1.5: /updates/v1 (the desktop app's updates, mirrored from the feed). createUpdates touches no file;
// start() runs once the port is ours.
const updates = createUpdates({
  dataDir: persist ? path.join(RELAY_DATA, 'updates') : null,
  env: process.env,
  log,
  notify: (msg) => {
    for (const [k, m] of machines) if (k !== LEGACY && m.ws.readyState === 1) m.ws.send(JSON.stringify(msg));
  },
  keyMatches,
  clientIp,
  makeLimiter,
  version: VERSION,
});

/** The default machine id (may be offline), or null. */
const defaultKey = () => ENV_DEFAULT ?? state.default;

/** Target of a client without m or pair (D1): an online default, else the online legacy slot, else the offline default. */
function noMTarget() {
  const d = defaultKey();
  if (d && machines.has(d)) return d;
  if (machines.has(LEGACY)) return LEGACY;
  return d;
}

function sendCtl(key, obj) {
  const a = machines.get(key);
  if (a && a.ws.readyState === 1) a.ws.send(JSON.stringify(obj));
}

/** Tells every registered (non-legacy) PC whether it is the default now. */
function pushDefaultState() {
  for (const key of machines.keys()) {
    if (key !== LEGACY) sendCtl(key, { t: 'state', isDefault: defaultKey() === key });
  }
}

/** Looks a pairing tag up (expired → none). */
function tagTarget(tag) {
  const e = pairTags.get(tag);
  if (!e) return null;
  if (e.until <= Date.now()) { pairTags.delete(tag); return null; }
  return e.key;
}

/** Removes every tag `key` owns. */
function dropTags(key) {
  for (const [tag, e] of pairTags) if (e.key === key) pairTags.delete(tag);
}

setInterval(() => {
  const now = Date.now();
  for (const [tag, e] of pairTags) if (e.until <= now) pairTags.delete(tag);
}, 60_000).unref();

/**
 * Room for a new machine id: when the known ids (online + remembered) reach RELAY_MAX_MACHINES, forget the
 * remembered, offline, non-default one seen longest ago. Returns false when none can be forgotten.
 */
function makeRoomFor(key) {
  if (key === LEGACY || machines.has(key) || state.machines[key]) return true;
  const known = new Set(Object.keys(state.machines));
  for (const k of machines.keys()) if (k !== LEGACY) known.add(k);
  if (known.size < MAX_MACHINES) return true;
  let victim = null;
  let oldest = Infinity;
  for (const [id, e] of Object.entries(state.machines)) {
    if (machines.has(id) || id === state.default || id === ENV_DEFAULT) continue;
    const seen = e.lastSeen ?? e.first ?? 0;
    if (seen < oldest) { oldest = seen; victim = id; }
  }
  if (victim === null) return false;
  delete state.machines[victim];
  saveState();
  log('INFO', `forgot PC ${label(victim)} (RELAY_MAX_MACHINES=${MAX_MACHINES} reached)`);
  return true;
}

// Splice two sockets with simple back-pressure.
function splice(a, b, tag) {
  const pump = (src, dst) => {
    src.on('message', (data, isBinary) => {
      if (dst.readyState !== 1) return;
      dst.send(data, { binary: isBinary });
      if (dst.bufferedAmount > HIGH_WATER && src._socket && !src._paused) {
        src._paused = true; src._socket.pause();
        const t = setInterval(() => {
          if (dst.readyState !== 1 || dst.bufferedAmount < LOW_WATER) {
            clearInterval(t); src._paused = false; if (src._socket) src._socket.resume();
          }
        }, 50);
      }
    });
  };
  pump(a, b); pump(b, a);
  const closeOther = (other) => (code, reason) => {
    if (other.readyState === 0 || other.readyState === 1) {
      const c = (code >= 3000 && code <= 4999) || code === 1000 ? code : 1000;
      try { other.close(c, reason); } catch { other.terminate(); }
    }
  };
  a.on('close', closeOther(b)); b.on('close', closeOther(a));
  a.on('error', () => {}); b.on('error', () => {});
  log('INFO', `spliced ${tag}`);
}

// ---------------------------------------------------------------- servers

function healthz(req, res, url) {
  res.setHeader('Access-Control-Allow-Origin', '*');
  res.setHeader('Cache-Control', 'no-store');
  let m = null;
  try { m = new URL(url, 'http://x').searchParams.get('m'); } catch { m = ''; }
  if (m === null) {
    const d = defaultKey();
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: true, relay: VERSION, multi: true, pcOnline: machines.has(LEGACY) || (d !== null && machines.has(d)), sync: sync.enabled ? 1 : 0, ...updatesField() }));
    return;
  }
  if (!MACHINE_RE.test(m)) {
    res.writeHead(400, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ ok: false }));
    return;
  }
  const online = machines.has(m);
  const lastSeen = online ? Date.now() : (state.machines[m]?.lastSeen ?? null);
  res.writeHead(200, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify({ ok: true, relay: VERSION, multi: true, online, pcOnline: online, lastSeen, default: defaultKey() === m, sync: sync.enabled ? 1 : 0, ...updatesField() }));
}

/** /healthz `updates`: the mirrored desktop version or null; absent when the mirror is off. */
function updatesField() {
  return updates.enabled ? { updates: updates.current() } : {};
}

const server = http.createServer((req, res) => {
  securityHeaders(res);
  const url = req.url || '/';
  if (updates.enabled && (url === '/updates/v1' || url.startsWith('/updates/v1/') || url.startsWith('/updates/v1?'))) { updates.handle(req, res); return; }
  if (url.startsWith('/sync/v1/') || url === '/sync/v1' || url.startsWith('/sync/v1?')) { sync.handle(req, res); return; }
  if (url === '/healthz' || url.startsWith('/healthz?')) { healthz(req, res, url); return; }
  if (req.method !== 'GET' && req.method !== 'HEAD') { res.writeHead(405).end(); return; }
  if ((url === '/robots.txt' || url.startsWith('/robots.txt?')) && process.env.RELAY_ALLOW_INDEXING !== '1') {
    res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8', 'Cache-Control': 'public, max-age=86400' });
    res.end(req.method === 'HEAD' ? undefined : ROBOTS_TXT);
    return;
  }
  serveStatic(req, res);
});

const wssClient = new WebSocketServer({ noServer: true, maxPayload: MAX_PAYLOAD, perMessageDeflate: false });
const wssAgent = new WebSocketServer({ noServer: true, maxPayload: 64 * 1024 });
const wssData = new WebSocketServer({ noServer: true, maxPayload: MAX_PAYLOAD, perMessageDeflate: false });

server.on('upgrade', (req, socket, head) => {
  const ip = clientIp(req);
  let u;
  try { u = new URL(req.url, 'http://x'); } catch { socket.destroy(); return; }
  const reject = (code, msg) => { socket.write(`HTTP/1.1 ${code} ${msg}\r\nConnection: close\r\n\r\n`); socket.destroy(); };
  const m = u.searchParams.get('m');
  if (m !== null && !MACHINE_RE.test(m)) return reject(400, 'Bad Request');
  const tag = u.searchParams.get('pair');
  if (tag !== null && !TAG_RE.test(tag)) return reject(400, 'Bad Request');

  if (u.pathname === '/ws') {
    if (connLimiter.blocked(ip)) return reject(429, 'Too Many Requests');
    connLimiter.hit(ip);
    if (clientCount >= MAX_CLIENTS) return reject(503, 'Busy');
    let target;
    let why;
    if (m !== null) { target = m; why = 'm'; }
    else if (tag !== null) { target = tagTarget(tag); why = 'pair'; }
    else { target = noMTarget(); why = 'none'; }
    wssClient.handleUpgrade(req, socket, head, ws => onClient(ws, req, ip, target, why));
    return;
  }
  if (u.pathname === '/agent' || u.pathname === '/agent/data') {
    if (agentFailLimiter.blocked(ip)) return reject(429, 'Too Many Requests');
    const auth = req.headers.authorization || '';
    const given = auth.startsWith('Bearer ') ? auth.slice(7) : '';
    if (!keyMatches(given)) { agentFailLimiter.hit(ip); log('WARN', `bad relay key from ${ip}`); return reject(401, 'Unauthorized'); }
    if (u.pathname === '/agent') {
      const key = m ?? LEGACY;
      const mayDefault = u.searchParams.get('default') !== '0';
      if (!makeRoomFor(key)) { log('WARN', `refused PC ${label(key)} from ${ip}: RELAY_MAX_MACHINES=${MAX_MACHINES} PCs are online`); return reject(503, 'Too many PCs'); }
      wssAgent.handleUpgrade(req, socket, head, ws => onAgent(ws, ip, key, mayDefault));
    } else {
      wssData.handleUpgrade(req, socket, head, ws => onData(ws, u.searchParams.get('id'), m ?? LEGACY));
    }
    return;
  }
  reject(404, 'Not Found');
});

function onClient(ws, req, ip, target, why) {
  clientCount++;
  let countedFor = null;
  ws.on('close', () => {
    clientCount--;
    if (countedFor !== null) {
      const n = (perMachine.get(countedFor) || 1) - 1;
      if (n > 0) perMachine.set(countedFor, n); else perMachine.delete(countedFor);
    }
  });
  ws.on('error', () => {});
  if (!target || !machines.has(target)) {
    // After the upgrade (browsers cannot read HTTP statuses of a refused upgrade).
    if (why === 'pair' && !target) ws.close(4404, 'unknown pairing code');
    else if (why === 'm' && !state.machines[target]) ws.close(4503, 'unknown PC');
    else ws.close(4503, 'PC offline');
    return;
  }
  if ((perMachine.get(target) || 0) >= MAX_CLIENTS_PER_MACHINE) { ws.close(1013, 'too many connections to this PC'); return; }
  perMachine.set(target, (perMachine.get(target) || 0) + 1);
  countedFor = target;

  const id = crypto.randomBytes(16).toString('base64url');
  const entry = { client: ws, machine: target, queue: [], bytes: 0, timer: null, onMsg: null };
  pending.set(id, entry);
  const onMsg = (data, isBinary) => {
    entry.bytes += data.length;
    if (entry.bytes > MAX_PENDING_BYTES) { ws.close(1009, 'too much data before PC answered'); return; }
    entry.queue.push({ data, isBinary });
  };
  entry.onMsg = onMsg;
  ws.on('message', onMsg);
  ws.on('close', () => { if (pending.get(id) === entry) { clearTimeout(entry.timer); pending.delete(id); sendCtl(target, { t: 'cancel', id }); } });
  entry.timer = setTimeout(() => {
    if (pending.get(id) === entry) { pending.delete(id); ws.close(4504, 'PC did not answer'); }
  }, PAIR_TIMEOUT_MS);
  sendCtl(target, { t: 'open', id, ip, origin: req.headers.origin || '', ua: String(req.headers['user-agent'] || '').slice(0, 200) });
}

function onAgent(ws, ip, key, mayDefault) {
  const old = machines.get(key);
  if (old) {
    log('INFO', `PC ${label(key)} replaced by a new connection from ${ip}`);
    dropTags(key);
    try { old.ws.close(4000, 'replaced'); } catch { /* ignore */ }
  }
  const now = Date.now();
  const me = { ws, ip, since: now, mayDefault, tags: new Set(), alive: true };
  machines.set(key, me);
  if (key !== LEGACY) {
    const e = state.machines[key] ?? (state.machines[key] = { first: now, lastSeen: now });
    e.lastSeen = now;
    if (!state.default && mayDefault) state.default = key;
    saveState();
  }
  log('INFO', `PC ${label(key)} connected from ${ip}${key !== LEGACY && defaultKey() === key ? ' (default)' : ''}`);
  ws.on('pong', () => { me.alive = true; });
  ws.on('message', (data) => {
    if (machines.get(key) !== me) return;
    let msg;
    try { msg = JSON.parse(data); } catch { return; }
    if (!msg || typeof msg !== 'object') return;
    if (msg.t === 'ping') {
      if (ws.readyState === 1) ws.send(JSON.stringify({ t: 'pong', at: msg.at }));
    } else if (msg.t === 'pair') {
      const tags = msg.tags;
      if (!Array.isArray(tags) || tags.length > MAX_TAGS || !tags.every((t) => typeof t === 'string' && TAG_RE.test(t))) return;
      dropTags(key);
      me.tags = new Set(tags);
      const until = Date.now() + TAG_TTL_MS;
      for (const t of me.tags) pairTags.set(t, { key, until });
    } else if (msg.t === 'make-default' && key !== LEGACY) {
      state.default = key;
      saveState();
      if (ENV_DEFAULT !== null && ENV_DEFAULT !== key) log('WARN', 'make-default ignored: RELAY_DEFAULT_MACHINE is set');
      else log('INFO', `PC ${label(key)} is now the default`);
      pushDefaultState();
    }
  });
  ws.on('close', () => {
    if (machines.get(key) !== me) return;
    machines.delete(key);
    dropTags(key);
    if (key !== LEGACY) {
      const e = state.machines[key];
      if (e) e.lastSeen = Date.now();
      saveState();
    }
    log('INFO', `PC ${label(key)} disconnected`);
    for (const [id, e] of pending) {
      if (e.machine !== key) continue;
      clearTimeout(e.timer);
      pending.delete(id);
      e.client.close(4503, 'PC offline');
    }
  });
  ws.on('error', () => {});
  if (ws.readyState === 1) {
    ws.send(JSON.stringify({ t: 'hello', relay: VERSION, multi: true, machine: key === LEGACY ? null : key, isDefault: key !== LEGACY && defaultKey() === key, sync: sync.hello() }));
    // A PC that was off learns of a mirrored update at once (PROTOCOL.md §10.14; older PCs ignore it).
    const u = updates.current();
    if (key !== LEGACY && u) ws.send(JSON.stringify({ t: 'update', version: u }));
  }
}

function onData(ws, id, machine) {
  const entry = id && pending.get(id);
  // A data socket only answers a client routed to the PC that opens it (the entry stays for that PC).
  if (!entry || entry.machine !== machine) { ws.close(4404, 'unknown id'); return; }
  pending.delete(id);
  clearTimeout(entry.timer);
  const client = entry.client;
  client.off('message', entry.onMsg);
  if (client.readyState !== 1) { ws.close(1000); return; }
  for (const m of entry.queue) ws.send(m.data, { binary: m.isBinary });
  splice(client, ws, `${id.slice(0, 6)} (${label(machine)})`);
}

// Keep-alive: proxies drop idle sockets; also reap dead ones.
setInterval(() => {
  for (const wss of [wssClient, wssAgent, wssData]) {
    for (const ws of wss.clients) {
      if (ws._dead) { ws.terminate(); continue; }
      ws._dead = true;
      ws.once('pong', () => { ws._dead = false; });
      try { ws.ping(); } catch {}
    }
  }
}, 25_000).unref();

// Bounded request reading (an upgraded WebSocket is not affected by either).
server.headersTimeout = 20_000;
server.requestTimeout = 120_000;
// Another relay already listening (e.g. a cron restart while the old one runs): exit before touching any file.
server.on('error', (e) => {
  if (server.listening) { log('WARN', `server error: ${e.code || e.message}`); return; }
  log('ERROR', `cannot listen on ${HOST}:${PORT} (${e.code || e.message}); exiting`);
  process.exit(1);
});
server.listen(PORT, HOST, () => {
  log('INFO', `TermPocket relay ${VERSION} on ${HOST}:${PORT}, web ${WEB_ROOT}, data ${persist ? RELAY_DATA : '(memory only)'}${ENV_DEFAULT ? `, default PC ${label(ENV_DEFAULT)} (RELAY_DEFAULT_MACHINE)` : ''}`);
  sync.start();
  updates.start();
});
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.on(sig, () => {
    log('INFO', `${sig}, exiting`);
    updates.stop();
    Promise.race([sync.flush().catch(() => {}), new Promise((r) => setTimeout(r, 2000))]).finally(() => process.exit(0));
  });
}
process.on('uncaughtException', (e) => log('ERROR', 'uncaught', e && e.stack || e));
