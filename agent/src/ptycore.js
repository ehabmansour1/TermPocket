// PTY session core: owns the ConPTY processes, their scrollback rings and session metadata.
//
// Used in two places:
//   * inside the long-lived PTY host process (ptyhost.js) — the normal setup, so terminals survive an
//     agent restart (PROTOCOL §4.1 "Durable sessions");
//   * in-process in the agent (tests, or when the host cannot be started) — same behaviour, but the
//     sessions die with the agent.
//
// The core is transport-agnostic: `handle(op, args)` runs one operation synchronously and returns its
// result (or throws); `subscribe(listener)` delivers events `{ev, sid, ...}`:
//   data {sid, d} · exit {sid, exitCode} · pid {sid, pid} · meta {session} · removed {sid} (pruned)
//   title {sid, titleSet, programTitle} (PROTOCOL §10.17; ptyhost.js passes it only to a client that sent
//   the `titles` op, so the v1 exchange of everyone else stays as it was)

import path from 'node:path';

export const BUFFER_LIMIT_MIN = 1024;
const DEFAULT_COLS = 120;
const DEFAULT_ROWS = 30;
const RELEASE_DELAY_MS = 250;
/** ConPTY reports the shell's pid only once its output pipe is connected (asynchronously). */
const PID_WAIT_MS = 3000;
export const MAX_INPUT_CHARS = 1024 * 1024;
/**
 * Exited sessions stay listed (with their scrollback) until someone removes them — but the host outlives
 * agent restarts, so without a cap exited sessions nobody dismissed would pile up for days. Beyond this
 * many, the oldest exited ones are dropped (event `removed`).
 */
export const MAX_EXITED_DEFAULT = 32;
/** A program title (OSC 0/2) is announced at most once per this long per session (the latest wins). */
export const TITLE_EVENT_GAP_MS = 1000;
/** An unfinished OSC sequence kept between output chunks is at most this long (UTF-16 units). */
const TITLE_CARRY_MAX = 4096;
const TITLE_MAX_UNITS = 200;

export const clampInt = (v, min, max, dflt) => {
  const n = Math.floor(Number(v));
  return Number.isFinite(n) ? Math.min(max, Math.max(min, n)) : dflt;
};

/** Friendly default title for a shell executable. */
export function shellTitle(shell) {
  const base = path.basename(String(shell)).toLowerCase().replace(/\.(exe|cmd|bat)$/, '');
  switch (base) {
    case 'powershell':
      return 'PowerShell';
    case 'pwsh':
      return 'PowerShell 7';
    case 'cmd':
      return 'Command Prompt';
    case 'bash':
      return 'Bash';
    case 'wsl':
      return 'WSL';
    default:
      return path.basename(String(shell)).replace(/\.(exe|cmd|bat)$/i, '') || 'Terminal';
  }
}

export function defaultArgs(shell) {
  const base = path.basename(String(shell)).toLowerCase();
  if (base === 'powershell.exe' || base === 'powershell' || base === 'pwsh.exe' || base === 'pwsh') return ['-NoLogo'];
  return [];
}

/** Scrollback ring: keeps the most recent `limit` UTF-8 bytes of output as a list of chunks. */
export class Scrollback {
  constructor(limit) {
    this.limit = limit;
    this.chunks = [];
    this.bytes = 0;
  }

  push(text) {
    if (!text) return;
    const n = Buffer.byteLength(text, 'utf8');
    this.chunks.push({ text, n });
    this.bytes += n;
    this.trim();
  }

  trim() {
    while (this.bytes > this.limit && this.chunks.length) {
      const first = this.chunks[0];
      const excess = this.bytes - this.limit;
      if (first.n <= excess) {
        this.chunks.shift();
        this.bytes -= first.n;
      } else {
        // Keep only the tail of the first chunk; drop a partial UTF-8 sequence at the cut.
        const buf = Buffer.from(first.text, 'utf8').subarray(excess);
        let text = buf.toString('utf8');
        while (text.charCodeAt(0) === 0xfffd) text = text.slice(1);
        const n = Buffer.byteLength(text, 'utf8');
        this.bytes -= first.n - n;
        if (text) this.chunks[0] = { text, n };
        else this.chunks.shift();
      }
    }
  }

