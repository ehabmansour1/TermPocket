// Stream positions of a terminal view (PROTOCOL §10.17, feature `pty2`).
//
// `seq` is the number of UTF-8 bytes a terminal has written since it was created; pty.data {id, d,
// seq} carries the offset after `d`. A view attaches with `since` (the last seq it applied) and gets
// back a delta, a snapshot or the raw ring, all with the reply's `seq`. Events that arrive while the
// attach call is in flight are queued and only those after the reply's seq are applied; afterwards
// every event at or below the last applied seq is dropped (a re-sent or overtaken chunk).
//
// Pure: no DOM, no connection (the agent's unit tests import this file in Node).

const isSeq = (n) => typeof n === 'number' && Number.isSafeInteger(n) && n >= 0;

/**
 * createSeqGate() → { begin(), end(reply) → {apply, queued}, abort(), accept(evt) → bool,
 *                     since(uid) → number|undefined, reset(), lastSeq, uid, attaching }
 *   begin()       an attach-shaped call starts: events are queued until end/abort.
 *   end(reply)    apply: 'delta' (append reply.buffer), 'snapshot' (reset, resize, write vt), 'buffer'
 *                 (raw ring: reset, write) or 'legacy' (pre-M5 {session, buffer}, no seq). lastSeq
 *                 becomes reply.seq in every mode, also downwards (a new timeline after a host crash).
 *                 queued: the events received meanwhile that come after the reply.
 *   accept(evt)   true when the event should be written now; false when it is queued or already seen.
 *                 Events without seq always pass (pre-M5 servers).
 *   since(uid)    the position to send as `since`, only for the shell (uid) it was seen on; another
 *                 uid under the same id clears the position.
 */
export function createSeqGate() {
  let lastSeq = null;
  let uid = null;
  let queue = null;

  function pass(evt) {
    if (!evt || !isSeq(evt.seq)) return true;
    if (lastSeq != null && evt.seq <= lastSeq) return false;
    lastSeq = evt.seq;
    return true;
  }

  return {
    begin() { if (!queue) queue = []; },
    end(reply) {
      const queuedRaw = queue || [];
      queue = null;
      const r = reply && typeof reply === 'object' ? reply : {};
      const s = r.session && typeof r.session === 'object' ? r.session : null;
      uid = s && typeof s.uid === 'string' && s.uid ? s.uid : null;
      if (!isSeq(r.seq)) {
        // Pre-M5 reply: the buffer is the whole truth, as before (events of the call are dropped).
        lastSeq = null;
        return { apply: 'legacy', queued: [] };
      }
      lastSeq = r.seq;
      const apply = r.delta === true ? 'delta' : (r.snapshot && typeof r.snapshot === 'object' ? 'snapshot' : 'buffer');
      return { apply, queued: queuedRaw.filter((e) => pass(e)) };
    },
    abort() { queue = null; },
    accept(evt) {
      if (queue) { queue.push(evt); return false; }
      return pass(evt);
    },
    since(forUid) {
      if (forUid && uid && forUid !== uid) { lastSeq = null; uid = null; }
      return lastSeq != null && uid && forUid === uid ? lastSeq : undefined;
    },
    reset() { lastSeq = null; uid = null; queue = null; },
    get lastSeq() { return lastSeq; },
    get uid() { return uid; },
    get attaching() { return !!queue; },
  };
}

/* ------------------------------------------------------------------ labels (shared by the views) */

/** Local "HH:MM" of a ms timestamp, or '' when there is none. */
export function hhmm(ms) {
  if (!Number.isFinite(ms) || ms <= 0) return '';
  const d = new Date(ms);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

/** "Ended by restart 09:12" (or "Ended unexpectedly 09:12" after a crash) for Session.dormant. */
export function endedText(dormant, { lower = false } = {}) {
  if (!dormant || typeof dormant !== 'object') return '';
  const at = hhmm(dormant.endedAt);
  const text = dormant.reason === 'crash' ? 'Ended unexpectedly' : 'Ended by restart';
  const out = at ? `${text} ${at}` : text;
  return lower ? out.charAt(0).toLowerCase() + out.slice(1) : out;
}

/** "Restarted after restart at 09:14" for Session.restored. */
export function restoredText(restored) {
  if (!restored || typeof restored !== 'object') return '';
  const at = hhmm(restored.at);
  const why = restored.reason === 'crash' ? 'after an unexpected end' : 'after restart';
  return at ? `Restarted ${why} at ${at}` : `Restarted ${why}`;
}

/** A dormant terminal that Restart can bring back (its shell, in its last folder). */
export const isRestorable = (s) => !!(s && s.dormant && typeof s.dormant === 'object' && s.dormant.restorable !== false);

/** Who holds a terminal's size (Session.size.owner): "LAPTOP-B", "VS Code on LAPTOP-B", or ''. */
export function ownerLabel(owner) {
  if (!owner || typeof owner !== 'object') return '';
  const device = typeof owner.device === 'string' ? owner.device.trim() : '';
  if (owner.kind === 'vscode') return device ? `VS Code on ${device}` : 'VS Code';
  return device || 'another device';
}

/* ------------------------------------------------------------------ session names */

const trimmed = (v) => (typeof v === 'string' ? v.trim() : '');

/**
 * The name a terminal is shown under, everywhere (tabs, lists, the view's header):
 *   the user's own name (Session.titleSet) > the running program's title (OSC 0/2, Session.programTitle)
 *   > the title (the shell name or the create title) > the shell > 'Terminal'.
 * A host without the PROTOCOL §10.17 title fields (no titleSet / programTitle) gives `title`, as before.
 */
export function sessionLabel(s) {
  if (!s || typeof s !== 'object') return 'Terminal';
  const title = trimmed(s.title);
  if (s.titleSet === true && title) return title;
  return trimmed(s.programTitle) || title || trimmed(s.shell) || 'Terminal';
}

/** "label · shell · cwd" for a tooltip, without empty or repeated parts. */
export function sessionTooltip(s) {
  const parts = [sessionLabel(s)];
  if (s && typeof s === 'object') {
    for (const p of [trimmed(s.shell), trimmed(s.cwd)]) if (p && !parts.includes(p)) parts.push(p);
  }
  return parts.join(' · ');
}

/** The text a Rename dialog starts with: the user's name, else what the terminal is shown as. */
export function renamePrefill(s) {
  if (s && typeof s === 'object' && s.titleSet === true && trimmed(s.title)) return trimmed(s.title);
  return sessionLabel(s);
}

/**
 * "Reset name" is offered when the host implements it (feature `ptyTitle`) and the user named the
 * terminal (Session.titleSet): the name then goes back to the program's title or the shell.
 */
export const canResetName = (s, hasPtyTitle) => !!hasPtyTitle && !!s && typeof s === 'object' && s.titleSet === true;
