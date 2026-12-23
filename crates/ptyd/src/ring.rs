//! The output stream of a session: UTF-8 decoding of PTY reads, and the in-memory ring.
//!
//! `seq` is a position in the decoded UTF-8 stream, counted from creation. The ring keeps the
//! last 1 MiB as chunks of valid UTF-8, each tagged with the seq of its first byte; a jump in
//! seq (an unclean end, a paused log writer) shows up as a chunk that does not start where the
//! previous one ended, and no delta ever spans it.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::VecDeque;

/// The ring keeps this many bytes.
pub(crate) const RING_CAP: usize = 1024 * 1024;
/// Chunks grow by appending until they reach this size.
const CHUNK_MAX: usize = 64 * 1024;

/// Decodes PTY reads into valid UTF-8, carrying a partial character (≤ 3 bytes) to the next read.
/// Invalid bytes become U+FFFD.
#[derive(Default)]
pub(crate) struct Utf8Stream {
    carry: Vec<u8>,
}

impl Utf8Stream {
    pub(crate) fn new() -> Utf8Stream {
        Utf8Stream::default()
    }

    /// The valid text of `carry + bytes`; an incomplete trailing character is kept back.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> String {
        let mut input = std::mem::take(&mut self.carry);
        input.extend_from_slice(bytes);
        let mut out = String::with_capacity(input.len());
        let mut rest: &[u8] = &input;
        loop {
            match std::str::from_utf8(rest) {
                Ok(s) => {
                    out.push_str(s);
                    break;
                }
                Err(e) => {
                    let (good, bad) = rest.split_at(e.valid_up_to());
                    out.push_str(std::str::from_utf8(good).unwrap_or_default());
                    match e.error_len() {
                        Some(n) => {
                            out.push('\u{fffd}');
                            rest = bad.get(n..).unwrap_or_default();
                        }
                        None => {
                            self.carry = bad.to_vec();
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// At EOF: a dangling partial character becomes U+FFFD.
    pub(crate) fn finish(&mut self) -> String {
        if self.carry.is_empty() {
            return String::new();
        }
        self.carry.clear();
        "\u{fffd}".to_string()
    }
}

/// The smallest index ≥ `i` that is a character boundary of `s`.
pub(crate) fn ceil_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// The last `max` bytes of `s`, cut forward to a character boundary.
pub(crate) fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let start = ceil_boundary(s, s.len() - max);
    s.get(start..).unwrap_or_default()
}

struct Chunk {
    start: u64,
    text: String,
}

impl Chunk {
    fn end(&self) -> u64 {
        self.start + self.text.len() as u64
    }
}

/// The last [`RING_CAP`] bytes of output.
pub(crate) struct Ring {
    chunks: VecDeque<Chunk>,
    bytes: usize,
    cap: usize,
    /// The seq after the last byte (also correct when the ring is empty).
    end: u64,
    /// No delta may start before this seq (the latest jump).
    no_delta_before: u64,
}

impl Ring {
    pub(crate) fn new(seq: u64) -> Ring {
        Ring::with_cap(seq, RING_CAP)
    }

    pub(crate) fn with_cap(seq: u64, cap: usize) -> Ring {
        Ring {
            chunks: VecDeque::new(),
            bytes: 0,
            cap: cap.max(1),
            end: seq,
            no_delta_before: seq,
        }
    }

    /// The seq after the last byte.
    pub(crate) fn end(&self) -> u64 {
        self.end
    }

    /// The seq of the first byte held.
    pub(crate) fn start(&self) -> u64 {
        self.chunks.front().map(|c| c.start).unwrap_or(self.end)
    }

    /// Moves the end forward without bytes (D7: a jump after an unclean end). No delta crosses it.
    pub(crate) fn jump_to(&mut self, seq: u64) {
        if seq > self.end {
            self.end = seq;
            self.no_delta_before = seq;
        }
    }

    /// Appends `text` at seq `start` (normally the current end; a later start is a jump).
    pub(crate) fn push_at(&mut self, start: u64, text: &str) {
        if text.is_empty() {
            self.jump_to(start);
            return;
        }
        if start != self.end {
            self.jump_to(start);
        }
        let start = self.end;
        let joined = match self.chunks.back_mut() {
            Some(last) if last.end() == start && last.text.len() + text.len() <= CHUNK_MAX => {
                last.text.push_str(text);
                true
            }
            _ => false,
        };
        if !joined {
            self.chunks.push_back(Chunk {
                start,
                text: text.to_string(),
            });
        }
        self.bytes += text.len();
        self.end = start + text.len() as u64;
        self.trim();
    }

    /// Appends at the current end.
    pub(crate) fn push(&mut self, text: &str) {
        let at = self.end;
        self.push_at(at, text);
    }

    fn trim(&mut self) {
        while self.bytes > self.cap {
            let excess = self.bytes - self.cap;
            let Some(first) = self.chunks.front_mut() else {
                return;
            };
            if first.text.len() <= excess {
                self.bytes -= first.text.len();
                self.chunks.pop_front();
                continue;
            }
            let cut = ceil_boundary(&first.text, excess);
            let kept = first.text.split_off(cut);
            first.text = kept;
            first.start += cut as u64;
            self.bytes -= cut;
        }
    }

    /// Everything held, in order (gaps are simply skipped).
    pub(crate) fn text(&self) -> String {
        let mut out = String::with_capacity(self.bytes);
        for c in &self.chunks {
            out.push_str(&c.text);
        }
        out
    }

    /// The v1 `buffer`: the last `max` bytes, cut at a character boundary.
    pub(crate) fn last_bytes(&self, max: usize) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let mut need = max;
        for c in self.chunks.iter().rev() {
            if need == 0 {
                break;
            }
            let part = tail(&c.text, need);
            need -= part.len();
            parts.push(part);
            if part.len() < c.text.len() {
                break;
            }
        }
        let mut out = String::with_capacity(max.min(self.bytes));
        for p in parts.iter().rev() {
            out.push_str(p);
        }
        out
    }

    /// The bytes `(since, end]` when they are all held, contiguous (no jump) and `since` is on a
    /// character boundary; `Some("")` when `since == end`.
    pub(crate) fn delta(&self, since: u64) -> Option<String> {
        if since == self.end {
            return Some(String::new());
        }
        if since > self.end || since < self.start() || since < self.no_delta_before {
            return None;
        }
        let mut out = String::new();
        let mut started = false;
        let mut expect = since;
        for c in &self.chunks {
            if c.end() <= since {
                continue;
            }
            if !started {
                if c.start > since {
                    return None;
                }
                let off = usize::try_from(since - c.start).ok()?;
                if !c.text.is_char_boundary(off) {
                    return None;
                }
                out.push_str(c.text.get(off..)?);
                started = true;
            } else {
                if c.start != expect {
                    return None;
                }
                out.push_str(&c.text);
            }
            expect = c.end();
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_multibyte_and_invalid_bytes() {
        let mut u = Utf8Stream::new();
        let euro = "€".as_bytes(); // e2 82 ac
        assert_eq!(u.feed(&euro[..1]), "");
        assert_eq!(u.feed(&euro[1..2]), "");
        assert_eq!(u.feed(&[euro[2], b'a']), "€a");
        assert_eq!(u.feed(&[0xff, b'b']), "\u{fffd}b");
        assert_eq!(u.feed(&[0xe2, 0x28, 0xa1]), "\u{fffd}(\u{fffd}");
        assert_eq!(u.feed(&euro[..2]), "");
        assert_eq!(u.finish(), "\u{fffd}");
        assert_eq!(u.finish(), "");
    }

    #[test]
    fn seq_arithmetic_and_trim_boundary() {
        let mut r = Ring::with_cap(10, 8);
        r.push("abc");
        assert_eq!((r.start(), r.end()), (10, 13));
        r.push("€€"); // 6 bytes, total 9 > 8: the cut lands inside the first chunk
        assert_eq!(r.end(), 19);
        assert!(r.text().len() <= 8);
        assert_eq!(r.text(), "bc€€");
        assert_eq!(r.start(), 11);
        r.push("é"); // 2 bytes: total 10 → cut 2 → "€€é" would need a cut inside "€"
        let text = r.text();
        assert!(text.len() <= 8);
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
        assert_eq!(r.end() - r.start(), text.len() as u64);
    }

    #[test]
    fn buffer_is_cut_at_a_character_boundary() {
        let mut r = Ring::new(0);
        let unit = "é".repeat(100_000); // 200 000 bytes
        r.push(&unit);
        r.push(&unit);
        let b = r.last_bytes(262_144);
        assert!(b.len() <= 262_144);
        assert_eq!(b.len(), 262_144); // even byte count fits exactly
        r.push("x");
        let b = r.last_bytes(262_144);
        assert_eq!(b.len(), 262_143);
        assert!(b.ends_with('x'));
    }

    #[test]
    fn deltas() {
        let mut r = Ring::new(100);
        r.push("hello ");
        r.push("wörld");
        assert_eq!(r.delta(100).as_deref(), Some("hello wörld"));
        assert_eq!(r.delta(106).as_deref(), Some("wörld"));
        assert_eq!(r.delta(r.end()).as_deref(), Some(""));
        assert_eq!(r.delta(108), None); // inside "ö"
        assert_eq!(r.delta(99), None);
        assert_eq!(r.delta(r.end() + 1), None);
        let before = r.end();
        r.jump_to(before + 8 * 1024 * 1024);
        r.push("new");
        assert_eq!(r.delta(before), None);
        assert_eq!(r.delta(before + 8 * 1024 * 1024).as_deref(), Some("new"));
        assert_eq!(r.last_bytes(1024), "hello wörldnew");
    }
}
