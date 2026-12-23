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
/**
 * The exit code of a terminal ended by `kill` on Windows: STATUS_CONTROL_C_EXIT, what closing the console
 * gives a shell on Windows' own ConPTY and what crates/ptyd (pty_win.rs KILLED_EXIT_CODE) reports. node-pty
 * kills a bundled-ConPTY terminal by closing its input first, so cmd.exe ends with 1 (end of input) instead.
 */
export const KILLED_EXIT_CODE_WIN = -1073741510;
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

/** The folders that hold WSL's `bash.exe` launcher (lower case). */
const WSL_BASH_DIRS = ['\\system32\\', '\\sysnative\\', '\\syswow64\\', '\\windowsapps\\'];

/**
 * Git for Windows' bash (`…\Git\bin\bash.exe`), as ptyd's `shell::is_git_bash`: Windows only, a path (a bare
 * `bash.exe` is WSL's launcher, which PATH finds first in System32) to a bash.exe outside WSL's folders.
 */
export function isGitBash(shell, platform = process.platform) {
  if (platform !== 'win32') return false;
  const t = String(shell ?? '').trim().replace(/^"+|"+$/g, '');
  if (!/[\\/]/.test(t)) return false;
  const name = t.split(/[\\/]/).pop().toLowerCase();
  if (name !== 'bash.exe' && name !== 'bash') return false;
  const lower = t.toLowerCase().replace(/\//g, '\\');
  return !WSL_BASH_DIRS.some((dir) => lower.includes(dir));
}

// ---------------------------------------------------------------------------------------------------
// The bundled ConPTY (node-pty's conpty.dll + OpenConsole.exe, `useConptyDll`)
// ---------------------------------------------------------------------------------------------------
//
// The ConPTY built into Windows 10 drops SGR 2 (faint) and hides the cursor with `CSI 25 l`; the one
// node-pty ships (Windows Terminal's, as VS Code uses) does neither. It differs in two ways that matter
// here, as crates/ptyd (pty_win.rs, replygate.rs):
//  * before any output it asks the terminal for its attributes (`CSI c`) and holds the output until the
//    answer (or 3 s). The host answers that query itself and puts `CSI ? 25 h` (the cursor is visible, as
//    in any fresh terminal) in its place (createConptyHandshake), so nothing else answers it again (ConPTY
//    would hand a second answer to the shell as typed text), and a replay of the session's output always
//    holds a DECTCEM: this ConPTY does not end every frame with `CSI ? 25 h` as Windows 10's does, and a
//    client hides the cursor of a Windows ring without one (web/js/termfix.js prepareReplay);
//  * it passes a program's queries (DA, CPR, DECRQM, OSC 10/11/12) on to the terminal, and asks for the
//    cursor position after each resize. Every viewer's xterm.js answers, and so does a replay of an old
//    query: createReplyGate lets through one reply per query and drops the rest.

/** The bundled ConPTY's start-up query (DA1) and the host's answer (xterm.js's, as VS Code's terminal). */
export const DA1_QUERY = '\x1b[c';
export const DA1_REPLY = '\x1b[?1;2c';
/** What the host writes in place of the start-up query. */
export const CURSOR_SHOWN = '\x1b[?25h';
/** The start-up query is looked for in this many UTF-16 units of output at most. */
export const HANDSHAKE_SCAN = 256;

/**
 * Answers the bundled ConPTY's start-up DA1 query (`reply(text)`) and puts CURSOR_SHOWN in its place.
 * → { feed(chunk) → chunk without it, flush() → what was held back (a cut `ESC [`) }
 */
export function createConptyHandshake(reply) {
  let active = true;
  let carry = '';
  let seen = 0;
  return {
    get active() {
      return active;
    },
    feed(chunk) {
      if (!active) return chunk;
      let data = carry + chunk;
      carry = '';
      seen += chunk.length;
      const at = data.indexOf(DA1_QUERY);
      if (at >= 0) {
        active = false;
        reply(DA1_REPLY);
        return data.slice(0, at) + CURSOR_SHOWN + data.slice(at + DA1_QUERY.length);
      }
      if (seen >= HANDSHAKE_SCAN) {
        active = false;
        return data;
      }
      const keep = data.endsWith('\x1b[') ? 2 : data.endsWith('\x1b') ? 1 : 0;
      if (keep) {
        carry = data.slice(-keep);
        data = data.slice(0, -keep);
      }
      return data;
    },
    flush() {
      active = false;
      const c = carry;
      carry = '';
      return c;
    },
  };
}

/** A reply is let through this long after its query at most. */
const GATE_OWED_MS = 10_000;
/** An unasked `CSI 1 ; m R` (also F3 with modifiers) this soon after a CPR query is a late CPR. */
const GATE_CPR_GRACE_MS = 5_000;
const GATE_OWED_MAX = 16;
const GATE_SEQ_MAX = 64;
const G_DA1 = 0;
const G_DA2 = 1;
const G_STATUS = 2;
const G_CPR = 3;
const G_MODE = 4;
const G_COLOR = 5;
const DIGITS = /^[0-9;]+$/;
/**
 * F3 with modifiers as xterm.js sends it (`CSI 1 ; m R`, m 2..16); any other `CSI r ; c R` is a CPR. ConPTY
 * takes an unasked CPR for F3 (cmd.exe retypes its last command), so a replayed row-1 answer is no key.
 */
const F3_KEY = /^1;([2-9]|1[0-6])$/;

/** The query of a CSI body (parameters, intermediates, final), or -1. */
function csiQuery(body) {
  if (body === 'c' || body === '0c') return G_DA1;
  if (body === '>c' || body === '>0c') return G_DA2;
  if (body === '5n') return G_STATUS;
  if (body === '6n' || body === '?6n') return G_CPR;
  if (body.endsWith('$p')) return G_MODE;
  return -1;
}

// eslint-disable-next-line no-control-regex
const REPLY_CSI = /\x1b\[([\x20-\x3f]{0,64})([\x40-\x7e])/y;
// eslint-disable-next-line no-control-regex
const REPLY_OSC = /\x1b\](1[012]);rgb:[^\x07\x1b]{0,56}(\x07|\x1b\\)/y;

/** The reply that starts at `s[i]` (an ESC): { len, kind, key (could also be a key) } or null. */
function replyAt(s, i) {
  REPLY_CSI.lastIndex = i;
  let m = REPLY_CSI.exec(s);
  if (m) {
    const [all, p, fin] = m;
    const len = all.length;
    if (fin === 'c' && p[0] === '?' && DIGITS.test(p.slice(1))) return { len, kind: G_DA1, key: false };
    if (fin === 'c' && p[0] === '>' && DIGITS.test(p.slice(1))) return { len, kind: G_DA2, key: false };
    if (fin === 'n' && (p === '0' || p === '3')) return { len, kind: G_STATUS, key: false };
    if (fin === 'R' && p[0] === '?' && DIGITS.test(p.slice(1))) return { len, kind: G_CPR, key: false };
    if (fin === 'R' && DIGITS.test(p)) return { len, kind: G_CPR, key: F3_KEY.test(p) };
    if (fin === 'y' && p.endsWith('$')) return { len, kind: G_MODE, key: false };
    return null;
  }
  REPLY_OSC.lastIndex = i;
  m = REPLY_OSC.exec(s);
  return m ? { len: m[0].length, kind: G_COLOR, key: false } : null;
}

/**
 * One reply per query (see above): `onOutput(chunk)` counts the queries (a sequence may span chunks);
 * `filterInput(d)` returns `d` without the replies nothing asked for.
 * @param {() => number} [now]
 */
export function createReplyGate(now = Date.now) {
  const owed = [0, 0, 0, 0, 0, 0];
  const asked = [null, null, null, null, null, null];
  // Output scanner: 0 ground, 1 ESC, 2 CSI, 3 OSC, 4 ESC in OSC.
  let st = 0;
  let seq = '';
  let long = false;

  const expire = (k, t) => {
    if (asked[k] === null || t - asked[k] > GATE_OWED_MS) owed[k] = 0;
  };
  const ask = (k) => {
    if (k < 0) return;
    const t = now();
    expire(k, t);
    owed[k] = Math.min(GATE_OWED_MAX, owed[k] + 1);
    asked[k] = t;
  };
  const keep = (ch) => {
    if (seq.length < GATE_SEQ_MAX) seq += ch;
    else long = true;
  };
  const esc = (c, ch) => {
    seq = '';
    long = false;
    st = ch === '[' ? 2 : ch === ']' ? 3 : c === 0x1b ? 1 : 0;
  };
  const oscEnd = () => {
    st = 0;
    if (!long && (seq === '10;?' || seq === '11;?' || seq === '12;?')) ask(G_COLOR);
  };

  return {
    onOutput(text) {
      const s = String(text ?? '');
      for (let i = 0; i < s.length; i++) {
        const c = s.charCodeAt(i);
        if (st === 0) {
          if (c === 0x1b) st = 1;
          else {
            const j = s.indexOf('\x1b', i);
            if (j < 0) break;
            i = j - 1;
          }
        } else if (st === 1) esc(c, s[i]);
        else if (st === 2) {
          if (c >= 0x20 && c <= 0x3f) keep(s[i]);
          else if (c >= 0x40 && c <= 0x7e) {
            keep(s[i]);
            st = 0;
            if (!long) ask(csiQuery(seq));
          } else if (c === 0x1b) st = 1;
          else if (c === 0x18 || c === 0x1a) st = 0;
        } else if (st === 3) {
          if (c === 0x07) oscEnd();
          else if (c === 0x1b) st = 4;
          else if (c === 0x18 || c === 0x1a) st = 0;
          else keep(s[i]);
        } else {
          oscEnd();
          if (s[i] !== '\\') esc(c, s[i]);
        }
      }
    },
    filterInput(d) {
      const s = String(d ?? '');
      if (s.indexOf('\x1b') < 0) return s;
      let out = '';
      let copied = 0;
      let i = s.indexOf('\x1b');
      while (i >= 0 && i < s.length) {
        const r = replyAt(s, i);
        if (!r) {
          i = s.indexOf('\x1b', i + 1);
          continue;
        }
        const t = now();
        expire(r.kind, t);
        let pass = false;
        if (owed[r.kind] > 0) {
          owed[r.kind] -= 1;
          pass = true;
        } else {
          const recent = asked[r.kind] !== null && t - asked[r.kind] <= GATE_CPR_GRACE_MS;
          pass = r.key && !recent;
        }
        if (!pass) {
          out += s.slice(copied, i);
          copied = i + r.len;
        }
        i = s.indexOf('\x1b', i + r.len);
      }
      return copied === 0 ? s : out + s.slice(copied);
    },
  };
}

/** Variables a shell needs on top of the base environment (Git Bash's login profile keeps the folder). */
export function shellEnv(shell, platform = process.platform) {
  return isGitBash(shell, platform) ? { CHERE_INVOKING: '1' } : {};
}

/** Friendly default title for a shell executable. */
export function shellTitle(shell) {
  if (isGitBash(shell)) return 'Git Bash';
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

/** `-NoLogo` for PowerShell, `--login -i` for Git Bash (a login shell, as VS Code starts it), else none. */
export function defaultArgs(shell, platform = process.platform) {
  if (isGitBash(shell, platform)) return ['--login', '-i'];
  const base = path.basename(String(shell)).toLowerCase();
  if (base === 'powershell.exe' || base === 'powershell' || base === 'pwsh.exe' || base === 'pwsh') return ['-NoLogo'];
  return [];
}

// ---------------------------------------------------------------------------------------------------
// Terminal modes of the output the ring dropped
// ---------------------------------------------------------------------------------------------------

const P_GROUND = 0;
const P_ESC = 1;
const P_ESC_INT = 2;
const P_CSI = 3;
const P_STR = 4; // OSC, DCS, SOS, PM, APC: up to BEL (OSC) or ST
const P_STR_ESC = 5;
const CSI_PARAMS_MAX = 64;
/** replay(): look at most this far into the ring for the end of a sequence the trim cut in two. */
const HEAD_SKIP_MAX = 64 * 1024;
const MOUSE_TRACKING = new Set([9, 1000, 1002, 1003]);
const MOUSE_ENCODING = new Set([1005, 1006, 1015]);

const defaultModes = () => ({
  cursor: null, // 'hide' | 'show' | null (never set)
  cursorStyle: null, // DECSCUSR parameter
  alt: false, // ?47 / ?1047 / ?1049
  appCursor: false, // ?1 DECCKM
  appKeypad: false, // ESC = / ESC >
  wrapOff: false, // ?7 l
  mouse: 0, // ?9 / ?1000 / ?1002 / ?1003
  mouseEnc: 0, // ?1005 / ?1006 / ?1015
  focus: false, // ?1004
  paste: false, // ?2004
});

/**
 * The terminal modes set by a stream of output, as far as a replay needs them, and where the parser is
 * in the escape-sequence grammar. The ring feeds it what it drops, so `preamble()` restores the modes in
 * force where the ring starts: a program hides its cursor (or enters the alternate screen, or turns on
 * bracketed paste or the mouse) once, and a ring of the last N bytes no longer holds that sequence.
 * ConPTY's `CSI 25 l` (Windows 10: no `?`) counts as hiding the cursor.
 */
export class ModeTracker {
  constructor() {
    this.m = defaultModes();
    this.st = P_GROUND;
    this.params = '';
    this.inter = '';
  }

  /** At a sequence boundary (not inside an escape sequence or string). */
  get ground() {
    return this.st === P_GROUND;
  }

  clone() {
    const t = new ModeTracker();
    t.m = { ...this.m };
    t.st = this.st;
    t.params = this.params;
    t.inter = this.inter;
    return t;
  }

  feed(text) {
    this.scan(String(text ?? ''), Infinity);
  }

  /**
   * Feed `text` only until the parser is back at a sequence boundary; returns how many UTF-16 units that
   * took (0 when already there), or -1 when it is not within `max` units.
   */
  feedUntilGround(text, max = HEAD_SKIP_MAX) {
    if (this.st === P_GROUND) return 0;
    const n = this.scan(String(text ?? ''), max, true);
    return this.st === P_GROUND ? n : -1;
  }

  /** @returns {number} units consumed */
  scan(s, max, stopAtGround = false) {
    const end = Math.min(s.length, max);
    let i = 0;
    while (i < end) {
      if (this.st === P_GROUND) {
        if (stopAtGround) return i;
        const j = s.indexOf('\x1b', i);
        if (j < 0 || j >= end) return end;
        this.st = P_ESC;
        i = j + 1;
        continue;
      }
      this.step(s.charCodeAt(i), s[i]);
      i++;
    }
    return i;
  }

  step(c, ch) {
    switch (this.st) {
      case P_ESC:
        if (c === 0x5b) {
          this.st = P_CSI;
          this.params = '';
          this.inter = '';
        } else if (c === 0x5d || c === 0x50 || c === 0x58 || c === 0x5e || c === 0x5f) this.st = P_STR;
        else if (c === 0x63) {
          this.m = defaultModes(); // RIS
          this.st = P_GROUND;
        } else if (c === 0x3d || c === 0x3e) {
          this.m.appKeypad = c === 0x3d;
          this.st = P_GROUND;
        } else if (c >= 0x20 && c <= 0x2f) this.st = P_ESC_INT;
        else if (c === 0x1b) this.st = P_ESC;
        else if (c === 0x18 || c === 0x1a || c >= 0x20) this.st = P_GROUND;
        break;
      case P_ESC_INT:
        if (c === 0x1b) this.st = P_ESC;
        else if (c === 0x18 || c === 0x1a || (c >= 0x30 && c <= 0x7e)) this.st = P_GROUND;
        break;
      case P_CSI:
        if (c >= 0x30 && c <= 0x3f) {
          if (this.params.length < CSI_PARAMS_MAX) this.params += ch;
        } else if (c >= 0x20 && c <= 0x2f) {
          if (this.inter.length < 4) this.inter += ch;
        } else if (c >= 0x40 && c <= 0x7e) {
          this.st = P_GROUND;
          this.csi(ch);
        } else if (c === 0x1b) this.st = P_ESC;
        else if (c === 0x18 || c === 0x1a) this.st = P_GROUND;
        break;
      case P_STR:
        if (c === 0x07 || c === 0x18 || c === 0x1a) this.st = P_GROUND;
        else if (c === 0x1b) this.st = P_STR_ESC;
        break;
      case P_STR_ESC:
        if (c === 0x5c) this.st = P_GROUND;
        else {
          this.st = P_ESC; // the ESC ended the string and starts a sequence of its own
          this.step(c, ch);
        }
        break;
      default:
        this.st = P_GROUND;
    }
  }

  csi(final) {
    const p = this.params;
    const m = this.m;
    if ((final === 'h' || final === 'l') && !this.inter) {
      const on = final === 'h';
      if (p === '25') m.cursor = on ? 'show' : 'hide'; // ConPTY's CSI 25 l
      if (p[0] !== '?') return;
      for (const part of p.slice(1).split(';')) {
        const n = Number(part);
        if (n === 25) m.cursor = on ? 'show' : 'hide';
        else if (n === 1) m.appCursor = on;
        else if (n === 7) m.wrapOff = !on;
        else if (n === 47 || n === 1047 || n === 1049) m.alt = on;
        else if (MOUSE_TRACKING.has(n)) m.mouse = on ? n : 0;
        else if (MOUSE_ENCODING.has(n)) m.mouseEnc = on ? n : m.mouseEnc === n ? 0 : m.mouseEnc;
        else if (n === 1004) m.focus = on;
        else if (n === 2004) m.paste = on;
      }
    } else if (final === 'q' && this.inter === ' ') {
      m.cursorStyle = /^\d{1,2}$/.test(p) && p !== '0' ? p : null; // DECSCUSR
    } else if (final === 'p' && this.inter === '!') {
      // DECSTR (soft reset)
      m.cursor = 'show';
      m.appCursor = false;
      m.appKeypad = false;
      m.wrapOff = false;
    }
  }

  /** The sequences that put a fresh terminal into these modes ('' when all are at their defaults). */
  preamble() {
    const m = this.m;
    let out = '';
    if (m.alt) out += '\x1b[?1049h';
    if (m.appCursor) out += '\x1b[?1h';
    if (m.appKeypad) out += '\x1b=';
    if (m.wrapOff) out += '\x1b[?7l';
    if (m.mouse) out += `\x1b[?${m.mouse}h`;
    if (m.mouseEnc) out += `\x1b[?${m.mouseEnc}h`;
    if (m.focus) out += '\x1b[?1004h';
    if (m.paste) out += '\x1b[?2004h';
    if (m.cursorStyle) out += `\x1b[${m.cursorStyle} q`;
    if (m.cursor === 'hide') out += '\x1b[?25l';
    else if (m.cursor === 'show') out += '\x1b[?25h';
    return out;
  }
}

/** Scrollback ring: keeps the most recent `limit` UTF-8 bytes of output as a list of chunks. */
export class Scrollback {
  constructor(limit) {
    this.limit = limit;
    this.chunks = [];
    this.bytes = 0;
    /** The modes of everything trimmed off the front (replay() restores them). */
    this.dropped = new ModeTracker();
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
        this.dropped.feed(first.text);
      } else {
        // Keep only the tail of the first chunk; drop a partial UTF-8 sequence at the cut.
        const all = Buffer.from(first.text, 'utf8');
        this.dropped.feed(all.subarray(0, excess).toString('utf8'));
        const buf = all.subarray(excess);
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

  /**
   * The ring as a replay for a fresh terminal: the modes in force where it starts (ModeTracker), then
   * the ring minus the tail of an escape sequence the trim cut in two (its parameters would otherwise
   * print as text). Equal to toString() while nothing was trimmed.
   */
  replay() {
    const text = this.toString();
    let t = this.dropped;
    let head = 0;
    if (!t.ground) {
      const c = t.clone();
      const n = c.feedUntilGround(text);
      if (n >= 0) {
        t = c;
        head = n;
      }
    }
    return t.preamble() + (head ? text.slice(head) : text);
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

/** `$MSYSTEM:$PWD` (`MINGW64:/c/Users/me`), the title Git Bash's prompt sets at every prompt. */
const MSYS_PROMPT_TITLE = /^(MINGW64|MINGW32|UCRT64|CLANG64|CLANG32|CLANGARM64|MSYS):[/~]/;

/**
 * A title the shell or ConPTY sets (a drive path to an executable, the shell's own name, or Git Bash's
 * `$MSYSTEM:$PWD` prompt title): no program title.
 */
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
  if (!!shell && base(shell) === 'bash' && MSYS_PROMPT_TITLE.test(title)) return true;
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
 * @param {boolean} [opts.conptyDll]       Windows: start terminals on node-pty's bundled ConPTY (`useConptyDll`;
 *                                         ptyhost.js bundledConptyAvailable), else (or when that fails) Windows' own
 */
export function createPtyCore({ spawn, scrollbackBytes = 262144, log, firstId = 1, maxExited = MAX_EXITED_DEFAULT, conptyDll = false }) {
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
    if (s.conpty === 'bundled') {
      // node-pty (1.2.0-beta.18) stops the output worker of a useConptyDll terminal only when more output
      // arrives after kill(): without it every ended terminal would keep a worker thread for good. dispose()
      // lets the output drain for 1 s, then ends the worker.
      try {
        s.proc._agent?._conoutSocketWorker?.dispose?.();
      } catch {
        /* gone, or another node-pty */
      }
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
    if (s.killed && s.conpty === 'bundled') s.exitCode = KILLED_EXIT_CODE_WIN;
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
      const env = { ...baseEnv, ...shellEnv(shell), TERM: 'xterm-256color', COLORTERM: 'truecolor' };
      let proc;
      let conpty = process.platform === 'win32' ? 'inbox' : null;
      const opts = { name: 'xterm-256color', cols, rows, cwd, env };
      if (conptyDll) {
        try {
          proc = spawn(shell, args, { ...opts, useConptyDll: true });
          conpty = 'bundled';
        } catch (err) {
          logger.warn(`pty: the bundled ConPTY failed (${err.message}); using Windows' own`);
        }
      }
      try {
        if (!proc) proc = spawn(shell, args, opts);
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
        conpty,
        scrollback: new Scrollback(limit),
        handshake: conpty === 'bundled' ? createConptyHandshake((r) => proc.write(r)) : null,
        gate: conpty === 'bundled' ? createReplyGate() : null,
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
        if (s.handshake?.active) d = s.handshake.feed(d);
        if (s.gate) s.gate.onOutput(d);
        if (!d) return;
        refreshPid(s);
        s.scrollback.push(d);
        emit({ ev: 'data', sid: s.id, d });
        const t = s.titles.feed(d);
        if (t !== undefined) onTitle(s, t);
      });
      proc.onExit(({ exitCode }) => onExit(s, exitCode));
      watchPid(s);
      logger.info(`pty ${s.id} started: ${shell}${s.pid ? ` (pid ${s.pid})` : ''} in ${cwd}${conpty === 'bundled' ? ' (bundled ConPTY)' : ''}`);
      // After the reply (ptyhost.js sends it when handle() returns).
      if (s.titleSet) queueMicrotask(() => announceTitle(s, true));
      return meta(s);
    },

    input(a) {
      const s = get(a.sid);
      if (typeof a.d !== 'string') throw new Error('d must be a string');
      if (a.d.length > MAX_INPUT_CHARS) throw new Error('input too large');
      if (s.exited || s.released) throw new Error('session has exited');
      const d = s.gate ? s.gate.filterInput(a.d) : a.d;
      if (d) s.proc.write(d);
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
      if (!s.exited) s.killed = true;
      release(s);
      logger.info(`pty ${s.id} removed`);
      return true;
    },

    /**
     * Scrollback snapshot. Every `data` event sent before this reply is part of `buffer`. Once the ring
     * wrapped, `buffer` starts with the modes in force at its start (cursor hidden, alternate screen,
     * bracketed paste, mouse...) and never inside an escape sequence (Scrollback.replay).
     */
    buffer(a) {
      const s = get(a.sid);
      return { session: meta(s), buffer: s.scrollback.replay() };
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
