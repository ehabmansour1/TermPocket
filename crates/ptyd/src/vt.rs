//! The VT model of a session (spec §4.6, D6): `alacritty_terminal`'s `Term` fed by its `vte`
//! processor, so ptyd can draw any session for a client that attaches late (a snapshot) and can
//! answer terminal queries while nobody watches.
//!
//! Every call into alacritty runs inside `catch_unwind`: one malformed escape sequence must never
//! end a terminal. On a panic the model is **poisoned** (dropped); the session then serves its raw
//! ring until [`Vt::rebuild`] replays the ring into a fresh model (at most three poisonings).
//!
//! The scroll region is private inside alacritty, so a small second parser ([`Margins`]) mirrors
//! alacritty's DECSTBM rules for the snapshot (§4.6 step 3). An [`OscGuard`] keeps both parsers'
//! OSC buffers bounded.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::borrow::Cow;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::vte::ansi::{Processor, StdSyncHandler};
use alacritty_terminal::vte::{Params, Parser, Perform};

use crate::snapshot;

/// History lines kept per live session (D6).
pub(crate) const HISTORY_LINES: usize = 3000;

/// After this many poisonings a session stays raw for good (§4.6).
const MAX_POISONINGS: u8 = 3;

/// Bytes of pending terminal replies kept between two `take_replies` calls.
const REPLY_CAP: usize = 4096;

/// The longest OSC string a `vte` parser is given (bytes). With `std`, vte keeps an OSC string in
/// an unbounded `Vec` until its terminator, so `printf '\e]0;'` followed by plain text with no
/// ESC, BEL, CAN or SUB would grow ptyd without limit (once per parser). Past the cap the string
/// is ended with CAN and the rest of it is dropped up to its terminator, as xterm.js drops an
/// oversized OSC.
pub(crate) const OSC_CAP: usize = 64 * 1024;

/// CAN: ends an OSC string (vte dispatches what it holds) and does nothing else.
const CAN: &[u8] = b"\x18";

/// alacritty needs two columns (a wide character) and one line.
const MIN_COLS: u16 = 2;
const MIN_ROWS: u16 = 1;
/// Upper bounds, so a bogus size cannot allocate gigabytes of grid.
const MAX_COLS: u16 = 1000;
const MAX_ROWS: u16 = 1000;

/// The terminal type of a [`Vt`]; the serializer reads it.
pub(crate) type VtTerm = Term<Replies>;

/// The event sink of the model. It keeps only the replies ptyd may write for a session with no
/// viewer (§4.6): DA1, DA2, DSR 5, CPR and DECRQM. Title, bell, clipboard and colour events are
/// dropped (the sniffer owns titles; colour replies would tell a program the wrong theme).
pub(crate) struct Replies {
    queue: Arc<Mutex<String>>,
}

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        let text = match event {
            Event::PtyWrite(text) => text,
            _ => return,
        };
        if !answerable(&text) {
            return;
        }
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if queue.len() + text.len() <= REPLY_CAP {
            queue.push_str(&text);
        }
    }
}

/// Is `reply` one of the answers ptyd gives in place of an absent viewer?
/// DA1 `CSI ? 6 c`, DA2 `CSI > … c`, DSR `CSI 0 n`, CPR `CSI r ; c R`, DECRQM `CSI ? n ; s $ y`.
/// Everything else alacritty can write (window size `CSI 8;…t`, kitty keyboard `CSI ? n u`) is
/// not.
fn answerable(reply: &str) -> bool {
    let Some(body) = reply.strip_prefix("\x1b[") else {
        return false;
    };
    body.ends_with("$y") || body.ends_with('c') || body.ends_with('n') || body.ends_with('R')
}

/// A grid size for alacritty's constructors.
struct Size {
    cols: usize,
    rows: usize,
}