  toString() {
    if (this.chunks.length > 1) {
      // Compact so repeated attaches do not re-join thousands of small chunks.
      const text = this.chunks.map((c) => c.text).join('');
      this.chunks = [{ text, n: this.bytes }];
    }
    return this.chunks.length ? this.chunks[0].text : '';
  }
}

// ---------------------------------------------------------------------------------------------------
// Program titles (OSC 0/2), as crates/ptyd/src/sniff.rs
// ---------------------------------------------------------------------------------------------------

// eslint-disable-next-line no-control-regex
const TITLE_CONTROLS = /[\u0000-\u001f\u007f-\u009f]/g;
const TITLE_BIDI = /[\u200e\u200f\u202a-\u202e\u2066-\u2069\u061c]/g;
const STATUS_GLYPH = /^[\u2800-\u28ff\u25a0-\u25ff\u2722\u2733\u2736\u273b\u273d*>] /;
const EXE_PATH = /^[A-Za-z]:\\.*\.(exe|com|cmd|bat)$/i;

/**
 * A title as shown: C0/C1 controls and DEL removed; BiDi controls removed (U+200D kept); whitespace collapsed
 * and trimmed; one leading status glyph and its space removed (`⠋ `, `✳ `); at most 200 UTF-16 units, never
 * half a surrogate pair. null when nothing is left (a clear).
 */
export function cleanTitle(raw) {
  let t = String(raw ?? '')
    .replace(TITLE_CONTROLS, '')
    .replace(TITLE_BIDI, '')
    .replace(/\s+/g, ' ')
    .trim();
  t = t.replace(STATUS_GLYPH, '');
  if (t.length > TITLE_MAX_UNITS) {
    let end = TITLE_MAX_UNITS;
    const last = t.charCodeAt(end - 1);
    if (last >= 0xd800 && last <= 0xdbff) end -= 1;
    t = t.slice(0, end).trimEnd();
  }
  return t || null;
}

/** A title the shell or ConPTY sets (a drive path to an executable, or the shell's own name): no program title. */
export function isShellTitle(title, shell) {
  const at = title.indexOf(': ');
  if (at >= 0 && !/[\\/:]/.test(title.slice(0, at)) && EXE_PATH.test(title.slice(at + 2))) return true;
  if (EXE_PATH.test(title)) return true;
  const base = (s) =>
    String(s)
      .split(/[\\/]/)
      .pop()
      .toLowerCase()
      .replace(/\.exe$/, '');
  return !!shell && base(title) === base(shell);
}

/**
 * Finds OSC 0/2 titles (`ESC ] 0|2 ; … BEL|ESC \`) in output chunks; an unfinished sequence is carried to the
 * next chunk (at most 4 KiB, else dropped). `feed(text)` returns the last title in it: a string, null (an
 * empty title: a clear) or undefined (none).
 */
export function createTitleScanner() {
  let carry = '';
  return {
    feed(text) {
      let s = carry + String(text);
      carry = '';
      let found;
      let i = 0;
      for (;;) {
        const start = s.indexOf('\x1b]', i);
        if (start < 0) break;
        // An OSC string ends at BEL or at the ESC of its ST (as vte does).
        let end = -1;
        for (let j = start + 2; j < s.length; j++) {
          const c = s.charCodeAt(j);
          if (c === 0x07 || c === 0x1b) {
            end = j;
            break;
          }
        }
        if (end < 0) {
          const rest = s.slice(start);
          if (rest.length <= TITLE_CARRY_MAX) carry = rest;
          break;
        }
        const body = s.slice(start + 2, end);
        const m = /^([02]);([^]*)$/.exec(body);
        if (m) found = cleanTitle(m[2]);
        i = end;
      }
      // A chunk that ends in ESC may be cut inside `ESC ]`.
      if (!carry && s.endsWith('\x1b')) carry = '\x1b';
      return found;
    },
  };
}

