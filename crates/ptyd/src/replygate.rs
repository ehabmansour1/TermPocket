//! Terminal replies that reach a bundled ConPTY once (§4.6).
//!
//! The ConPTY built into Windows 10 answers a program's queries itself. The bundled one
//! (`conpty.dll` + `OpenConsole.exe`, pty_win.rs) passes them on to the terminal, and after
//! every resize asks the terminal where its cursor is (`CSI 6 n`). Every xterm.js that shows the
//! session answers, ptyd's VT model answers while nobody watches, and a delta or raw replay that
//! holds an old query is answered again. A reply ConPTY no longer waits for goes to the program
//! as typed input (`^[[3;1R` at the prompt).
//!
//! The gate counts the queries in the output and lets through at most that many replies of each
//! kind, each within [`OWED_FOR`] of its query; any other reply is dropped. `CSI 1 ; m R` (m from
//! 2 to 16) is also F3 with modifiers (xterm.js): unasked, it is dropped only within
//! [`CPR_GRACE`] of a CPR query. ConPTY takes an unasked CPR for F3 (cmd.exe retypes its last
//! command), so a row-1 answer from a replay must not pass as a key.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::borrow::Cow;
use std::time::{Duration, Instant};

/// A reply is let through this long after its query at most.
const OWED_FOR: Duration = Duration::from_secs(10);
/// An unasked `CSI 1 ; m R` this soon after a CPR query is a late CPR, not F3.
const CPR_GRACE: Duration = Duration::from_secs(5);
/// Queries of one kind counted at most (a program that floods queries nobody answers).
const OWED_MAX: u32 = 16;
/// Escape sequences longer than this are neither queries nor replies.
const SEQ_MAX: usize = 64;

/// What a query asks and its reply answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// DA1 `CSI c` → `CSI ? … c`.
    Da1,
    /// DA2 `CSI > c` → `CSI > … c`.
    Da2,
    /// DSR `CSI 5 n` → `CSI 0 n`.
    Status,
    /// CPR `CSI 6 n` (`CSI ? 6 n`) → `CSI r ; c R` (`CSI ? r ; c R`).
    Cpr,
    /// DECRQM `CSI [?] n $ p` → `CSI [?] n ; s $ y`.
    Mode,
    /// OSC 10/11/12 `?` → `OSC 1x ; rgb:… ST`.
    Color,
}

const KINDS: usize = 6;

impl Kind {
    fn index(self) -> usize {
        match self {
            Kind::Da1 => 0,
            Kind::Da2 => 1,
            Kind::Status => 2,
            Kind::Cpr => 3,
            Kind::Mode => 4,
            Kind::Color => 5,
        }
    }
}

/// Where the output scanner is in the escape-sequence grammar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum St {
    #[default]
    Ground,
    Esc,
    Csi,
    Osc,
    OscEsc,
}

/// The queries of one session's output, and the replies its input may still carry.
#[derive(Debug, Default)]
pub(crate) struct ReplyGate {
    owed: [u32; KINDS],
    asked: [Option<Instant>; KINDS],
    st: St,
    seq: Vec<u8>,
    long: bool,
}

impl ReplyGate {
    pub(crate) fn new() -> ReplyGate {
        ReplyGate::default()
    }

    /// Counts the queries in a chunk of output (a sequence may span chunks).
    pub(crate) fn on_output(&mut self, b: &[u8], now: Instant) {
        for &c in b {
            self.step(c, now);
        }
    }

    fn step(&mut self, c: u8, now: Instant) {
        match self.st {
            St::Ground => {
                if c == 0x1b {
                    self.st = St::Esc;
                }
            }
            St::Esc => self.esc(c),
            St::Csi => match c {
                0x20..=0x3f => self.keep(c),
                0x40..=0x7e => {
                    self.keep(c);
                    self.st = St::Ground;
                    if !self.long {
                        let kind = csi_query(&self.seq);
                        self.asked_for(kind, now);
                    }
                }
                0x1b => self.st = St::Esc,
                0x18 | 0x1a => self.st = St::Ground,
                _ => {}
            },
            St::Osc => match c {
                0x07 => self.osc_end(now),
                0x1b => self.st = St::OscEsc,
                0x18 | 0x1a => self.st = St::Ground,
                _ => self.keep(c),
            },
            St::OscEsc => {
                self.osc_end(now);
                // ESC \ ends the string; any other ESC ends it and starts a sequence of its own.
                if c != b'\\' {
                    self.esc(c);
                }
            }
        }
    }

    fn esc(&mut self, c: u8) {
        self.seq.clear();
        self.long = false;
        self.st = match c {
            b'[' => St::Csi,
            b']' => St::Osc,
            0x1b => St::Esc,
            _ => St::Ground,
        };
    }