impl Size {
    fn of(cols: u16, rows: u16) -> Size {
        Size {
            cols: usize::from(cols),
            rows: usize::from(rows),
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    let cols = cols.clamp(MIN_COLS, MAX_COLS);
    let rows = rows.clamp(MIN_ROWS, MAX_ROWS);
    (cols, rows)
}

fn make_term(cols: u16, rows: u16, history: usize, queue: &Arc<Mutex<String>>) -> VtTerm {
    let config = Config {
        scrolling_history: history,
        kitty_keyboard: false,
        ..Config::default()
    };
    let listener = Replies {
        queue: Arc::clone(queue),
    };
    Term::new(config, &Size::of(cols, rows), listener)
}

/// The first value of a CSI parameter, `None` when absent or 0 (the ANSI default).
fn param(p: Option<&[u16]>) -> Option<usize> {
    let v = p?.first().copied()?;
    (v != 0).then_some(usize::from(v))
}

/// The scroll region, tracked the way alacritty tracks it (`set_scrolling_region`, reset on
/// resize, RIS and DECCOLM). `top` is the 0-based first line, `bottom` the exclusive end.
struct Margins {
    top: usize,
    bottom: usize,
    rows: usize,
}

impl Margins {
    fn full(rows: u16) -> Margins {
        let rows = usize::from(rows);
        Margins {
            top: 0,
            bottom: rows,
            rows,
        }
    }

    fn reset(&mut self) {
        self.top = 0;
        self.bottom = self.rows;
    }

    /// DECSTBM `CSI t ; b r`, with alacritty's defaults and clamps.
    fn set_region(&mut self, params: &Params) {
        let mut it = params.iter();
        let top = param(it.next()).unwrap_or(1);
        let bottom = param(it.next()).unwrap_or(self.rows);
        if top >= bottom {
            return;
        }
        self.top = (top - 1).min(self.rows);
        self.bottom = bottom.min(self.rows);
    }
}

impl Perform for Margins {
    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        match (action, intermediates) {
            ('r', []) => self.set_region(params),
            // DECCOLM (`?3h`/`?3l`) clears the scroll region in alacritty.
            ('h' | 'l', [b'?']) if params.iter().any(|p| p.first() == Some(&3)) => self.reset(),
            _ => {}
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], _ignore: bool, byte: u8) {
        if byte == b'c' && intermediates.is_empty() {
            self.reset();
        }
    }
}

/// Where an [`OscGuard`] is in the escape-sequence grammar: only what decides where an OSC string
/// starts and ends (vte enters one only on `ESC ]`, and any ESC moves it to the escape state).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum OscState {
    #[default]
    Ground,
    Esc,
    Osc,
    /// An oversized OSC string, dropped up to its terminator.
    Skip,
}

/// Bounds the OSC strings a `vte` parser sees (see [`OSC_CAP`]). Keep one per parser, in step
/// with it.
#[derive(Default)]
pub(crate) struct OscGuard {
    state: OscState,
    len: usize,
}

impl OscGuard {
    /// Pass `b` to `sink` in order, minus the tail of any OSC string longer than [`OSC_CAP`].
    pub(crate) fn feed(&mut self, b: &[u8], mut sink: impl FnMut(&[u8])) {
        let mut from = 0;
        for (i, &byte) in b.iter().enumerate() {
            match self.state {
                OscState::Ground => {
                    if byte == 0x1b {
                        self.state = OscState::Esc;
                    }
                }
                OscState::Esc => {
                    self.state = match byte {
                        b']' => {
                            self.len = 0;
                            OscState::Osc
                        }
                        0x00..=0x17 | 0x19 | 0x1b..=0x1f | 0x7f..=0xff => OscState::Esc,
                        _ => OscState::Ground,
                    };
                }
                OscState::Osc => match byte {
                    0x07 | 0x18 | 0x1a => self.state = OscState::Ground,
                    0x1b => self.state = OscState::Esc,
                    0x00..=0x06 | 0x08..=0x17 | 0x19 | 0x1c..=0x1f => {}
                    _ => {
                        self.len += 1;
                        if self.len > OSC_CAP {
                            sink(b.get(from..i).unwrap_or_default());
                            sink(CAN);
                            self.state = OscState::Skip;
                            from = i + 1;
                        }
                    }
                },
                OscState::Skip => match byte {
                    // BEL only ends the dropped string; CAN, SUB and ESC also act after it.
                    0x07 => {
                        self.state = OscState::Ground;
                        from = i + 1;
                    }
                    0x18 | 0x1a => {
                        self.state = OscState::Ground;
                        from = i;
                    }
                    0x1b => {
                        self.state = OscState::Esc;
                        from = i;
                    }
                    _ => from = i + 1,
                },
            }
        }
        if let Some(rest) = b.get(from..).filter(|r| !r.is_empty()) {
            sink(rest);
        }
    }
}

