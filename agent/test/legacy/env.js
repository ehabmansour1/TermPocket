// Environment and config-folder helpers of the v1 terminal host reference (ptyhost.js, ptyhostClient.js),
// copied from the 1.x agent's config.js when the Node engine was removed (m67 WP7 Phase C). The
// same rules as the 1.x agent and the desktop app (apps/desktop/src-tauri/src/paths.rs): TERMPOCKET_HOME wins,
// every TERMPOCKET_* variable still accepts its pre-rename VSCONTROL_* name. Pure: importing it changes nothing
// (legacyEnv.js is the side-effect module the host process imports first).

import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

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
 * Directory holding config.json. TERMPOCKET_HOME wins on every OS and is used as given (only resolved).
 * Otherwise %APPDATA%\TermPocket; on macOS without APPDATA, ~/Library/Application Support/TermPocket unless
 * the folder used before (~/AppData/Roaming/TermPocket) already holds a config.json.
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