    fn keep(&mut self, c: u8) {
        if self.seq.len() < SEQ_MAX {
            self.seq.push(c);
        } else {
            self.long = true;
        }
    }

    fn osc_end(&mut self, now: Instant) {
        self.st = St::Ground;
        if !self.long {
            let color = matches!(self.seq.as_slice(), b"10;?" | b"11;?" | b"12;?");
            self.asked_for(color.then_some(Kind::Color), now);
        }
    }

    fn asked_for(&mut self, kind: Option<Kind>, now: Instant) {
        let Some(kind) = kind else {
            return;
        };
        let i = kind.index();
        self.expire(i, now);
        self.owed[i] = (self.owed[i] + 1).min(OWED_MAX);
        self.asked[i] = Some(now);
    }

    /// Forgets the queries of kind `i` asked more than [`OWED_FOR`] ago.
    fn expire(&mut self, i: usize, now: Instant) {
        let stale = |t: Instant| now.duration_since(t) > OWED_FOR;
        if self.asked[i].is_none_or(stale) {
            self.owed[i] = 0;
        }
    }

    /// `d` without the replies nothing asked for (borrowed when nothing was dropped).
    pub(crate) fn filter_input<'a>(&mut self, d: &'a str, now: Instant) -> Cow<'a, str> {
        let b = d.as_bytes();
        if !b.contains(&0x1b) {
            return Cow::Borrowed(d);
        }
        let mut out: Vec<u8> = Vec::new();
        let mut copied = 0;
        let mut i = 0;
        while i < b.len() {
            if b.get(i) != Some(&0x1b) {
                i += 1;
                continue;
            }
            let rest = b.get(i..).unwrap_or_default();
            let Some((len, kind, maybe_key)) = reply_at(rest) else {
                i += 1;
                continue;
            };
            if !self.pass(kind, maybe_key, now) {
                let kept = b.get(copied..i).unwrap_or_default();
                out.extend_from_slice(kept);
                copied = i + len;
            }
            i += len;
        }
        if copied == 0 {
            return Cow::Borrowed(d);
        }
        let tail = b.get(copied..).unwrap_or_default();
        out.extend_from_slice(tail);
        // Whole ASCII sequences were cut out of valid UTF-8: still valid.
        Cow::Owned(String::from_utf8_lossy(&out).into_owned())
    }

    /// Takes one reply of `kind` against a query; false: drop it.
    fn pass(&mut self, kind: Kind, maybe_key: bool, now: Instant) -> bool {
        let i = kind.index();
        self.expire(i, now);
        if self.owed[i] > 0 {
            self.owed[i] -= 1;
            return true;
        }
        let since = self.asked[i].map(|t| now.duration_since(t));
        let recent = since.is_some_and(|d| d <= CPR_GRACE);
        maybe_key && !recent
    }
}

/// The query a CSI sequence (parameters, intermediates and final byte) makes, if any.
fn csi_query(body: &[u8]) -> Option<Kind> {
    match body {
        b"c" | b"0c" => Some(Kind::Da1),
        b">c" | b">0c" => Some(Kind::Da2),
        b"5n" => Some(Kind::Status),
        b"6n" | b"?6n" => Some(Kind::Cpr),
        _ if body.ends_with(b"$p") => Some(Kind::Mode),
        _ => None,
    }
}

/// F3 with modifiers as xterm.js sends it: `CSI 1 ; m R`, m from 2 to 16 (any other
/// `CSI r ; c R` is a CPR).
fn f3_key(params: &[u8]) -> bool {
    let Some(m) = params.strip_prefix(b"1;") else {
        return false;
    };
    let m = std::str::from_utf8(m)
        .ok()
        .and_then(|m| m.parse::<u8>().ok());
    m.is_some_and(|m| (2..=16).contains(&m))
}

fn digits_and_semicolons(b: &[u8]) -> bool {
    !b.is_empty() && b.iter().all(|c| c.is_ascii_digit() || *c == b';')
}

/// The index of the first byte of `s` (within [`SEQ_MAX`]) for which `stop` holds.
fn find(s: &[u8], stop: impl Fn(u8) -> bool) -> Option<usize> {
    s.iter().take(SEQ_MAX).position(|c| stop(*c))
}