/// `ESC [ 25`: what Windows 10's built-in ConPTY sends to hide the cursor (`ESC [ 25 l`).
const PLAIN_25: &[u8] = b"\x1b[25";

/// Windows 10's built-in ConPTY hides the cursor with `CSI 25 l`: ANSI mode 25 (no `?`), which
/// alacritty ignores (as xterm.js does), so the model would keep showing a cursor the program hid
/// and every snapshot would say `visible`. This rewrites `ESC [ 25 l|h` to `ESC [ ? 25 l|h`
/// before the parsers see it (ANSI mode 25 means nothing to either). The ring keeps the bytes as
/// they came. A chunk that ends in a prefix of `ESC [ 25` keeps that prefix until the next chunk.
#[derive(Default)]
pub(crate) struct DectcemFix {
    held: Vec<u8>,
}

impl DectcemFix {
    /// `b` with every complete `ESC [ 25 l|h` rewritten (borrowed when there is nothing to do).
    pub(crate) fn feed<'a>(&mut self, b: &'a [u8]) -> Cow<'a, [u8]> {
        if self.held.is_empty() && !Self::touches(b) {
            return Cow::Borrowed(b);
        }
        let mut out = Vec::with_capacity(b.len() + PLAIN_25.len() + 2);
        for &byte in b {
            self.push(byte, &mut out);
        }
        Cow::Owned(out)
    }

    /// Could `b` hold the sequence, or end in a prefix of it?
    fn touches(b: &[u8]) -> bool {
        b.windows(PLAIN_25.len()).any(|w| w == PLAIN_25)
            || b.iter().rev().take(PLAIN_25.len()).any(|&c| c == 0x1b)
    }

    fn push(&mut self, byte: u8, out: &mut Vec<u8>) {
        if !self.held.is_empty() {
            if self.held.len() == PLAIN_25.len() {
                if byte == b'l' || byte == b'h' {
                    out.extend_from_slice(b"\x1b[?25");
                    out.push(byte);
                    self.held.clear();
                    return;
                }
            } else if PLAIN_25.get(self.held.len()) == Some(&byte) {
                self.held.push(byte);
                return;
            }
            out.append(&mut self.held);
        }
        if byte == 0x1b {
            self.held.push(byte);
        } else {
            out.push(byte);
        }
    }
}

/// Does `b` show or hide the cursor anywhere (DECTCEM, also ConPTY's `CSI 25 l`)?
pub(crate) fn has_dectcem(b: &[u8]) -> bool {
    b.windows(PLAIN_25.len()).any(|w| w == PLAIN_25) || b.windows(5).any(|w| w == b"\x1b[?25")
}

/// One session's VT model.
pub(crate) struct Vt {
    /// `None` while poisoned.
    term: Option<VtTerm>,
    parser: Processor<StdSyncHandler>,
    margins: Margins,
    margin_parser: Parser,
    /// Bounds the OSC strings both parsers see.
    guard: OscGuard,
    /// ConPTY's `CSI 25 l` → `CSI ? 25 l` before both parsers.
    dectcem: DectcemFix,
    queue: Arc<Mutex<String>>,
    cols: u16,
    rows: u16,
    history: usize,
    poisonings: u8,
    /// `--test-panic-vt`: the next `feed` panics inside the model.
    test_panic: bool,
}

