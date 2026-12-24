// Config loading / creation (PROTOCOL.md §1).
//
// The config lives in %APPDATA%\TermPocket\config.json (override the directory with TERMPOCKET_HOME; the
// TermPocket desktop app always sets it for its engine). Without TERMPOCKET_HOME on macOS the default is
// ~/Library/Application Support/TermPocket (the desktop app's folder), unless an older run already created
// ~/AppData/Roaming/TermPocket/config.json. It is created on first run with a fresh random token and a
// machineId (PROTOCOL.md §10), and pretty-printed. Missing keys in an existing
// file are filled with defaults (and the file is rewritten) but user values are never discarded.
// Env overrides (TERMPOCKET_PORT, TERMPOCKET_HOST, TERMPOCKET_PUBLIC_URL) apply at runtime only and are
// never written back to disk.
//
// Terminal keys (M5): `defaultShell` is read by the desktop app's services (tp-services) for new terminals
// (the engine itself has no terminals since M5). `scrollbackBytes` (still validated) and `ptyHost` (left as
// written) are still accepted, so older files stay valid, but they have no effect since M5: the terminal host
// (termpocket-ptyd) sizes its own history, and it always runs outside the engine. The other
// terminal keys (`terminalShellIntegration`, `terminalCwdProbe`, `terminalHistoryOnDisk`) are read only by
// the services; this file leaves them as the user wrote them.
//
// `nodeFallback` (desktop app M6 only, PROTOCOL.md §10.19): an array of door parts ("relay", "helper") that
// the engine keeps running itself instead of delegating them to the desktop host's door. Read by index.js,
// never written; ignored from M7 on (the host has no Node engine any more). Example:
//   "nodeFallback": ["relay"]   → this engine runs the relay client and the Upload/Get transport again.
//
// TermPocket used to be called "VS Control". For existing installs:
//   * every TERMPOCKET_* variable still accepts its old VSCONTROL_* name (envValue / applyLegacyEnv);
//   * the settings in the old folder %APPDATA%\VSControl are copied into %APPDATA%\TermPocket once, on the
//     first start without TERMPOCKET_HOME (config.json with the pairing token, relay.json, ...), so paired
//     phones and the relay keep working (migrateLegacyConfigDir). The old folder is left in place.

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import crypto from 'node:crypto';

export const DEFAULTS = Object.freeze({
  port: 8765,
  host: '127.0.0.1',
  defaultShell: 'powershell.exe',
  /** No effect since M5 (the terminal host keeps its own history); read and kept valid only. */
  scrollbackBytes: 262144,
  screen: Object.freeze({ fps: 2, quality: 50, maxWidth: 1280 }),
});

/** Folder name under %APPDATA% before the rename to TermPocket. */
export const LEGACY_DIR_NAME = 'VSControl';
/** Files of the old folder that are NOT copied: ptyhost.json belongs to the old PTY host and its pipe. */
const MIGRATE_SKIP = new Set(['ptyhost.json']);

/** `TERMPOCKET_<name>`, else the pre-rename `VSCONTROL_<name>` (undefined when neither is set). */
export function envValue(env, name) {
  const v = env[`TERMPOCKET_${name}`];
  return v !== undefined ? v : env[`VSCONTROL_${name}`];
}

/**
 * Copy every VSCONTROL_* variable to its TERMPOCKET_* name unless that is set already, so code that reads
 * process.env.TERMPOCKET_* directly also honours the old names. Called once at process start (legacyEnv.js).
 */
export function applyLegacyEnv(env = process.env) {
  for (const key of Object.keys(env)) {
    if (!key.startsWith('VSCONTROL_')) continue;
    const name = `TERMPOCKET_${key.slice('VSCONTROL_'.length)}`;
    if (env[name] === undefined) env[name] = env[key];
  }
  return env;
}

function appDataDir(env) {
  return env.APPDATA || path.join(os.homedir(), 'AppData', 'Roaming');
}

/** The desktop app's config folder on macOS (apps/desktop paths.rs uses the same one). */
export function macConfigDir() {
  return path.join(os.homedir(), 'Library', 'Application Support', 'TermPocket');
}

/**
 * Directory holding config.json (and the autostart launcher / log). TERMPOCKET_HOME wins on every OS and is
 * used as given (only resolved; no Windows-only assumptions). Otherwise %APPDATA%\TermPocket; on macOS
 * without APPDATA, ~/Library/Application Support/TermPocket unless the folder used before
 * (~/AppData/Roaming/TermPocket) already holds a config.json.
 */
