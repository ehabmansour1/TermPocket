#!/usr/bin/env node
// TermPocket agent entry point: load config, start the HTTP/WebSocket server with all handler sets,
// print the pairing info (URL + QR), and shut down gracefully on SIGINT/SIGTERM.
//
// `--managed` (the TermPocket desktop app's "engine", PROTOCOL.md §10): no banner or QR; stdout carries
// only JSON status lines ({"t":"ready"|"relay"|"tailscale"|"pair"|"fatal", ...}), every log line goes to
// stderr, and the agent exits when its stdin reaches EOF (the app went away) as well as on SIGTERM.
// The app writes control lines to stdin: `{"t":"svc","pipe","secret"}` connects the file services
// (svcClient.js, PROTOCOL.md §10.12) and `{"t":"pair.decide","req","allow"}` answers a pairing request
// (pairing.js, PROTOCOL.md §10.13). The terminals live in the app's terminal host (termpocket-ptyd), reached
// through those services (ptyFacade.js, PROTOCOL.md §10.17), so exiting never ends them. The engine never loads
// node-pty; without the app (a standalone run) it has no terminals.

import './legacyEnv.js'; // first: old VSCONTROL_* variables → TERMPOCKET_* before anything reads them
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFile } from 'node:child_process';
import qrcode from 'qrcode-terminal';
import { loadConfig } from './config.js';
import { createAgentServer, createPhoneRegistry, pairingLink, VERSION } from './server.js';
import { createDeviceStore } from './devices.js';
import { createPairing } from './pairing.js';
import { createRelayAdmin } from './relayAdmin.js';
import { createPtyFacade } from './ptyFacade.js';
import { createShellSettingHandlers } from './shellSetting.js';
import { createVscodeHub } from './vscodeHub.js';
import { loadRelayConfig, startRelayClient } from './relayClient.js';
import { createLogRing, redactSecrets } from './monitor.js';
import { createDemoHelper, DEMO_IDENTITY, isDemo } from './demo.js';
import { createDoorHelperPart, createSvcForwarder, DOOR_PARTS } from './svcClient.js';
import { createSyncNet } from './syncNet.js';

// ------------------------------------------------------------------------------------------------
// Logging: concise timestamped lines. A logger is {info, warn, error, debug, child(scope)};
// debug lines are printed only when TERMPOCKET_DEBUG=1. INFO/WARN/ERROR lines are also kept (redacted)
// in a 200-line ring buffer for the local monitor (GET /status). The printed line is redacted the same way:
// in managed mode the desktop app copies stderr verbatim into engine.log.
// ------------------------------------------------------------------------------------------------

const DEBUG = /^(1|true|yes)$/i.test(process.env.TERMPOCKET_DEBUG ?? '');
const logRing = createLogRing(200);

// ------------------------------------------------------------------------------------------------
// Managed mode (--managed): stdout is a machine-read channel of JSON lines, so nothing else may write
// there. console.log/info (our logger and any module that logs on its own) go to stderr instead.
// ------------------------------------------------------------------------------------------------

const MANAGED = process.argv.slice(2).includes('--managed');
if (MANAGED) {
  const toStderr = (...args) => console.error(...args);
  console.log = toStderr;
  console.info = toStderr;
  console.debug = toStderr;
}

/**
 * Test knobs (m67-spec §11.6), honoured only with argv `--test` (the conformance suite; never the app): the same
 * flag names as tp-door's `test-knobs` build, so one suite drives both front doors. Without `--test` nothing below
 * changes any behaviour. `--test-auth-timeout-ms N`, `--test-rate-limit max,windowMs`, `--test-web-root DIR`,
 * `--test-vsc-call-timeout-ms N`, `--test-pair-approval-ms N`, and the stdin control line
 * `{"t":"test.clock","advanceMs":N}` (moves the clock of pairing expiry, the approval window, the
 * device.connected throttle and device lastSeen forward).
 */
const ARGV = process.argv.slice(2);
const TEST = ARGV.includes('--test');
function knob(name) {
  if (!TEST) return undefined;
  const i = ARGV.indexOf(name);
  return i >= 0 && i + 1 < ARGV.length ? ARGV[i + 1] : undefined;
}
function knobMs(name) {
  const v = knob(name);
  if (v === undefined) return undefined;
  const n = Number(v);
  if (!Number.isInteger(n) || n < 1 || n > 3_600_000) throw new Error(`${name} must be a whole number of milliseconds (1 to 3600000), not ${JSON.stringify(v)}`);
  return n;
}
const TEST_KNOBS = (() => {
  if (!TEST) return null;
  const k = {
    authTimeoutMs: knobMs('--test-auth-timeout-ms'),
    vscCallTimeoutMs: knobMs('--test-vsc-call-timeout-ms'),
    pairApprovalMs: knobMs('--test-pair-approval-ms'),
    webRoot: knob('--test-web-root'),
    rateLimit: undefined,
  };
  const rl = knob('--test-rate-limit');
  if (rl !== undefined) {
    const m = /^(\d{1,6}),(\d{1,9})$/.exec(rl);
    if (!m || Number(m[1]) < 1 || Number(m[2]) < 1) throw new Error(`--test-rate-limit must be max,windowMs, not ${JSON.stringify(rl)}`);
    k.rateLimit = { max: Number(m[1]), windowMs: Number(m[2]) };
  }
  if (k.webRoot !== undefined) k.webRoot = path.resolve(k.webRoot);
  return k;
})();
/** Added to Date.now() by `test.clock` (only ever non-zero under --test). */
let testClockOffset = 0;
const testNow = () => Date.now() + testClockOffset;