impl Vt {
    /// A fresh model of `cols × rows` keeping `history` lines of scrollback.
    pub(crate) fn new(cols: u16, rows: u16, history: usize) -> Vt {
        let (cols, rows) = clamp_size(cols, rows);
        let queue = Arc::new(Mutex::new(String::new()));
        let term = make_term(cols, rows, history, &queue);
        Vt {
            term: Some(term),
            parser: Processor::<StdSyncHandler>::new(),
            margins: Margins::full(rows),
            margin_parser: Parser::new(),
            guard: OscGuard::default(),
            dectcem: DectcemFix::default(),
            queue,
            cols,
            rows,
            history,
            poisonings: 0,
            test_panic: false,
        }
    }

    /// Feed output bytes (valid UTF-8 from the session pipeline). A no-op while poisoned.
    pub(crate) fn feed(&mut self, b: &[u8]) {
        let Some(term) = self.term.as_mut() else {
            return;
        };
        let parser = &mut self.parser;
        let margin_parser = &mut self.margin_parser;
        let margins = &mut self.margins;
        let guard = &mut self.guard;
        let b = self.dectcem.feed(b);
        let test_panic = std::mem::take(&mut self.test_panic);
        let fed = catch_unwind(AssertUnwindSafe(|| {
            if test_panic {
                resume_unwind(Box::new("test-panic-vt"));
            }
            guard.feed(&b, |part| {
                parser.advance(term, part);
                margin_parser.advance(margins, part);
            });
        }));
        if fed.is_err() {
            self.poison();
        }
    }

    /// Resize (alacritty reflows). Pending synchronized-update bytes are applied first, at the
    /// old size, as alacritty's own event loop would have done.
    pub(crate) fn resize(&mut self, c: u16, r: u16) {
        let (cols, rows) = clamp_size(c, r);
        if cols == self.cols && rows == self.rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        let Some(term) = self.term.as_mut() else {
            self.margins = Margins::full(rows);
            return;
        };
        let parser = &mut self.parser;
        let resized = catch_unwind(AssertUnwindSafe(|| {
            parser.stop_sync(term);
            term.resize(Size::of(cols, rows));
        }));
        if resized.is_ok() {
            self.margins = Margins::full(rows);
        } else {
            self.poison();
        }
    }

    /// Release a DEC 2026 synchronized update whose 150 ms deadline has passed. Called from the
    /// session's coalescer tick, also when no more bytes arrive.
    pub(crate) fn tick(&mut self, now: Instant) {
        let Some(term) = self.term.as_mut() else {
            return;
        };
        let deadline = self.parser.sync_timeout().sync_timeout();
        if !deadline.is_some_and(|at| now >= at) {
            return;
        }
        let parser = &mut self.parser;
        let stopped = catch_unwind(AssertUnwindSafe(|| parser.stop_sync(term)));
        if stopped.is_err() {
            self.poison();
        }
    }

    /// Is the model poisoned (serve `raw`)?
    pub(crate) fn poisoned(&self) -> bool {
        self.term.is_none()
    }

    /// The snapshot of §3.4: at most `max_lines` history lines plus the screen and at most
    /// `max_bytes` of `vt`. `None` while poisoned, on a panic (which poisons), or when even the
    /// screen alone does not fit.
    pub(crate) fn snapshot(
        &mut self,
        max_lines: usize,
        max_bytes: usize,
    ) -> Option<tp_ipc::proto::Snapshot> {
        let term = self.term.as_mut()?;
        let parser = &mut self.parser;
        let margins = (self.margins.top, self.margins.bottom);
        let taken = catch_unwind(AssertUnwindSafe(|| {
            // Without this, up to 150 ms of buffered bytes would be missing and the snapshot
            // would lag `seq`.
            parser.stop_sync(term);
            snapshot::serialize(term, margins, max_lines, max_bytes)
        }));
        match taken {
            Ok(snap) => snap,
            Err(_) => {
                self.poison();
                None
            }
        }
    }

