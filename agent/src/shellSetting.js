// The shell of new terminals: `pty.setDefaultShell {shell}` (PROTOCOL.md §10.17) writes `defaultShell` into
// config.json. The engine owns that file (config.js writes it, atomically); the app's services read
// `defaultShell` again for every `pty.create`, so the next new terminal uses it without a restart.
//
// Only the user's explicit choice calls this ("Set Default Shell…" in the desktop terminal panel, "Make
// default" in the phone's New terminal sheet). Nothing changes `defaultShell` on its own: an installed Git
// Bash does not replace the factory `powershell.exe`.

import fs from 'node:fs';
import { DEFAULTS, writeJsonAtomic } from './config.js';

/** A shell path longer than this is refused. */
export const SHELL_MAX_CHARS = 1024;

function codedError(message, code) {
  const err = new Error(message);
  err.code = code;
  return err;
}

/**
 * The `shell` parameter as stored: a trimmed path or program name (`null` / '' = the factory default,
 * `powershell.exe`), or null when it is not acceptable (not a string, too long, control characters).
 */
export function cleanShell(v) {
  if (v === null || v === undefined) return DEFAULTS.defaultShell;
  if (typeof v !== 'string') return null;
  // One pair of surrounding quotes is dropped (Explorer's "Copy as path" adds them): the terminal host takes
  // the program as a file name, never as a quoted command line.
  const t = v.trim().replace(/^"([^"]*)"$/, '$1').trim();
  if (!t) return DEFAULTS.defaultShell;
  if (t.length > SHELL_MAX_CHARS || /[\u0000-\u001f\u007f]/.test(t)) return null;
  return t;
}

/** Sets `defaultShell` in the config file `file`, keeping every other key (and their order) as it is. */
export function writeDefaultShell(file, shell) {
  let text = fs.readFileSync(file, 'utf8');
  if (text.charCodeAt(0) === 0xfeff) text = text.slice(1);
  let stored;
  try {
    stored = JSON.parse(text);
  } catch (err) {
    throw codedError(`config file ${file} is not valid JSON: ${err.message}`, 'E_IO');
  }
  if (!stored || typeof stored !== 'object' || Array.isArray(stored)) throw codedError(`config file ${file} must contain a JSON object`, 'E_IO');
  if (stored.defaultShell === shell) return;
  stored.defaultShell = shell;
  writeJsonAtomic(file, stored);
}

/**
 * @param {object} opts
 * @param {object} opts.config  the loaded config (its non-enumerable `configPath` names the file)
 * @param {object} [opts.log]
 */
export function createShellSettingHandlers({ config, log = null } = {}) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  return {
    methods: {
      /** `{shell}` → `{defaultShell}`; `{shell: null}` goes back to the factory default. */
      async 'pty.setDefaultShell'(p = {}) {
        const shell = cleanShell(p?.shell);
        if (shell === null) throw codedError('missing or invalid parameter: shell', 'E_BADPARAM');
        const file = config && typeof config.configPath === 'string' ? config.configPath : null;
        if (!file) throw codedError('this engine has no config file to write', 'E_UNSUPPORTED');
        writeDefaultShell(file, shell);
        config.defaultShell = shell;
        logger.info(`default shell for new terminals: ${shell}`);
        return { defaultShell: shell };
      },
    },
    dispose() {},
  };
}