/** Managed mode: stdin control lines are buffered up to this many characters (the tail is kept). */
const STDIN_MAX_BUFFER = 64 * 1024;
/** Managed mode: how long to wait for the services endpoint on stdin before the relay starts here. */
const SVC_START_GRACE_MS = 500;
/** …and for the host's first `ready` (does its door run the relay? PROTOCOL.md §10.19). */
const DOOR_DECIDE_MS = 10_000;

/** Set once the `ready` line went out: a `fatal` line is only sent for a failed start. */
let managedReady = false;

/** Managed mode: one JSON status line on stdout (PROTOCOL.md §10). A no-op otherwise. */
function emit(obj) {
  if (!MANAGED) return;
  try {
    process.stdout.write(`${JSON.stringify(obj)}\n`);
  } catch {
    /* the app closed its end; stdin EOF ends us shortly */
  }
}

/** Managed mode: tell the app why the start failed (before exiting non-zero). */
function emitFatal(message, extra = {}) {
  if (managedReady) return;
  emit({ t: 'fatal', message: String(message), ...extra });
}

/** Exit once stdout has been flushed (pipes are asynchronous on macOS: a last line could be lost). */
function exitAfterFlush(code) {
  const done = () => process.exit(code);
  const t = setTimeout(done, 1000);
  t.unref?.();
  try {
    process.stdout.write('', done);
  } catch {
    done();
  }
}