    /// Rebuild a poisoned model from the session's ring (best effort, under `catch_unwind`).
    /// Returns whether the model is healthy afterwards. Replies to queries found in the replayed
    /// bytes are discarded: they were answered (or not) when the bytes were live.
    pub(crate) fn rebuild(&mut self, ring: &[u8]) -> bool {
        if self.term.is_some() {
            return true;
        }
        if self.poisonings >= MAX_POISONINGS {
            return false;
        }
        let (cols, rows, history) = (self.cols, self.rows, self.history);
        let queue = Arc::clone(&self.queue);
        let mut dectcem = DectcemFix::default();
        let ring = dectcem.feed(ring);
        let built = catch_unwind(AssertUnwindSafe(|| {
            let mut term = make_term(cols, rows, history, &queue);
            let mut parser = Processor::<StdSyncHandler>::new();
            let mut margin_parser = Parser::new();
            let mut margins = Margins::full(rows);
            let mut guard = OscGuard::default();
            guard.feed(&ring, |part| {
                parser.advance(&mut term, part);
                margin_parser.advance(&mut margins, part);
            });
            (term, parser, margin_parser, margins, guard)
        }));
        self.discard_replies();
        match built {
            Ok((term, parser, margin_parser, margins, guard)) => {
                self.term = Some(term);
                self.parser = parser;
                self.margin_parser = margin_parser;
                self.margins = margins;
                self.guard = guard;
                self.dectcem = dectcem;
                true
            }
            Err(_) => {
                self.poisonings = self.poisonings.saturating_add(1);
                false
            }
        }
    }