export function getConfigDir(env = process.env, platform = process.platform) {
  const home = envValue(env, 'HOME');
  if (home) return path.resolve(home);
  if (platform === 'darwin' && !env.APPDATA) {
    const old = path.join(appDataDir(env), 'TermPocket');
    return fs.existsSync(path.join(old, 'config.json')) ? old : macConfigDir();
  }
  return path.join(appDataDir(env), 'TermPocket');
}

/** The pre-rename config folder (%APPDATA%\VSControl). */
export function getLegacyConfigDir(env = process.env) {
  return path.join(appDataDir(env), LEGACY_DIR_NAME);
}

/**
 * One-time migration from the pre-rename folder: when no TERMPOCKET_HOME / VSCONTROL_HOME is set, the new
 * folder has no config.json yet and %APPDATA%\VSControl\config.json exists, copy the old folder's JSON
 * settings (config.json with the pairing token, relay.json, ...; not ptyhost.json, logs or launchers) into
 * the new folder. Files already in the new folder are kept (the install script may have created it, with its
 * launchers, before the agent first ran). config.json is copied last and through a temp file, so a
 * half-finished copy never counts as migrated. Returns {from, to, files} when it copied, else null.
 */
export function migrateLegacyConfigDir(env = process.env) {
  if (envValue(env, 'HOME')) return null;
  const to = getConfigDir(env);
  const from = getLegacyConfigDir(env);
  if (fs.existsSync(path.join(to, 'config.json')) || !fs.existsSync(path.join(from, 'config.json'))) return null;
  const isConfig = (name) => name.toLowerCase() === 'config.json';
  const files = fs
    .readdirSync(from, { withFileTypes: true })
    .filter((d) => d.isFile() && /\.json$/i.test(d.name) && !MIGRATE_SKIP.has(d.name.toLowerCase()))
    .map((d) => d.name)
    .sort((a, b) => Number(isConfig(a)) - Number(isConfig(b)));
  fs.mkdirSync(to, { recursive: true });
  const copied = [];
  for (const name of files) {
    const dest = path.join(to, name);
    if (fs.existsSync(dest)) continue;
    const tmp = `${dest}.${process.pid}.migrating`;
    fs.copyFileSync(path.join(from, name), tmp);
    fs.renameSync(tmp, dest);
    copied.push(name);
  }
  return copied.length ? { from, to, files: copied } : null;
}

export function getConfigPath(env = process.env) {
  return path.join(getConfigDir(env), 'config.json');
}

/** Crockford base32 alphabet (no I, L, O, U), as used by ULIDs. */
const CROCKFORD = '0123456789ABCDEFGHJKMNPQRSTVWXYZ';
/** The shape generateMachineId produces (case-insensitive, like ULIDs). */
export const MACHINE_ID_RE = /^[0-9A-HJKMNP-TV-Z]{26}$/i;
/** Any id kept from config.json as is (also one set by hand); other values are replaced. */
const MACHINE_ID_OK = /^[0-9A-Za-z_-]{8,64}$/;

/**
 * A ULID-shaped id for this PC (PROTOCOL.md §10): 26 Crockford base32 chars; the first 10 encode the
 * creation time in ms (48 bits), the other 16 are 80 random bits. Created once and kept in config.json.
 */
export function generateMachineId(now = Date.now()) {
  let t = Math.max(0, Math.floor(Number(now) || 0));
  let time = '';
  for (let i = 0; i < 10; i++) {
    time = CROCKFORD[t % 32] + time;
    t = Math.floor(t / 32);
  }
  const bytes = crypto.randomBytes(16);
  let rand = '';
  for (let i = 0; i < 16; i++) rand += CROCKFORD[bytes[i] & 31];
  return time + rand;
}

/** 32 random bytes, base64url (43 chars, no padding). */
export function generateToken() {
  return crypto.randomBytes(32).toString('base64url');
}

function isPlainObject(v) {
  return v !== null && typeof v === 'object' && !Array.isArray(v);
}

function parsePort(value, source) {
  const n = Number(value);
  if (!Number.isInteger(n) || n < 0 || n > 65535) {
    throw new Error(`invalid port ${JSON.stringify(value)} from ${source}`);
  }
  return n;
}

/** Error codes of a rename that an antivirus or indexer holding the target briefly can cause (Windows). */
const RENAME_RETRY_CODES = new Set(['EPERM', 'EBUSY', 'EACCES']);
const RENAME_RETRIES = 3;
const RENAME_RETRY_MS = 100;

/** Blocks the thread for `ms` (a short, rare wait inside a synchronous write). */
function sleepSync(ms) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

/**
 * Writes `obj` as pretty-printed JSON to `file` atomically: a temp file with mode 0600 next to it, then a
 * rename over the target. The rename is retried up to 3 times, 100 ms apart, on EPERM / EBUSY / EACCES
 * (Windows: an antivirus or indexer holding the target briefly). The temp file is removed on failure.
 */