function stamp() {
  const d = new Date();
  const p = (n, w = 2) => String(n).padStart(w, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

function format(args) {
  return args.map((a) => (a instanceof Error ? a.stack || a.message : typeof a === 'string' ? a : safeJson(a))).join(' ');
}

function safeJson(v) {
  try {
    return JSON.stringify(v);
  } catch {
    return String(v);
  }
}

export function createLogger(scope = '') {
  const prefix = scope ? ` [${scope}]` : '';
  const write = (level, args) => {
    const text = format(args);
    // No code path logs a secret on purpose; this is the safety net (tokens, codes, #pair= links, the relay key).
    const line = redactSecrets(`${stamp()} ${level}${prefix} ${text}`, logRing.secrets);
    if (level !== 'DEBUG') {
      try {
        logRing.push(level, scope, text);
      } catch {
        /* the monitor buffer must never break logging */
      }
    }
    if (level === 'ERROR' || level === 'WARN ') console.error(line);
    else console.log(line);
  };
  return {
    info: (...args) => write('INFO ', args),
    warn: (...args) => write('WARN ', args),
    error: (...args) => write('ERROR', args),
    debug: DEBUG ? (...args) => write('DEBUG', args) : () => {},
    child: (sub) => createLogger(scope ? `${scope}:${sub}` : sub),
  };
}

const log = createLogger();

// ------------------------------------------------------------------------------------------------
// Optional modules (system / screen / winhelper are built separately — degrade gracefully if absent)
// (they prefix their own log lines, e.g. "[screen]", so they get the unscoped logger).
// ------------------------------------------------------------------------------------------------

async function importOptional(spec, exportName) {
  try {
    const mod = await import(spec);
    if (typeof mod[exportName] !== 'function') throw new Error(`${spec} does not export ${exportName}()`);
    return mod[exportName];
  } catch (err) {
    log.warn(`${spec} unavailable (${err.code === 'ERR_MODULE_NOT_FOUND' ? 'module not found' : err.message}); related features disabled`);
    return null;
  }
}

// ------------------------------------------------------------------------------------------------
// Tailscale detection: if `tailscale serve` already proxies to our port, use its https URL for
// pairing (only when no publicUrl / TERMPOCKET_PUBLIC_URL is configured). Best-effort, 4 s max.
// ------------------------------------------------------------------------------------------------

function execJson(file, args, timeout = 4000) {
  return new Promise((resolve) => {
    execFile(file, args, { timeout, windowsHide: true }, (err, stdout) => {
      if (err) return resolve(null);
      try {
        resolve(JSON.parse(stdout));
      } catch {
        resolve(null);
      }
    });
  });
}

/**
 * `tailscale` on PATH, else the installer's default folder: an agent started by a process that predates
 * the Tailscale install (e.g. the tray's fallback launcher) has a PATH without it.
 */
function tailscaleCandidates(env = process.env) {
  const out = ['tailscale'];
  if (process.platform === 'win32') {
    for (const base of [env.ProgramFiles, env['ProgramFiles(x86)']]) {
      if (base) out.push(path.join(base, 'Tailscale', 'tailscale.exe'));
    }
  } else if (process.platform === 'darwin') {
    // An app started by launchd gets PATH=/usr/bin:/bin:/usr/sbin:/sbin: try Homebrew and the Mac app too.
    out.push('/opt/homebrew/bin/tailscale', '/usr/local/bin/tailscale', '/Applications/Tailscale.app/Contents/MacOS/Tailscale');
  }
  return out;
}

async function detectTailscaleUrl(port) {
  let status = null;
  for (const file of tailscaleCandidates()) {
    if (file !== 'tailscale' && !fs.existsSync(file)) continue;
    status = await execJson(file, ['serve', 'status', '--json']);
    if (status) break;
  }
  if (!status || typeof status !== 'object' || !status.Web) return null;
  for (const [hostPort, cfg] of Object.entries(status.Web)) {
    const handlers = cfg?.Handlers ?? {};
    for (const h of Object.values(handlers)) {
      const proxy = typeof h?.Proxy === 'string' ? h.Proxy : '';
      if (new RegExp(`(127\\.0\\.0\\.1|localhost):${port}/?$`).test(proxy)) {
        const [host, p] = hostPort.split(':');
        return p && p !== '443' ? `https://${host}:${p}` : `https://${host}`;
      }
    }
  }
  return null;
}

/** The https origin of a ws(s):// or http(s):// URL, or null. */
function httpOriginOf(url) {
  try {
    const u = new URL(String(url).replace(/^ws/i, 'http'));
    return u.protocol === 'http:' || u.protocol === 'https:' ? u.origin : null;
  } catch {
    return null;
  }
}

function lanAddresses() {
  const out = [];
  for (const [name, addrs] of Object.entries(os.networkInterfaces())) {
    for (const a of addrs ?? []) {
      if (a.internal || a.family !== 'IPv4') continue;
      out.push({ name, address: a.address, tailscale: /^100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./.test(a.address) });
    }
  }
  return out;
}

/** http://<loopback>:<port> for a bind host (a wildcard bind is reached through 127.0.0.1). */
function loopbackUrl(bindHost, port) {
  let host = !bindHost || bindHost === '0.0.0.0' || bindHost === '::' ? '127.0.0.1' : bindHost;
  if (host.includes(':') && !host.startsWith('[')) host = `[${host}]`;
  return `http://${host}:${port}`;
}

function printBanner(config, port, detectedUrl) {
  const base = config.publicUrl || detectedUrl;
  const linkConfig = base ? { ...config, publicUrl: base } : config;
  const link = pairingLink(linkConfig, port);
  const bindHost = config.host;
  const localUrl = `http://${bindHost === '0.0.0.0' || bindHost === '::' ? '127.0.0.1' : bindHost}:${port}`;

  const lines = [];
  lines.push('');
  lines.push(`TermPocket agent ${VERSION} listening on ${bindHost}:${port}`);
  lines.push(`  Local:        ${localUrl}`);
  if (bindHost === '0.0.0.0' || bindHost === '::') {
    for (const a of lanAddresses()) lines.push(`  ${a.tailscale ? 'Tailscale:' : 'LAN:      '}    http://${a.address}:${port}   (${a.name})`);
  }
  if (base) lines.push(`  Public:       ${base}`);
  lines.push(`  Pairing page: ${localUrl}/pair   (open on this PC)`);
  lines.push(`  Config:       ${config.configPath}`);
  lines.push('');
  lines.push('Pairing link (keep it private — it grants full control of this PC):');
  lines.push(`  ${link}`);
  if (!base) {
    lines.push('');
    lines.push('Tip: run scripts\\setup-tailscale.ps1 to expose the agent as https://<pc>.<tailnet>.ts.net,');
    lines.push('     then restart the agent (or set "publicUrl" in config.json) so the QR code uses it.');
  }
  console.log(lines.join('\n'));
  qrcode.generate(link, { small: true }, (qr) => console.log(qr));
}

// ------------------------------------------------------------------------------------------------
// Main
// ------------------------------------------------------------------------------------------------

async function main() {
  let config;
  try {
    config = loadConfig();
  } catch (err) {
    log.error(`cannot load config: ${err.message}`);
    emitFatal(`cannot load config: ${err.message}`, { code: 'ECONFIG' });
    exitAfterFlush(1);
    return;
  }

  if (config.migratedFrom) log.info(`settings copied from the old folder ${config.migratedFrom} (VS Control → TermPocket); the pairing token is unchanged`);
  logRing.addSecret(config.token);
  const startedAt = Date.now();
  const registry = createPhoneRegistry();
  const [createWinHelper, createSystemHandlers, createScreenHandlers] = await Promise.all([
    importOptional('./winhelper.js', 'createWinHelper'),
    importOptional('./system.js', 'createSystemHandlers'),
    importOptional('./screen.js', 'createScreenHandlers'),
  ]);

  const disposables = [];
  const tryCreate = (name, factory, args) => {
    if (!factory) return null;
    try {
      return factory(args);
    } catch (err) {
      log.error(`${name} failed to initialise: ${err.message}`);
      return null;
    }
  };
  // Demo mode: a stand-in helper that streams the bundled demo desktop (never the real screen).
  const demo = isDemo();
  if (demo) log.warn(`DEMO MODE (TERMPOCKET_DEMO=1): this PC is shown as "${DEMO_IDENTITY.hostname}", the screen as the bundled demo desktop; input and power actions are dry-run`);
  // The windows helper is created on its first call (lazyWinHelper), so an engine whose host runs the helper
  // part (the door, M6b) never creates it.
  /** The `helper` part (winhelper, sys.* proc.* power clip.* screen.* input.*) runs in the host's door. */
  let helperDelegated = false;
  const helper = demo ? tryCreate('demo helper', createDemoHelper, {}) : createWinHelper ? lazyWinHelper() : null;
  function lazyWinHelper() {
    let real = null;
    let failed = null;
    const get = () => {
      if (real) return real;
      if (failed) throw failed;
      try {
        real = createWinHelper({ log });
      } catch (err) {
        failed = err;
        log.error(`winhelper failed to initialise: ${err.message}`);
        throw err;
      }
      return real;
    };
    return {
      call: (op, args, opts) => (helperDelegated ? Promise.reject(new Error('the windows helper runs in the desktop app')) : get().call(op, args, opts)),
      get pid() {
        return real?.pid ?? null;
      },
      get running() {
        return !!real?.running;
      },
      status: () => (real ? real.status() : { running: false, pid: null, restarts: 0, lastError: failed ? failed.message : null }),
      dispose: async () => real?.dispose?.(),
    };
  }
  // The extension's terminal snapshot borrows the clipboard: it asks first (clipboard.info) whether the
  // clipboard holds only text. Only the format names are handed out, never the text. (The hub is created
  // below, after the services forwarder; this runs once it exists.) While the door runs the helper it
  // answers `door.clipFormats` with the same data (and its own `restorable`).
  const wireClipboard = (hub) => {
    if (!helper && !svc) return;
    hub.setClipboardFormats(async () => {
      if (svc) await helperDecided;
      if (helperDelegated) {
        const r = await svc.callDoor('door.clipFormats', {}, null);
        return {
          formats: Array.isArray(r && r.formats) ? r.formats : [],
          ...(typeof r?.restorable === 'boolean' ? { restorable: r.restorable } : {}),
        };
      }
      if (!helper) throw new Error('clipboard not available');
      const r = await helper.call('clipGet', {}, { timeoutMs: 3000 });
      return { formats: Array.isArray(r && r.formats) ? r.formats : [] };
    });
  };
  const system = helper ? tryCreate('system', createSystemHandlers, { config, log, helper }) : null;
  const screen = helper ? tryCreate('screen', createScreenHandlers, { config, log, helper }) : null;
  /** Settles once this engine knows who runs the helper (applyDelegation's first call). */
  let settleHelper = () => {};
  const helperDecided = new Promise((resolve) => (settleHelper = resolve));

  // Managed mode: the desktop host's services (workspace / fs / git / state / buffer / sync / pty), reached
  // over its services pipe once the host writes the endpoint to our stdin (PROTOCOL.md §10.12).
  // Upload/Get (PROTOCOL.md §10.15): the engine is only the HTTPS transport of the services to the relay's
  // /sync/v1 API, with this PC's relay sync credential (<configDir>/sync.json). `svc` is read only from callbacks
  // that run after it exists (createSyncNet calls nothing during construction).
  //
  // The door (desktop app M6, PROTOCOL.md §10.19): when the host's `ready` offers `relay` and config.json's
  // `nodeFallback` does not keep it here, the host runs the relay client and the Upload/Get transport; this
  // engine then never starts relayClient or syncNet (it never touches relay.json's connection or sync.json) and
  // forwards relay.* / syncnet.* to the host. The delegation is settled at the first `ready` (applyDelegation).
  // The same for `helper` (M6b): the door then runs the windows helper and answers sys.* proc.* power clip.*
  // screen.* input.* (createDoorHelperPart); this engine never creates its own winhelper.
  const nodeFallback = Array.isArray(config.nodeFallback) ? config.nodeFallback.filter((x) => typeof x === 'string') : [];
  if (nodeFallback.length) log.info(`nodeFallback: this engine keeps ${nodeFallback.join(', ')} (config.json)`);
  /** The relay transport when this engine runs it (not delegated), created by startNodeSync(). */
  let syncNet = null;
  function startNodeSync() {
    if (!MANAGED || syncNet) return;
    syncNet = createSyncNet({
      configDir: config.configDir ?? null,
      machineId: config.machineId ?? null,
      hostname: demo ? DEMO_IDENTITY.hostname : os.hostname(),
      log: log.child('sync'),
      getRelay: () => (relayConfig && typeof relayConfig.key === 'string' ? { url: relayConfig.url, key: relayConfig.key } : null),
      onState: (s) => svc?.syncState(s),
      onSecret: (s) => logRing.addSecret(s),
    });
    disposables.push(syncNet);
    svc?.setSyncNet(syncNet);
  }
  /** The relay part (relay client, sync transport, relay.* / syncnet.*) runs in the host's door. */
  let relayDelegated = false;
  let relayDecided = false;
  let listening = false;
  const svc = MANAGED
    ? createSvcForwarder({
        log: log.child('svc'),
        registry,
        hostname: os.hostname(),
        machineId: config.machineId,
        version: VERSION,
        delegable: DOOR_PARTS,
        fallback: nodeFallback,
        onDelegate: (parts) => applyDelegation(parts),
        doorTap: {
          relay: (m) => onDoorRelay(m),
          log: (m) => logRing.pushEntry(m),
        },
      })
    : null;

  // Terminals (PROTOCOL.md §4.1, §10.17): forwarded to the services, which keep them in the app's terminal
  // host; the facade keeps the list for pty.list and the VS Code mirror plumbing. Without the app (svc null)
  // pty.list is [] and every other pty.* says "terminals need the TermPocket app".
  let hub = null;
  const pty = createPtyFacade({
    svc,
    registry,
    log: log.child('pty'),
    windowName: (windowId) => hub?.windows().find((w) => w.windowId === windowId)?.name ?? '',
  });
  hub = createVscodeHub({
    log: log.child('vscode'),
    registry,
    pty,
    version: VERSION,
    ...(TEST_KNOBS?.vscCallTimeoutMs ? { callTimeoutMs: TEST_KNOBS.vscCallTimeoutMs } : {}),
  });
  wireClipboard(hub);

  // ---- Devices, pairing and the relay (PROTOCOL.md §10.13–10.14) -------------------------------------
  // publicUrl as the user set it (config.json / TERMPOCKET_PUBLIC_URL), before any runtime change.
  const userPublicUrl = config.publicUrl || null;
  /** relay.json in use ({url, key, mayDefault, app}), or null. */
  let relayConfig = null;
  let relayClient = null;
  /** What the relay said about itself (hello/state): version, multi (1.1+), isDefault. */
  let relayInfo = { version: null, multi: null, isDefault: null };
  /** Bumped on every relay (re)start: a disposed client's late state reports are ignored. */
  let relayGen = 0;
  let tailscaleUrl = null;
  let boundPort = config.port;
  /** Assigned right below; the hooks that use it only run once it exists. */
  let server = null;

  const relayOrigin = () => (relayConfig ? httpOriginOf(relayConfig.url) : null);
  /** Origins this PC can be reached on (auth result, pairing result): relay, Tailscale, the user's publicUrl. */
  function routes() {
    const out = [];
    const seen = new Set();
    const add = (kind, url) => {
      const origin = url ? httpOriginOf(url) : null;
      if (!origin || seen.has(origin)) return;
      seen.add(origin);
      out.push({ kind, url: origin });
    };
    add('relay', relayOrigin());
    add('tailscale', tailscaleUrl);
    add('manual', userPublicUrl);
    return out;
  }
  /**
   * Base of the pairing QR link: the relay only when it is 1.1+ (it serves the PWA that understands #pair=;
   * a 1.0 relay serves an old one), else Tailscale, else the user's publicUrl.
   */
  function linkBase() {
    if (relayConfig && relayInfo.multi === true) return relayOrigin();
    return tailscaleUrl || userPublicUrl || null;
  }
  /** http://<LAN address>:<port> when the agent listens on every interface (else the LAN cannot reach it). */
  function lanUrls() {
    if (config.host !== '0.0.0.0' && config.host !== '::') return [];
    return lanAddresses()
      .filter((a) => !a.tailscale)
      .map((a) => `http://${a.address}:${boundPort}`);
  }
  /** The self-test and the banner use one public base: the user's, else the relay, else Tailscale. */
  function recomputePublicUrl() {
    config.publicUrl = userPublicUrl || relayOrigin() || tailscaleUrl || undefined;
  }

  const devices = createDeviceStore({
    file: config.configDir ? path.join(config.configDir, 'devices.json') : null,
    log: log.child('devices'),
    ...(TEST ? { now: testNow } : {}),
  });
  const pairing = createPairing({
    devices,
    log: log.child('pairing'),
    hostname: demo ? DEMO_IDENTITY.hostname : os.hostname(),
    machineId: config.machineId ?? null,
    routes,
    linkBase,
    relayOld: () => !!relayConfig && relayInfo.multi === false,
    lanUrls,
    onLine: emit,
    onLocalEvent: (ev, p) => server?.notifyLocal(ev, p),
    setPairTags: (tags) => {
      svc?.setPairTags(tags); // sent to the door only while it runs the relay
      relayClient?.setPairTags(tags);
    },
    onSecret: (secret) => logRing.addSecret(secret),
    ...(TEST ? { now: testNow } : {}),
    ...(TEST_KNOBS?.pairApprovalMs ? { approvalMs: TEST_KNOBS.pairApprovalMs } : {}),
  });

  function startRelay(cfg) {
    stopRelay();
    const gen = ++relayGen;
    relayConfig = cfg;
    relayInfo = { version: null, multi: null, isDefault: null };
    logRing.addSecret(cfg.key);
    let settle = () => {};
    const firstState = new Promise((resolve) => (settle = resolve));
    /**
     * Upload/Get: register (or check) this PC's sync device when this relay client first connects, and again on
     * a reconnect while the sync server is not `ok` (the relay was down, restarted or updated to 1.2).
     */
    let syncEnsured = false;
    let relayWasUp = false;
    const onState = (state, detail, info) => {
      if (gen !== relayGen) return;
      if (syncNet) {
        // The relay pushes {t:"sync"} on the control socket: while it is up, the services need not poll.
        const up = state === 'connected';
        syncNet.setPush(up);
        if (up && !relayWasUp && (!syncEnsured || syncNet.state().state !== 'ok')) {
          syncEnsured = true;
          syncNet.ensure().catch((err) => log.child('sync').warn(`sync: setup failed: ${err.message}`));
        }
        relayWasUp = up;
      }
      const i = info && typeof info === 'object' ? info : {};
      relayInfo = {
        version: typeof i.version === 'string' && i.version ? i.version : null,
        multi: typeof i.multi === 'boolean' ? i.multi : null,
        isDefault: typeof i.isDefault === 'boolean' ? i.isDefault : null,
      };
      emit({
        t: 'relay',
        state,
        ...(detail ? { detail } : {}),
        url: typeof i.url === 'string' && i.url ? i.url : relayOrigin(),
        ...(relayInfo.version ? { version: relayInfo.version } : {}),
        ...(relayInfo.multi !== null ? { multi: relayInfo.multi } : {}),
        ...(relayInfo.isDefault !== null ? { isDefault: relayInfo.isDefault } : {}),
        ...(cfg.app ? { app: true } : {}),
      });
      if (state === 'connected' || state === 'error') settle({ state, detail: detail ?? null });
    };
    // A relay 1.2 says another PC uploaded (or its hello carries the sync head): the services fetch. A new
    // epoch (the relay's sync data was reset or replaced, or a relay just updated to 1.2 on which this PC has
    // no sync device yet) is checked here first (ensure() probes, or registers), so sync.net carries it too.
    const onSync = (m) => {
      if (gen !== relayGen) return;
      if (syncNet && typeof m.epoch === 'string' && m.epoch !== syncNet.state().epoch) {
        syncNet.ensure().catch(() => {});
      }
      svc?.pushSync(m);
    };
    const client = startRelayClient({ relay: cfg, port: boundPort, log: log.child('relay'), machineId: config.machineId ?? null, onState, onSync });
    relayClient = client;
    monitor.relayConfigured = true;
    monitor.relay = () => client.status();
    recomputePublicUrl();
    pairing.republish(); // the live codes' tags to the new client
    return firstState;
  }

  /** Stop the relay client (quietly: relay.set and shutdown say what happens next). */
  function stopRelay() {
    relayGen += 1;
    const client = relayClient;
    relayClient = null;
    relayConfig = null;
    relayInfo = { version: null, multi: null, isDefault: null };
    syncNet?.setPush(false);
    if (client) {
      try {
        client.dispose();
      } catch (err) {
        log.warn(`relay client dispose failed: ${err.message}`);
      }
    }
    monitor.relayConfigured = false;
    monitor.relay = null;
    recomputePublicUrl();
  }

  /** relay.set: start with the new relay.json, or stop (null). Resolves with the first connected/error state. */
  function restartRelay(cfg) {
    if (!cfg) {
      stopRelay();
      emit({ t: 'relay', state: 'off' });
      return Promise.resolve({ state: 'off', detail: null });
    }
    return startRelay(cfg);
  }

  const relayAdmin = createRelayAdmin({
    configDir: config.configDir ?? null,
    devices,
    getRelay: () => relayConfig,
    restart: restartRelay,
    makeDefault: () => (relayClient ? relayClient.makeDefault() : false),
    invalidateHosts: () => server?.invalidateHosts(),
    onChanged: () => server?.notifyLocal('devices.changed', {}),
    log: log.child('relay'),
    delegated: () => relayDelegated,
    callDoor: (m, p, client) => svc.callDoor(m, p, client),
  });

  // pty.setDefaultShell: `defaultShell` in config.json (the engine owns the file; the services read it).
  const shellSetting = createShellSettingHandlers({ config, log: log.child('pty') });
  // Managed mode: the helper methods go through one set that forwards them to the door while it runs the
  // helper part (M6b), else to system.js / screen.js here (PROTOCOL.md §10.19).
  const helperSets = svc
    ? [createDoorHelperPart({ svc, sets: [system, screen], decided: () => helperDecided, delegated: () => helperDelegated })]
    : [system, screen];
  const handlerSets = [pty, shellSetting, hub, ...helperSets, svc, relayAdmin].filter(Boolean);
  disposables.push(...handlerSets, { dispose: () => stopRelay() }, pairing, devices);

  // Local monitor (/status, /monitor): log tail, windows helper and (once started) the relay bridge.
  const monitor = {
    startedAt,
    log: () => logRing.entries(),
    // While the door runs the helper: its `t:"door"` helper block (null → "windows helper not available").
    helper: svc || (helper && typeof helper.status === 'function')
      ? () => (helperDelegated ? (svc.doorStatus()?.helper ?? null) : (helper?.status?.() ?? null))
      : null,
    relay: null,
    relayConfigured: false,
    secrets: () => logRing.secrets,
  };
  server = createAgentServer({
    config,
    log: log.child('server'),
    handlerSets,
    registry,
    monitor,
    devices,
    pairing,
    // The desktop app's /pair page shows a pairing code; the standalone agent keeps its token QR code.
    pairingMode: MANAGED ? 'code' : 'legacy',
    routes,
    // syncnet.* (managed mode): this engine's syncNet, or forwarded to the door while it runs the relay.
    syncNet: MANAGED ? () => syncNet : null,
    syncNetForward: MANAGED ? syncNetForward : null,
    onDeviceConnected: (d) => emit({ t: 'device.connected', id: d.id, name: d.name, ...(d.kind ? { kind: d.kind } : {}), via: d.via, at: TEST ? testNow() : Date.now() }),
    // Test knobs (--test only; m67-spec §11.6).
    ...(TEST ? { now: testNow } : {}),
    ...(TEST_KNOBS?.authTimeoutMs ? { authTimeoutMs: TEST_KNOBS.authTimeoutMs } : {}),
    ...(TEST_KNOBS?.rateLimit ? { rateLimit: TEST_KNOBS.rateLimit } : {}),
    ...(TEST_KNOBS?.webRoot ? { webRoot: TEST_KNOBS.webRoot } : {}),
  });
  svc?.setOnChange(() => registry.broadcast('features.changed', { features: server.features() }));

  let shuttingDown = false;
  async function shutdown(reason, code = 0) {
    if (shuttingDown) return;
    shuttingDown = true;
    log.info(`shutting down (${reason})`);
    const force = setTimeout(() => {
      log.warn('shutdown timed out; exiting');
      process.exit(code || 1);
    }, 5000);
    force.unref();
    try {
      await server.close();
    } catch (err) {
      log.warn(`server close failed: ${err.message}`);
    }
    for (const d of disposables) {
      try {
        await d.dispose?.();
      } catch (err) {
        log.warn(`dispose failed: ${err.message}`);
      }
    }
    try {
      await helper?.dispose?.();
    } catch (err) {
      log.warn(`helper dispose failed: ${err.message}`);
    }
    clearTimeout(force);
    if (MANAGED) exitAfterFlush(code);
    else process.exit(code);
  }

  /**
   * A control line on stdin (managed mode). `{"t":"svc","pipe":"…","secret":"…"}`: the host's services
   * endpoint; the secret is kept in memory only (and redacted from every log line).
   * `{"t":"pair.decide","req":"r_…","allow":true|false}`: the user's answer in the host's dialog (an unknown or
   * already decided request is ignored). Anything else is ignored.
   */
  function onControlLine(line) {
    let m = null;
    try {
      m = JSON.parse(line);
    } catch {
      return;
    }
    if (m && m.t === 'pair.decide') {
      if (typeof m.req === 'string' && /^r_[A-Za-z0-9_-]{8,40}$/.test(m.req) && typeof m.allow === 'boolean') pairing.decide(m.req, m.allow, 'host');
      return;
    }
    // --test only: move the injectable clock forward, then expire what that ends (codes, waiting requests).
    if (m && m.t === 'test.clock') {
      if (!TEST) return;
      if (!Number.isSafeInteger(m.advanceMs) || m.advanceMs < 0 || m.advanceMs > 366 * 24 * 3_600_000) return;
      testClockOffset += m.advanceMs;
      log.info(`test.clock: +${m.advanceMs} ms`);
      pairing.tick();
      return;
    }
    if (!m || m.t !== 'svc' || !svc) return;
    if (typeof m.pipe !== 'string' || !m.pipe || m.pipe.length > 300) return;
    if (typeof m.secret !== 'string' || !/^[A-Za-z0-9_-]{32,128}$/.test(m.secret)) return;
    logRing.addSecret(m.secret);
    svc.start({ pipe: m.pipe, secret: m.secret });
  }

  for (const sig of ['SIGINT', 'SIGTERM', 'SIGBREAK', 'SIGHUP']) {
    try {
      process.on(sig, () => shutdown(sig));
    } catch {
      /* signal not supported on this platform */
    }
  }
  process.on('uncaughtException', (err) => {
    log.error('uncaught exception:', err);
    emitFatal(`uncaught exception: ${err && err.message ? err.message : err}`);
    shutdown('uncaught exception', 1);
  });
  if (MANAGED) {
    // The app holds our stdin open; EOF (or a broken pipe) means it went away: stop, terminals keep running.
    process.stdin.on('end', () => shutdown('stdin closed'));
    process.stdin.on('error', () => shutdown('stdin error'));
    // Control lines from the app (one JSON object per line): the services endpoint, pairing answers.
    let pendingInput = '';
    process.stdin.setEncoding('utf8');
    process.stdin.on('data', (chunk) => {
      pendingInput += chunk;
      let nl;
      while ((nl = pendingInput.indexOf('\n')) !== -1) {
        const line = pendingInput.slice(0, nl).replace(/\r$/, '');
        pendingInput = pendingInput.slice(nl + 1);
        onControlLine(line);
      }
      // Never buffer without bound: keep the tail (a valid control line is far shorter).
      if (pendingInput.length > STDIN_MAX_BUFFER) pendingInput = pendingInput.slice(-STDIN_MAX_BUFFER);
    });
    process.stdin.resume();
    // Same for stdout: once the app stops reading, writing there fails with EPIPE.
    process.stdout.on('error', () => shutdown('stdout closed'));
  }
  process.on('unhandledRejection', (err) => {
    log.error('unhandled rejection:', err instanceof Error ? err : String(err));
  });

  // ---- the relay: here or in the host's door (M6, PROTOCOL.md §10.19) ----------------------------------

  /** Settles once this engine knows who runs the relay (and has started it when it is this engine). */
  let relayDecision = null;
  async function decideRelay() {
    if (svc) {
      // The services endpoint comes on stdin right after start; then the first `ready` settles it.
      if (!svc.isStarted()) await waitUntil(() => svc.isStarted(), SVC_START_GRACE_MS);
      if (svc.isStarted()) await svc.whenDecided(DOOR_DECIDE_MS);
      svc.lockDelegate([]); // no host answered in time: this engine keeps everything (no-op once decided)
    }
    if (!relayDelegated) startOwnRelay();
  }

  /** syncnet.* (server.js): the door's forwarder while it runs the relay, else null (this engine answers). */
  async function syncNetForward() {
    if (!relayDecided && relayDecision) await relayDecision.catch(() => {});
    if (!relayDelegated || !svc) return null;
    return (m, p, client) => svc.callDoor(m, p, client);
  }

  /** The delegated door parts, at the first `ready` and when a later host no longer offers one. */
  function applyDelegation(parts) {
    applyHelperDelegation(Array.isArray(parts) && parts.includes('helper'));
    const want = Array.isArray(parts) && parts.includes('relay');
    const first = !relayDecided;
    relayDecided = true;
    if (want) {
      if (!first) return; // a delegation is only ever settled once: it can shrink, never grow
      relayDelegated = true;
      log.info('relay: run by the desktop app (this engine forwards relay.* and syncnet.*)');
      monitor.relay = () => svc.doorStatus()?.relay ?? null;
      monitor.relayConfigured = () => !!relayConfig || !!svc.doorStatus()?.relay?.configured;
      return;
    }
    if (!relayDelegated) return; // the first decision without the door: decideRelay() starts the relay here
    // The host stopped offering the relay (an older app restarted the services): take it over.
    relayDelegated = false;
    relayConfig = null;
    relayInfo = { version: null, multi: null, isDefault: null };
    monitor.relay = null;
    monitor.relayConfigured = false;
    server?.invalidateHosts();
    recomputePublicUrl();
    if (listening) startOwnRelay();
  }

  /**
   * The `helper` part: settled once at the first decision (then helper calls stop waiting), and only ever
   * taken back (a later host no longer offers it: this engine's lazy winhelper serves the next call).
   */
  let helperSettled = false;
  function applyHelperDelegation(want) {
    const first = !helperSettled;
    helperSettled = true;
    if (first) {
      helperDelegated = want;
      if (want) log.info('helper: run by the desktop app (this engine forwards sys.*, proc.*, power, clip.*, screen.*, input.*)');
      settleHelper();
      return;
    }
    if (!want && helperDelegated) {
      helperDelegated = false;
      log.warn('helper: the desktop app no longer runs it; this engine takes it over');
    }
  }

  /** `{"t":"relay",…}` from the door (the managed line it emitted itself): routes, link base, Host policy. */
  function onDoorRelay(m) {
    if (!relayDelegated) return;
    const before = relayOrigin();
    const url = typeof m.url === 'string' && m.url ? m.url : null;
    relayConfig = m.state === 'off' || !url ? null : { url, app: m.app === true };
    relayInfo = {
      version: typeof m.version === 'string' && m.version ? m.version.slice(0, 32) : null,
      multi: typeof m.multi === 'boolean' ? m.multi : null,
      isDefault: typeof m.isDefault === 'boolean' ? m.isDefault : null,
    };
    if (relayOrigin() !== before) {
      server?.invalidateHosts();
      recomputePublicUrl();
    }
  }

  /** The engine's own relay client and Upload/Get transport (M5 behaviour; never while the door runs them). */
  let ownRelayStarted = false;
  function startOwnRelay() {
    if (ownRelayStarted || relayDelegated) return;
    ownRelayStarted = true;
    startNodeSync();
    // Public relay (relay.json in the config dir): outbound bridge so the PC is reachable without
    // opening ports. Its https URL becomes the public base unless publicUrl is set explicitly. relay.set
    // (relayAdmin.js) restarts or stops it later.
    let relay = null;
    try {
      relay = config.configDir ? loadRelayConfig(config.configDir) : null;
    } catch (err) {
      log.error(`relay disabled: ${err.message}`);
      // relay.json exists but is unusable: show it on the monitor (never the key).
      monitor.relayConfigured = true;
      monitor.relay = () => ({ configured: true, url: null, connected: false, since: null, sessions: 0, lastError: `relay disabled: ${err.message}`, reconnects: 0 });
      emit({ t: 'relay', state: 'error', detail: `relay disabled: ${err.message}` });
    }
    if (!relay && !monitor.relayConfigured) emit({ t: 'relay', state: 'off' });
    if (relay) startRelay(relay);
    // Upload/Get on a computer without relay.json (enrolled by a paired PC): check its sync device now. With a
    // relay, the relay client's first connection does it (startRelay).
    else if (syncNet) syncNet.ensure().catch((err) => log.child('sync').warn(`sync: setup failed: ${err.message}`));
  }

  let bound;
  try {
    bound = await server.listen(config.port, config.host);
  } catch (err) {
    if (err.code === 'EADDRINUSE') {
      log.error(`port ${config.port} on ${config.host} is already in use — is another agent running? (set TERMPOCKET_PORT to use another port)`);
      emitFatal(`port ${config.port} on ${config.host} is already in use`, { code: 'EADDRINUSE', port: config.port });
    } else {
      log.error(`cannot listen on ${config.host}:${config.port}: ${err.message}`);
      emitFatal(`cannot listen on ${config.host}:${config.port}: ${err.message}`, { code: err.code || 'ELISTEN', port: config.port });
    }
    await shutdown('listen failed', 1);
    return;
  }
  managedReady = true;
  emit({ t: 'ready', machineId: config.machineId ?? null, version: VERSION, port: bound.port, host: config.host });
  emit({ t: 'pair', url: `${loopbackUrl(config.host, bound.port)}/pair` });
  boundPort = bound.port;
  // A damaged devices.json was reset with legacy pairing on (fail-open for old phones): say so once.
  if (devices.warning()) emit({ t: 'devices.warning', detail: devices.warning() });

  listening = true;
  svc?.setEngineInfo({ port: bound.port, host: config.host, pid: process.pid });
  // The relay: here, unless the host's door runs it (M6: decided at the host's first `ready`, ≤ 10 s).
  relayDecision = decideRelay();
  relayDecision.catch((err) => log.error('relay start failed:', err));

  // Managed mode always looks for Tailscale (the app shows it next to the relay and it is a route of the
  // auth result); it only becomes the public base when nothing else is configured, as before.
  tailscaleUrl = config.publicUrl && !MANAGED ? null : await detectTailscaleUrl(bound.port).catch(() => null);
  const detected = config.publicUrl ? null : tailscaleUrl;
  // Runtime only (not persisted): makes the banner QR, the /pair page and the self-test use the https URL.
  recomputePublicUrl();
  if (detected) log.info(`tailscale serve detected: ${detected}`);
  emit(tailscaleUrl ? { t: 'tailscale', state: 'on', url: tailscaleUrl } : { t: 'tailscale', state: 'off' });
  if (MANAGED) log.info(`listening on ${config.host}:${bound.port} (managed; config ${config.configPath})`);
  else printBanner(config, bound.port, detected);
  log.info(`ready (features: ${server.features().join(', ')})`);
}

/** Resolves once `fn()` is true, or after `ms`. */
function waitUntil(fn, ms) {
  return new Promise((resolve) => {
    const t0 = Date.now();
    const tick = () => {
      if (fn() || Date.now() - t0 >= ms) return resolve();
      setTimeout(tick, 25).unref?.();
    };
    tick();
  });
}

main().catch((err) => {
  log.error('fatal:', err);
  emitFatal(err && err.message ? err.message : String(err));
  exitAfterFlush(1);
});