/// The reply that starts `s` (at an ESC): `(length, kind, could also be a key)`.
fn reply_at(s: &[u8]) -> Option<(usize, Kind, bool)> {
    match s.get(1)? {
        b'[' => {
            let rest = s.get(2..)?;
            let end = find(rest, |c| !(0x20..=0x3f).contains(&c))?;
            let fin = *rest.get(end)?;
            let params = rest.get(..end)?;
            let len = end + 3;
            let kind = match (fin, params) {
                (b'c', [b'?', p @ ..]) if digits_and_semicolons(p) => Kind::Da1,
                (b'c', [b'>', p @ ..]) if digits_and_semicolons(p) => Kind::Da2,
                (b'n', b"0" | b"3") => Kind::Status,
                (b'R', [b'?', p @ ..]) if digits_and_semicolons(p) => Kind::Cpr,
                (b'R', p) if digits_and_semicolons(p) => {
                    return Some((len, Kind::Cpr, f3_key(p)));
                }
                (b'y', p) if p.ends_with(b"$") => Kind::Mode,
                _ => return None,
            };
            Some((len, kind, false))
        }
        b']' => {
            let rest = s.get(2..)?;
            let head = rest.get(..3).unwrap_or_default();
            let rgb = rest.get(3..).unwrap_or_default().starts_with(b"rgb:");
            if !rgb || !matches!(head, b"10;" | b"11;" | b"12;") {
                return None;
            }
            let end = find(rest, |c| c == 0x07 || c == 0x1b)?;
            let term = match rest.get(end)? {
                0x07 => 1,
                _ if rest.get(end + 1) == Some(&b'\\') => 2,
                _ => return None,
            };
            Some((end + 2 + term, Kind::Color, false))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct T {
        g: ReplyGate,
        now: Instant,
    }

    impl T {
        fn new() -> T {
            T {
                g: ReplyGate::new(),
                now: Instant::now(),
            }
        }

        fn out(&mut self, s: &str) {
            self.g.on_output(s.as_bytes(), self.now);
        }

        fn inp(&mut self, d: &str) -> String {
            self.g.filter_input(d, self.now).into_owned()
        }
    }

    #[test]
    fn one_reply_per_query() {
        let mut t = T::new();
        t.out("text\x1b[6n");
        assert_eq!(t.inp("\x1b[3;1R"), "\x1b[3;1R");
        // A second viewer's answer to the same query.
        assert_eq!(t.inp("\x1b[3;1R"), "");
        t.out("\x1b[c\x1b[>c");
        let both = "\x1b[?1;2c\x1b[>0;276;0c";
        assert_eq!(t.inp(both), both);
        assert_eq!(t.inp("a\x1b[?1;2cb\x1b[>0;276;0cc"), "abc");
    }

    #[test]
    fn unasked_replies_are_dropped_and_keys_kept() {
        let mut t = T::new();
        assert_eq!(t.inp("\x1b[?6c"), "");
        assert_eq!(t.inp("\x1b[0n"), "");
        assert_eq!(t.inp("\x1b[?2004;1$y"), "");
        assert_eq!(t.inp("\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\"), "");
        assert_eq!(t.inp("\x1b[5;12R"), "");
        // Row-1 CPRs that no xterm.js key sends (a replayed answer).
        assert_eq!(t.inp("\x1b[1;1R"), "");
        assert_eq!(t.inp("\x1b[1;40R"), "");
        // F3 with Ctrl, arrows, plain text.
        assert_eq!(t.inp("\x1b[1;5R"), "\x1b[1;5R");
        assert_eq!(t.inp("\x1b[A\x1b[1;5Cx"), "\x1b[A\x1b[1;5Cx");
        assert_eq!(t.inp("ls\r"), "ls\r");
        // Unasked right after a CPR query: a late CPR, not F3.
        t.out("\x1b[6n");
        assert_eq!(t.inp("\x1b[1;5R"), "\x1b[1;5R");
        assert_eq!(t.inp("\x1b[1;5R"), "");
    }

    #[test]
    fn queries_span_chunks_and_expire() {
        let mut t = T::new();
        for part in ["a\x1b", "[6", "n\x1b]11", ";?\x1b", "\\b"] {
            t.out(part);
        }
        assert_eq!(t.inp("\x1b[2;2R"), "\x1b[2;2R");
        let color = "\x1b]11;rgb:0000/0000/0000\x07";
        assert_eq!(t.inp(color), color);
        t.out("\x1b[c");
        t.now += OWED_FOR + Duration::from_secs(1);
        assert_eq!(t.inp("\x1b[?1;2c"), "");
    }

    #[test]
    fn decrqm_and_status() {
        let mut t = T::new();
        t.out("\x1b[?2004$p\x1b[5n\x1b[0c");
        assert_eq!(t.inp("\x1b[?2004;2$y"), "\x1b[?2004;2$y");
        assert_eq!(t.inp("\x1b[0n"), "\x1b[0n");
        assert_eq!(t.inp("\x1b[?61;4c"), "\x1b[?61;4c");
        assert_eq!(t.inp("\x1b[?61;4c"), "");
    }

    #[test]
    fn other_sequences_are_no_queries() {
        let mut t = T::new();
        t.out("\x1b[?25l\x1b[2J\x1b]0;title\x07\x1b[1;1H\x1b[0m");
        assert_eq!(t.g.owed, [0; KINDS]);
        assert_eq!(t.inp("\x1b[?1;2c"), "");
    }
}