export function writeJsonAtomic(file, obj) {
  const tmp = `${file}.${process.pid}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(obj, null, 2) + '\n', { encoding: 'utf8', mode: 0o600 });
  for (let attempt = 0; ; attempt++) {
    try {
      fs.renameSync(tmp, file);
      return;
    } catch (err) {
      if (attempt < RENAME_RETRIES && RENAME_RETRY_CODES.has(err.code)) {
        sleepSync(RENAME_RETRY_MS);
        continue;
      }
      try {
        fs.rmSync(tmp, { force: true });
      } catch {
        /* best effort */
      }
      throw err;
    }
  }
}

/**
 * Load (creating if needed) the config.
 * @returns {object} config with runtime-only, non-enumerable `configDir` / `configPath` properties.
 */
export function loadConfig({ env = process.env, migrate = true } = {}) {
  const migrated = migrate ? migrateLegacyConfigDir(env) : null;
  const dir = getConfigDir(env);
  const file = path.join(dir, 'config.json');
  fs.mkdirSync(dir, { recursive: true });

  let stored = null;
  if (fs.existsSync(file)) {
    let text = fs.readFileSync(file, 'utf8');
    if (text.charCodeAt(0) === 0xfeff) text = text.slice(1); // tolerate a BOM written by Notepad/PowerShell
    try {
      stored = JSON.parse(text);
    } catch (err) {
      // Never overwrite a file the user may have hand-edited; tell them exactly what is wrong.
      throw new Error(`config file ${file} is not valid JSON: ${err.message}`);
    }
    if (!isPlainObject(stored)) throw new Error(`config file ${file} must contain a JSON object`);
  }

  // Merge defaults under the stored values; remember whether anything had to be filled in.
  const base = stored ? { ...stored } : {};
  let dirty = !stored;
  for (const [key, value] of Object.entries(DEFAULTS)) {
    if (base[key] === undefined) {
      base[key] = isPlainObject(value) ? { ...value } : value;
      dirty = true;
    }
  }
  if (isPlainObject(base.screen)) {
    for (const [key, value] of Object.entries(DEFAULTS.screen)) {
      if (base.screen[key] === undefined) {
        base.screen = { ...base.screen, [key]: value };
        dirty = true;
      }
    }
  } else {
    base.screen = { ...DEFAULTS.screen };
    dirty = true;
  }
  if (typeof base.token !== 'string' || base.token.length < 16) {
    base.token = generateToken();
    dirty = true;
  }
  // A stable id for this PC (the desktop app's machine list, multi-PC routing on the relay).
  if (typeof base.machineId !== 'string' || !MACHINE_ID_OK.test(base.machineId)) {
    base.machineId = generateMachineId();
    dirty = true;
  }

  if (dirty) {
    // Keep a stable, readable key order for freshly created files.
    const ordered = {
      port: base.port,
      host: base.host,
      token: base.token,
      machineId: base.machineId,
      defaultShell: base.defaultShell,
      scrollbackBytes: base.scrollbackBytes,
      screen: base.screen,
      ...base,
    };
    writeJsonAtomic(file, ordered);
  }

  // Runtime view: validate and apply env overrides (not persisted).
  const config = structuredClone(base);
  const envPort = envValue(env, 'PORT');
  config.port = parsePort(envPort ?? config.port, envPort != null ? 'TERMPOCKET_PORT' : 'config.port');
  const envHost = envValue(env, 'HOST');
  if (envHost) config.host = envHost;
  if (typeof config.host !== 'string' || !config.host) config.host = DEFAULTS.host;
  const envPublicUrl = envValue(env, 'PUBLIC_URL');
  if (envPublicUrl) config.publicUrl = envPublicUrl;
  if (typeof config.publicUrl === 'string') {
    config.publicUrl = config.publicUrl.trim().replace(/\/+$/, '') || undefined;
  } else {
    delete config.publicUrl;
  }
  // scrollbackBytes: no effect since M5 (see the header); still validated, so the file stays well-formed.
  const sb = Number(config.scrollbackBytes);
  config.scrollbackBytes = Number.isFinite(sb) && sb >= 1024 ? Math.floor(sb) : DEFAULTS.scrollbackBytes;
  if (typeof config.defaultShell !== 'string' || !config.defaultShell) config.defaultShell = DEFAULTS.defaultShell;

  Object.defineProperty(config, 'configDir', { value: dir, enumerable: false });
  Object.defineProperty(config, 'configPath', { value: file, enumerable: false });
  Object.defineProperty(config, 'migratedFrom', { value: migrated ? migrated.from : null, enumerable: false });
  return config;
}
