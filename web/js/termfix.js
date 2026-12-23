// Repairs for terminal output on its way into xterm.js (Windows ConPTY quirks, ring replays).
//
//  * The ConPTY built into Windows 10 hides the cursor with `CSI 25 l` (no `?`): ANSI mode 25, which
//    xterm.js ignores, so a program that hid its cursor (Claude Code's pickers) shows a block that hops
//    after whatever ConPTY painted last. Its `CSI ? 25 h` is well-formed. createDectcemFix() rewrites
//    `CSI 25 l/h` to `CSI ? 25 l/h` (ANSI mode 25 means nothing in xterm, so this is always safe).
//  * A raw ring replay (pre-pty2 `{session, buffer}`) is only the last N bytes of output: it can start
//    inside an escape sequence (its parameters would print as text), and the cursor-hide a program sent
//    once may have left the ring. prepareReplay() cuts the broken head and, for a Windows host, hides
//    the cursor when no frame in the ring shows it (ConPTY ends every frame painted with a visible
//    cursor with `CSI ? 25 h`, so a ring without any DECTCEM was painted with the cursor hidden).
//  * Both are about the ConPTY built into Windows 10 ("inbox"). A session on the ConPTY TermPocket ships
//    (Session.conpty "bundled": Windows Terminal's conpty.dll, as VS Code uses) writes `CSI ? 25 l` and
//    only shows or hides the cursor when a program does, so a ring without DECTCEM there has a visible
//    cursor: prepareReplay() never hides it. Sessions still running on the inbox ConPTY (started by an
//    older host and adopted) keep the repair; an unknown kind counts as inbox. The rewrite of
//    `CSI 25 l/h` stays on for every session (ANSI mode 25 means nothing in xterm).
//
// Pure: no DOM (the agent's unit tests import this file in Node).

const PLAIN = '\x1b[25';
/**
 * A replay at least this many UTF-8 bytes long is taken to be a ring that wrapped (its head was cut): the
 * Node terminal host's ring is 256 KiB and trims to exactly its limit (less a partial UTF-8 character).
 * A shorter ring holds the session's output from its first byte, whose first line must not be cut.
 */
export const WRAPPED_MIN = 256 * 1024 - 4;
/** UTF-8 length of `s`, counting only until it reaches `cap`. */
function utf8AtLeast(s, cap) {
  if (s.length >= cap) return true;
  if (s.length * 3 < cap) return false;
  let n = 0;
  for (let i = 0; i < s.length && n < cap; i++) {
    const c = s.charCodeAt(i);
    if (c < 0x80) n += 1;
    else if (c < 0x800) n += 2;
    else if (c >= 0xd800 && c <= 0xdbff && i + 1 < s.length) {
      const d = s.charCodeAt(i + 1);
      if (d >= 0xdc00 && d <= 0xdfff) { n += 4; i++; } else n += 3;
    } else n += 3;
  }
  return n >= cap;
}
/** Look at most this far for the end of a sequence cut at the head of a wrapped ring. */
const HEAD_SCAN = 4096;

/** Rewrite every complete `ESC [ 25 l|h` in `s` (no carry; for whole buffers). */
export function fixDectcem(s) {
  if (!s || s.indexOf(PLAIN) < 0) return s || '';
  return s.replace(/\x1b\[25([hl])/g, '\x1b[?25$1');
}

/**
 * Streaming form of fixDectcem(): a chunk that ends in a prefix of `ESC [ 25` keeps that prefix until
 * the next chunk (xterm would wait for the rest of the sequence anyway).
 * → { push(chunk) → string, reset() }
 */
export function createDectcemFix() {
  let carry = '';
  return {
    push(chunk) {
      let s = carry + (chunk == null ? '' : String(chunk));
      carry = '';
      if (!s) return '';
      // Keep a trailing prefix of ESC [ 2 5 (the final l/h may be in the next chunk).
      const esc = s.lastIndexOf('\x1b');
      if (esc >= 0 && esc >= s.length - PLAIN.length) {
        const tail = s.slice(esc);
        if (PLAIN.startsWith(tail)) { carry = tail; s = s.slice(0, esc); }
      }
      return fixDectcem(s);
    },
    reset() { carry = ''; },
  };
}

/**
 * Where the first complete piece of output starts in the head of a wrapped ring: the first ESC, or the
 * character after the first line feed, whichever comes first (0 when the buffer starts with ESC).
 */
export function cleanHead(s) {
  if (!s || s.charCodeAt(0) === 0x1b) return 0;
  const lim = Math.min(s.length, HEAD_SCAN);
  for (let i = 0; i < lim; i++) {
    const c = s.charCodeAt(i);
    if (c === 0x1b) return i;
    if (c === 0x0a) return i + 1;
  }
  return 0; // nothing to cut at near the head: keep it all
}

/** Does `s` contain any cursor show/hide (DECTCEM, also ConPTY's `CSI 25 l`)? */
export function hasDectcem(s) {
  return !!s && (s.indexOf('\x1b[?25') >= 0 || s.indexOf(PLAIN) >= 0);
}

/**
 * A raw ring replay (the pre-pty2 attach `buffer`) made safe to write after term.reset():
 *   wrapped (default: at least WRAPPED_MIN UTF-8 bytes): the head up to the first complete sequence or
 *     line is cut;
 *   windowsHost, unless conpty is "bundled": a ring with no DECTCEM at all ends with `CSI ? 25 l` (see the
 *     top of this file);
 *   every `CSI 25 l/h` becomes `CSI ? 25 l/h`.
 * @param {string} buffer
 * @param {{windowsHost?: boolean, wrapped?: boolean, conpty?: string|null}} [o]  conpty: Session.conpty
 */
export function prepareReplay(buffer, { windowsHost = false, wrapped, conpty = null } = {}) {
  let s = typeof buffer === 'string' ? buffer : '';
  if (!s) return '';
  const cut = (wrapped === undefined ? utf8AtLeast(s, WRAPPED_MIN) : wrapped) ? cleanHead(s) : 0;
  if (cut) s = s.slice(cut);
  const hidden = windowsHost && conpty !== 'bundled' && s.length > 0 && !hasDectcem(s);
  s = fixDectcem(s);
  return hidden ? `${s}\x1b[?25l` : s;
}