    /// The replies the model produced since the last call (DA1, DA2, DSR 5/6, DECRQM only).
    /// The session writes them to the PTY only while no viewer can answer (§4.6) and drops them
    /// otherwise; after replaying old output (a load, an adopt seed) it must drop them too.
    pub(crate) fn take_replies(&self) -> String {
        let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *queue)
    }

    /// `--test-panic-vt <sid>`: make the next `feed` panic inside the model.
    pub(crate) fn set_test_panic(&mut self) {
        self.test_panic = true;
    }

    fn discard_replies(&self) {
        self.queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn poison(&mut self) {
        self.term = None;
        self.parser = Processor::<StdSyncHandler>::new();
        self.margin_parser = Parser::new();
        self.margins = Margins::full(self.rows);
        self.guard = OscGuard::default();
        self.poisonings = self.poisonings.saturating_add(1);
        self.discard_replies();
    }

    #[cfg(test)]
    pub(crate) fn term(&self) -> Option<&VtTerm> {
        self.term.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn margins(&self) -> (usize, usize) {
        (self.margins.top, self.margins.bottom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alacritty_terminal::index::{Column, Line};

    fn first_cells(vt: &Vt, n: usize) -> String {
        let term = vt.term().unwrap();
        (0..n).map(|c| term.grid()[Line(0)][Column(c)].c).collect()
    }

    #[test]
    fn answers_only_da_dsr_cpr_decrqm() {
        let mut vt = Vt::new(80, 24, HISTORY_LINES);
        vt.feed(b"ab\x1b[c");
        assert_eq!(vt.take_replies(), "\x1b[?6c");
        vt.feed(b"\x1b[>c");
        let da2 = vt.take_replies();
        assert!(
            da2.starts_with("\x1b[>0;") && da2.ends_with(";1c"),
            "{da2:?}"
        );
        vt.feed(b"\x1b[5n\x1b[6n");
        assert_eq!(vt.take_replies(), "\x1b[0n\x1b[1;3R");
        vt.feed(b"\x1b[?2004h\x1b[?2004$p\x1b[4$p");
        assert_eq!(vt.take_replies(), "\x1b[?2004;1$y\x1b[4;2$y");
        // OSC 10/11/12 colour queries, the window size and kitty keyboard: never answered.
        vt.feed(b"\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]12;?\x07\x1b[18t\x1b[14t\x1b[?u");
        assert_eq!(vt.take_replies(), "");
    }

    #[test]
    fn reply_queue_is_capped() {
        let mut vt = Vt::new(80, 24, HISTORY_LINES);
        vt.feed("\x1b[5n".repeat(5000).as_bytes());
        let replies = vt.take_replies();
        assert!(replies.len() <= REPLY_CAP);
        assert!(replies.starts_with("\x1b[0n"));
        assert_eq!(vt.take_replies(), "");
    }

    #[test]
    fn margins_follow_alacritty_rules() {
        let mut vt = Vt::new(80, 24, HISTORY_LINES);
        assert_eq!(vt.margins(), (0, 24));
        vt.feed(b"\x1b[5;20r");
        assert_eq!(vt.margins(), (4, 20));
        vt.feed(b"\x1b[10;5r"); // top >= bottom: ignored
        assert_eq!(vt.margins(), (4, 20));
        vt.feed(b"\x1b[0;0r"); // defaults: the full screen
        assert_eq!(vt.margins(), (0, 24));
        vt.feed(b"\x1b[3r"); // bottom defaults to the last line
        assert_eq!(vt.margins(), (2, 24));
        vt.feed(b"\x1b[2;200r"); // clamped
        assert_eq!(vt.margins(), (1, 24));
        vt.feed(b"\x1bc");
        assert_eq!(vt.margins(), (0, 24));
        vt.feed(b"\x1b[5;9r\x1b[?3l");
        assert_eq!(vt.margins(), (0, 24));
        vt.feed(b"\x1b[5;9r");
        vt.resize(80, 24); // same size: alacritty keeps the region
        assert_eq!(vt.margins(), (4, 9));
        vt.resize(100, 30);
        assert_eq!(vt.margins(), (0, 30));
    }

    #[test]
    fn sync_update_is_released_by_tick() {
        let mut vt = Vt::new(20, 4, HISTORY_LINES);
        vt.feed(b"\x1b[?2026hsynced");
        assert_eq!(first_cells(&vt, 6), "      ", "held in the block");
        vt.tick(Instant::now());
        assert_eq!(first_cells(&vt, 6), "      ", "not due yet");
        vt.tick(Instant::now() + std::time::Duration::from_millis(200));
        assert_eq!(first_cells(&vt, 6), "synced");
    }

    fn guarded(chunks: &[&[u8]]) -> Vec<u8> {
        let mut guard = OscGuard::default();
        let mut seen = Vec::new();
        for chunk in chunks {
            guard.feed(chunk, |part| seen.extend_from_slice(part));
        }
        seen
    }

    #[test]
    fn osc_guard_cuts_only_oversized_strings() {
        let plain: &[u8] = b"a\x1b]0;title\x07b\x1b[31mc\x1b]8;;x\x1b\\d\x1b\x1b]2;t\x07";
        assert_eq!(guarded(&[plain]), plain);
        let body = vec![b'y'; OSC_CAP + 10];
        let (head, tail) = body.split_at(OSC_CAP / 2);
        // "0;" and OSC_CAP - 2 bytes of the body pass, then CAN; the rest and the BEL are dropped.
        let out = guarded(&[b"\x1b]0;", head, tail, b"\x07after"]);
        assert_eq!(out.len(), 4 + (OSC_CAP - 2) + 1 + 5);
        assert!(out.starts_with(b"\x1b]0;yyy"));
        assert!(out.ends_with(b"y\x18after"));
        // ESC (here the start of ST) ends the dropped string and still reaches the parser.
        let out = guarded(&[b"\x1b]2;", &body[..], b"\x1b\\z"]);
        assert!(out.ends_with(b"y\x18\x1b\\z"));
    }

    #[test]
    fn an_unterminated_osc_does_not_grow_or_print() {
        let mut vt = Vt::new(20, 3, HISTORY_LINES);
        vt.feed(b"\x1b]0;");
        vt.feed(&vec![b'y'; OSC_CAP * 2]);
        vt.feed(b"\x07ok");
        assert_eq!(first_cells(&vt, 3), "ok ");
        assert!(!vt.poisoned());
    }

    #[test]
    fn sizes_are_clamped() {
        let vt = Vt::new(0, 0, 10);
        let term = vt.term().unwrap();
        assert_eq!((term.columns(), term.screen_lines()), (2, 1));
        let vt = Vt::new(60_000, 60_000, 10);
        let term = vt.term().unwrap();
        assert_eq!((term.columns(), term.screen_lines()), (1000, 1000));
    }

    #[test]
    fn conpty_plain_25l_hides_the_cursor() {
        use alacritty_terminal::term::TermMode;
        let shown = |vt: &Vt| vt.term().unwrap().mode().contains(TermMode::SHOW_CURSOR);
        let mut vt = Vt::new(80, 24, HISTORY_LINES);
        assert!(shown(&vt));
        vt.feed(b"\x1b[?25h\x1b[25lframe");
        assert!(!shown(&vt), "CSI 25 l");
        vt.feed(b"\x1b[?25h");
        assert!(shown(&vt));
        // Split across chunks.
        vt.feed(b"x\x1b[2");
        vt.feed(b"5");
        assert!(shown(&vt));
        vt.feed(b"ly");
        assert!(!shown(&vt), "split CSI 25 l");
        // A rebuilt model reads the ring the same way.
        vt.set_test_panic();
        vt.feed(b"x");
        assert!(vt.rebuild(b"\x1b[?25h\x1b[25l"));
        assert!(!shown(&vt), "rebuilt");
    }

    #[test]
    fn dectcem_fix_rewrites_only_csi_25() {
        let mut f = DectcemFix::default();
        assert_eq!(
            &*f.feed(b"\x1b[2J\x1b[?25l\x1b[250m"),
            b"\x1b[2J\x1b[?25l\x1b[250m"
        );
        assert_eq!(&*f.feed(b"a\x1b["), b"a");
        assert_eq!(&*f.feed(b"1mb"), b"\x1b[1mb");
        assert_eq!(&*f.feed(b"\x1b[25h\x1b[25lz"), b"\x1b[?25h\x1b[?25lz");
        assert_eq!(&*f.feed(b"\x1b\x1b[25"), b"\x1b");
        assert_eq!(&*f.feed(b"l"), b"\x1b[?25l");
        assert!(matches!(f.feed(b"plain"), Cow::Borrowed(_)));
        assert!(has_dectcem(b"a\x1b[25lb"));
        assert!(has_dectcem(b"a\x1b[?25h"));
        assert!(!has_dectcem(b"\x1b[4;10Hword"));
    }

    #[test]
    fn poisoning_and_rebuild() {
        let mut vt = Vt::new(40, 5, HISTORY_LINES);
        vt.feed(b"before\r\n");
        vt.set_test_panic();
        vt.feed(b"boom");
        assert!(vt.poisoned());
        assert!(vt.snapshot(HISTORY_LINES, 1 << 20).is_none());
        vt.feed(b"ignored while poisoned");
        vt.resize(50, 6);
        assert!(vt.rebuild(b"from the ring\r\n\x1b[c"));
        assert!(!vt.poisoned());
        assert_eq!(vt.take_replies(), "", "replayed queries");
        let snap = vt.snapshot(HISTORY_LINES, 1 << 20).unwrap();
        assert!(snap.vt.contains("from the ring"));
        assert_eq!((snap.cols, snap.rows), (50, 6));
        // Two more poisonings (three in all): the session stays raw.
        vt.set_test_panic();
        vt.feed(b"x");
        assert!(vt.rebuild(b"again"));
        vt.set_test_panic();
        vt.feed(b"x");
        assert!(vt.poisoned());
        assert!(!vt.rebuild(b"no more"));
        assert!(vt.poisoned());
    }
}