/** Largest numeric part of session ids like "p12" (0 when none). */
export function maxSessionNumber(ids) {
  let max = 0;
  for (const id of ids) {
    const m = /^p(\d+)$/.exec(String(id));
    if (m) max = Math.max(max, Number(m[1]));
  }
  return max;
}

/**
 * @param {object} opts
 * @param {Function} opts.spawn            pty spawn implementation (@lydell/node-pty `spawn` or a fake)
 * @param {number} [opts.scrollbackBytes]
 * @param {object} [opts.log]
 * @param {number} [opts.firstId]          first session number (default 1)
 * @param {number} [opts.maxExited]        exited sessions kept before the oldest are pruned
 */
export function createPtyCore({ spawn, scrollbackBytes = 262144, log, firstId = 1, maxExited = MAX_EXITED_DEFAULT }) {
  const logger = log ?? { info() {}, warn() {}, error() {}, debug() {} };
  const limit = Math.max(BUFFER_LIMIT_MIN, Number(scrollbackBytes) || 262144);
  /** @type {Map<string, object>} */
  const sessions = new Map();
  const listeners = new Set();
  let nextId = Math.max(1, Math.floor(Number(firstId)) || 1);
  let disposed = false;

  const emit = (evt) => {
    for (const fn of [...listeners]) {
      try {
        fn(evt);
      } catch (err) {
        logger.warn(`pty core listener failed: ${err.message}`);
      }
    }
  };

  const meta = (s) => ({
    id: s.id,
    title: s.title,
    shell: s.shell,
    cwd: s.cwd,
    cols: s.cols,
    rows: s.rows,
    pid: s.pid,
    createdAt: s.createdAt,
    exited: s.exited,
    exitCode: s.exitCode,
    mirrorWindowId: s.mirrorWindowId,
  });

  function get(sid) {
    const s = sessions.get(String(sid));
    if (!s) throw new Error(`no such session: ${sid}`);
    return s;
  }

  function release(s) {
    if (s.released || !s.proc) return;
    s.released = true;
    try {
      s.proc.kill();
    } catch {
      /* already gone */
    }
  }

  function refreshPid(s) {
    if (s.pid) return false;
    const pid = s.proc && s.proc.pid;
    if (!Number.isInteger(pid) || pid <= 0) return false;
    s.pid = pid;
    emit({ ev: 'pid', sid: s.id, pid });
    return true;
  }

  function watchPid(s) {
    if (s.pid) return;
    const t0 = Date.now();
    const tick = () => {
      if (refreshPid(s) || s.exited || s.released || Date.now() - t0 >= PID_WAIT_MS) return;
      const t = setTimeout(tick, 10);
      t.unref?.();
    };
    tick();
  }

  const titleKey = (s) => `${s.titleSet}\u0000${s.programTitle ?? ''}`;

  /** The `title` event, when the titles changed since the last one; `now`: skip the 1 s throttle. */
  function announceTitle(s, now = false) {
    if (s.titleTimer) {
      if (!now) return;
      clearTimeout(s.titleTimer);
      s.titleTimer = null;
    }
    const wait = s.titleAt + TITLE_EVENT_GAP_MS - Date.now();
    if (!now && wait > 0) {
      s.titleTimer = setTimeout(() => {
        s.titleTimer = null;
        announceTitle(s, true);
      }, wait);
      s.titleTimer.unref?.();
      return;
    }
    const key = titleKey(s);
    if (key === s.titleSent) return;
    s.titleSent = key;
    s.titleAt = Date.now();
    emit({ ev: 'title', sid: s.id, titleSet: s.titleSet, programTitle: s.programTitle });
  }

  function onTitle(s, raw) {
    const title = raw && !isShellTitle(raw, s.shell) ? raw : null;
    if (title === s.programTitle) return;
    s.programTitle = title;
    announceTitle(s);
  }

  function onExit(s, exitCode) {
    if (s.exited) return;
    s.exited = true;
    s.exitCode = Number.isInteger(exitCode) ? exitCode : null;
    s.programTitle = null;
    // ConPTY keeps its output pipe and worker thread alive after a natural exit until kill() is
    // called; release them shortly after (leaving time for the last output to drain).
    const t = setTimeout(() => release(s), RELEASE_DELAY_MS);
    t.unref?.();
    s.exitedAt = Date.now();
    logger.info(`pty ${s.id} exited (${s.exitCode})`);
    emit({ ev: 'exit', sid: s.id, exitCode: s.exitCode });
    announceTitle(s, true);
    pruneExited();
  }

  function pruneExited() {
    const cap = Math.max(0, Math.floor(Number(maxExited)));
    if (!Number.isFinite(cap)) return;
    const exited = [...sessions.values()].filter((x) => x.exited).sort((a, b) => a.exitedAt - b.exitedAt);
    for (let i = 0; i < exited.length - cap; i++) {
      const x = exited[i];
      sessions.delete(x.id);
      release(x);
      logger.info(`pty ${x.id} pruned (exited; more than ${cap} exited sessions)`);
      emit({ ev: 'removed', sid: x.id });
    }
  }

  const ops = {
    list() {
      return { sessions: [...sessions.values()].map(meta), nextId };
    },

    /** The program titles (PROTOCOL §10.17): `{sessions: [{sid, titleSet, programTitle}]}`. */
    titles() {
      return { sessions: [...sessions.values()].map((s) => ({ sid: s.id, titleSet: s.titleSet, programTitle: s.programTitle })) };
    },

    spawn(a = {}) {
      if (disposed) throw new Error('pty host is shutting down');
      const shell = typeof a.shell === 'string' && a.shell ? a.shell : 'powershell.exe';
      const args = Array.isArray(a.args) ? a.args.map(String) : typeof a.args === 'string' ? a.args : defaultArgs(shell);
      const cwd = String(a.cwd || process.cwd());
      const cols = clampInt(a.cols, 2, 1000, DEFAULT_COLS);
      const rows = clampInt(a.rows, 1, 500, DEFAULT_ROWS);
      const title = typeof a.title === 'string' && a.title.trim() ? a.title.trim().slice(0, 200) : shellTitle(shell);
      const baseEnv = a.env && typeof a.env === 'object' ? a.env : process.env;
      const env = { ...baseEnv, TERM: 'xterm-256color', COLORTERM: 'truecolor' };
      let proc;
      try {
        proc = spawn(shell, args, { name: 'xterm-256color', cols, rows, cwd, env });
      } catch (err) {
        throw new Error(`failed to start ${shell}: ${err.message}`);
      }
      const s = {
        id: `p${nextId++}`,
        title,
        shell,
        cwd,
        cols,
        rows,
        pid: Number.isInteger(proc.pid) && proc.pid > 0 ? proc.pid : null,
        createdAt: Date.now(),
        exited: false,
        exitCode: null,
        mirrorWindowId: typeof a.mirrorWindowId === 'string' && a.mirrorWindowId ? a.mirrorWindowId.slice(0, 200) : null,
        proc,
        scrollback: new Scrollback(limit),
        released: false,
        // A create title the user typed counts as a rename (`userTitle`, §10.17).
        titleSet: a.userTitle === true && typeof a.title === 'string' && !!a.title.trim(),
        programTitle: null,
        titles: createTitleScanner(),
        titleAt: 0,
        titleTimer: null,
        titleSent: 'false\u0000',
      };
      sessions.set(s.id, s);
      proc.onData((d) => {
        if (typeof d !== 'string') d = String(d);
        refreshPid(s);
        s.scrollback.push(d);
        emit({ ev: 'data', sid: s.id, d });
        const t = s.titles.feed(d);
        if (t !== undefined) onTitle(s, t);
      });
      proc.onExit(({ exitCode }) => onExit(s, exitCode));
      watchPid(s);
      logger.info(`pty ${s.id} started: ${shell}${s.pid ? ` (pid ${s.pid})` : ''} in ${cwd}`);
      // After the reply (ptyhost.js sends it when handle() returns).
      if (s.titleSet) queueMicrotask(() => announceTitle(s, true));
      return meta(s);
    },

    input(a) {
      const s = get(a.sid);
      if (typeof a.d !== 'string') throw new Error('d must be a string');
      if (a.d.length > MAX_INPUT_CHARS) throw new Error('input too large');
      if (s.exited || s.released) throw new Error('session has exited');
      s.proc.write(a.d);
      return true;
    },

    resize(a) {
      const s = get(a.sid);
      const c = clampInt(a.cols, 2, 1000, NaN);
      const r = clampInt(a.rows, 1, 500, NaN);
      if (!Number.isFinite(c) || !Number.isFinite(r)) throw new Error('cols and rows must be numbers');
      if (c === s.cols && r === s.rows) return true;
      s.cols = c;
      s.rows = r;
      if (!s.exited && !s.released) {
        try {
          s.proc.resize(c, r);
        } catch (err) {
          logger.debug(`pty ${s.id}: resize failed: ${err.message}`);
        }
      }
      emit({ ev: 'meta', sid: s.id, session: meta(s) });
      return true;
    },

    /** Kill the process (if running) and remove the session. An `exit` event follows if it was running. */
    kill(a) {
      const s = get(a.sid);
      sessions.delete(s.id);
      if (s.titleTimer) clearTimeout(s.titleTimer);
      release(s);
      logger.info(`pty ${s.id} removed`);
      return true;
    },

    /** Scrollback snapshot. Every `data` event sent before this reply is part of `buffer`. */
    buffer(a) {
      const s = get(a.sid);
      return { session: meta(s), buffer: s.scrollback.toString() };
    },

    /**
     * Change metadata: {sid, title?, mirrorWindowId? (string | null), resetTitle?}. A title is the user's
     * (titleSet); `resetTitle` names the session after its shell again and clears titleSet (§10.17).
     */
    meta(a) {
      const s = get(a.sid);
      if (a.resetTitle === true) {
        s.title = shellTitle(s.shell);
        s.titleSet = false;
      } else if (typeof a.title === 'string' && a.title.trim()) {
        s.title = a.title.trim().slice(0, 200);
        s.titleSet = true;
      }
      if (a.mirrorWindowId === null || typeof a.mirrorWindowId === 'string') s.mirrorWindowId = a.mirrorWindowId ? a.mirrorWindowId.slice(0, 200) : null;
      announceTitle(s, true);
      emit({ ev: 'meta', sid: s.id, session: meta(s) });
      return true;
    },
  };

  return {
    /** Run one operation; returns its result or throws. */
    handle(op, args) {
      const fn = Object.prototype.hasOwnProperty.call(ops, op) ? ops[op] : null;
      if (!fn) throw new Error(`unknown op: ${op}`);
      return fn(args && typeof args === 'object' ? args : {});
    },
    subscribe(fn) {
      listeners.add(fn);
      return () => listeners.delete(fn);
    },
    get size() {
      return sessions.size;
    },
    get liveCount() {
      let n = 0;
      for (const s of sessions.values()) if (!s.exited) n++;
      return n;
    },
    dispose() {
      disposed = true;
      for (const s of sessions.values()) {
        if (s.titleTimer) clearTimeout(s.titleTimer);
        release(s);
      }
      sessions.clear();
      listeners.clear();
    },
  };
}
