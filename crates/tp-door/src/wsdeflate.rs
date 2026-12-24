//! permessage-deflate for `/ws` (RFC 7692; m67 D8, §6.5), as Node's `ws` runs it there
//! (`perMessageDeflate {threshold: 1024, zlibDeflateOptions: {level: 3}}`, server.js:954):
//! negotiation of the first acceptable offer, raw deflate level 3 with a sync flush and the
//! trailing `00 00 ff ff` removed, context kept between messages unless the client asked for
//! `server_no_context_takeover`, and inflation with the 16 MiB limit on the inflated size.

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};

/// Messages shorter than this go uncompressed.
pub(crate) const THRESHOLD: usize = 1024;
/// zlib level of Node's `zlibDeflateOptions`.
const LEVEL: u32 = 3;
/// The end of a sync flush: removed from every compressed message, appended before inflating.
const TAIL: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// The negotiated parameters (what the response header carries).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Params {
    /// Our compressor starts afresh for every message.
    pub server_no_context_takeover: bool,
    /// The client's compressor starts afresh for every message (our inflater may reset too).
    pub client_no_context_takeover: bool,
}

impl Params {
    /// The `Sec-WebSocket-Extensions` answer: the extension plus the accepted flags.
    pub(crate) fn response(&self) -> String {
        let mut out = String::from("permessage-deflate");
        if self.server_no_context_takeover {
            out.push_str("; server_no_context_takeover");
        }
        if self.client_no_context_takeover {
            out.push_str("; client_no_context_takeover");
        }
        out
    }
}

/// The first acceptable `permessage-deflate` offer of a `Sec-WebSocket-Extensions` value, or
/// None (no extension then; an unacceptable offer is skipped, never refused).
pub(crate) fn negotiate(header: &str) -> Option<Params> {
    for offer in header.split(',') {
        let mut parts = offer.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default();
        if name != "permessage-deflate" {
            continue;
        }
        if let Some(p) = accept_params(parts) {
            return Some(p);
        }
    }
    None
}

/// One offer's parameters, or None when one of them is unknown, repeated or has a value we do
/// not accept (`server_max_window_bits` other than 15).
fn accept_params<'a>(parts: impl Iterator<Item = &'a str>) -> Option<Params> {
    let mut p = Params::default();
    let mut seen: Vec<&'a str> = Vec::new();
    for part in parts {
        if part.is_empty() {
            return None;
        }
        let (key, value) = match part.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim().trim_matches('"'))),
            None => (part, None),
        };
        if seen.contains(&key) {
            return None;
        }
        seen.push(key);
        match (key, value) {
            ("server_no_context_takeover", None) => p.server_no_context_takeover = true,
            ("client_no_context_takeover", None) => p.client_no_context_takeover = true,
            ("server_max_window_bits", Some("15")) => {}
            ("client_max_window_bits", None) => {}
            ("client_max_window_bits", Some(bits)) if window_bits(bits) => {}
            _ => return None,
        }
    }
    Some(p)
}

/// An integer from 8 to 15.
fn window_bits(text: &str) -> bool {
    text.parse::<u8>().is_ok_and(|n| (8..=15).contains(&n))
}

/// The outgoing side: raw deflate, level 3.
pub(crate) struct Deflater {
    c: Compress,
    reset_each: bool,
}

impl Deflater {
    /// `reset_each`: `server_no_context_takeover` was negotiated.
    pub(crate) fn new(reset_each: bool) -> Deflater {
        Deflater {
            c: Compress::new(Compression::new(LEVEL), false),
            reset_each,
        }
    }

    /// One message, compressed with a sync flush, without the trailing `00 00 ff ff`.
    pub(crate) fn compress(&mut self, data: &[u8]) -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::with_capacity(data.len() / 2 + 64);
        let start = self.c.total_in();
        loop {
            if out.len() == out.capacity() {
                out.reserve(out.capacity().max(256));
            }
            let done = consumed(self.c.total_in(), start);
            let before = (done, out.len());
            let rest = data.get(done..).unwrap_or_default();
            self.c
                .compress_vec(rest, &mut out, FlushCompress::Sync)
                .map_err(|e| format!("deflate failed: {e}"))?;
            let done = consumed(self.c.total_in(), start);
            // The flush is complete once all input is in and output space was left over.
            if done >= data.len() && out.len() < out.capacity() {
                break;
            }
            if (done, out.len()) == before && out.len() < out.capacity() {
                return Err("deflate made no progress".to_string());
            }
        }
        if out.ends_with(&TAIL) {
            out.truncate(out.len() - TAIL.len());
        }
        if self.reset_each {
            self.c.reset();
        }
        Ok(out)
    }
}

/// Why a message could not be inflated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InflateError {
    /// The inflated message is larger than the limit (close 1009).
    TooBig,
    /// Not a valid deflate stream (close 1007).
    Bad(String),
}

/// The incoming side: raw inflate with the context kept between messages.
pub(crate) struct Inflater {
    d: Decompress,
    reset_each: bool,
}

impl Inflater {
    /// `reset_each`: `client_no_context_takeover` was negotiated.
    pub(crate) fn new(reset_each: bool) -> Inflater {
        Inflater {
            d: Decompress::new(false),
            reset_each,
        }
    }

    /// One compressed message (without its `00 00 ff ff`), at most `max` bytes once inflated.
    pub(crate) fn inflate(&mut self, data: &[u8], max: usize) -> Result<Vec<u8>, InflateError> {
        let mut input = Vec::with_capacity(data.len() + TAIL.len());
        input.extend_from_slice(data);
        input.extend_from_slice(&TAIL);
        let first = data.len().saturating_mul(3).max(64);
        let mut out: Vec<u8> = Vec::with_capacity(first.min(max.saturating_add(1)));
        let start = self.d.total_in();
        loop {
            if out.len() == out.capacity() {
                let room = max.saturating_add(1).saturating_sub(out.len()).max(1);
                out.reserve_exact(out.capacity().max(1024).min(room));
            }
            let done = consumed(self.d.total_in(), start);
            let before = (done, out.len());
            let rest = input.get(done..).unwrap_or_default();
            let status = self
                .d
                .decompress_vec(rest, &mut out, FlushDecompress::Sync)
                .map_err(|e| InflateError::Bad(e.to_string()))?;
            if out.len() > max {
                return Err(InflateError::TooBig);
            }
            let done = consumed(self.d.total_in(), start);
            if matches!(status, Status::StreamEnd) {
                break;
            }
            if done >= input.len() && out.len() < out.capacity() {
                break;
            }
            if (done, out.len()) == before && out.len() < out.capacity() {
                return Err(InflateError::Bad("invalid compressed data".to_string()));
            }
        }
        if self.reset_each {
            self.d.reset(false);
        }
        Ok(out)
    }
}

/// Bytes consumed since `start` (zlib totals).
fn consumed(total: u64, start: u64) -> usize {
    usize::try_from(total.saturating_sub(start)).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PMD: &str = "permessage-deflate";

    fn offer(params: &str) -> Option<Params> {
        negotiate(&format!("{PMD}{params}"))
    }

    #[test]
    fn negotiation_takes_the_first_acceptable_offer() {
        let plain = Some(Params::default());
        let p = offer("; client_max_window_bits").unwrap();
        assert_eq!(p, Params::default());
        assert_eq!(p.response(), "permessage-deflate");
        let p = offer("; server_no_context_takeover; client_no_context_takeover").unwrap();
        assert!(p.server_no_context_takeover && p.client_no_context_takeover);
        let both = "permessage-deflate; server_no_context_takeover; client_no_context_takeover";
        assert_eq!(p.response(), both);
        // server_max_window_bits other than 15: that offer is skipped, the next one taken.
        let two = format!("{PMD}; server_max_window_bits=10, {PMD}; client_max_window_bits=12");
        assert_eq!(negotiate(&two), plain);
        assert_eq!(offer("; server_max_window_bits=15"), plain);
        assert_eq!(offer("; server_max_window_bits=\"15\""), plain);
        assert_eq!(offer("; client_max_window_bits=09"), plain);
        assert_eq!(offer("; server_max_window_bits"), None);
        assert_eq!(offer("; client_max_window_bits=7"), None);
        assert_eq!(offer("; foo"), None);
        assert_eq!(offer("; server_no_context_takeover=1"), None);
        let twice = "; client_no_context_takeover; client_no_context_takeover";
        assert_eq!(offer(twice), None);
        assert_eq!(negotiate("x-webkit-deflate-frame"), None);
        assert_eq!(negotiate(""), None);
    }

    #[test]
    fn rfc_7692_inflate_examples() {
        // §7.2.3.1: "Hello" compressed without a context.
        let mut inf = Inflater::new(false);
        let hello: [u8; 7] = [0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
        let got = inf.inflate(&hello, 1024).unwrap();
        assert_eq!(got, b"Hello");
        // §7.2.3.2: the second "Hello" of a shared window refers to the first.
        let got = inf.inflate(&[0xf2, 0x00, 0x11, 0x00, 0x00], 1024).unwrap();
        assert_eq!(got, b"Hello");
        // §7.2.3.3: an uncompressed (stored) block.
        let mut inf = Inflater::new(false);
        let stored = b"\x00\x05\x00\xfa\xffHello\x00";
        assert_eq!(inf.inflate(stored, 1024).unwrap(), b"Hello");
    }

    #[test]
    fn deflate_round_trips_with_and_without_context() {
        for reset in [false, true] {
            let mut def = Deflater::new(reset);
            let mut inf = Inflater::new(reset);
            for round in 0..3 {
                let body = "terminal output, again and again. ".repeat(200);
                let text = format!("{round}: {body}");
                let packed = def.compress(text.as_bytes()).unwrap();
                assert!(packed.len() < text.len() / 4, "compressed");
                assert!(!packed.ends_with(&TAIL));
                let back = inf.inflate(&packed, 1 << 20).unwrap();
                assert_eq!(back, text.as_bytes());
            }
        }
        // An independent decoder (a fresh inflater) reads a message of a reset compressor.
        let mut def = Deflater::new(true);
        let _ = def.compress(b"first message, first message").unwrap();
        let second = def.compress(b"second message").unwrap();
        let got = Inflater::new(false).inflate(&second, 100).unwrap();
        assert_eq!(got, b"second message");
        // Incompressible data still round-trips.
        let noise = (0..5000u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8);
        let noise: Vec<u8> = noise.collect();
        let packed = Deflater::new(false).compress(&noise).unwrap();
        let got = Inflater::new(false).inflate(&packed, 10_000).unwrap();
        assert_eq!(got, noise);
    }

    #[test]
    fn the_inflated_size_is_limited() {
        let big = vec![b'a'; 100_000];
        let packed = Deflater::new(false).compress(&big).unwrap();
        assert!(packed.len() < 1000);
        let mut inf = Inflater::new(false);
        assert_eq!(inf.inflate(&packed, 99_999), Err(InflateError::TooBig));
        let got = Inflater::new(false).inflate(&packed, 100_000).unwrap();
        assert_eq!(got.len(), 100_000);
        let bad = Inflater::new(false).inflate(&[0xff, 0xff, 0xff, 0xff], 100);
        assert!(matches!(bad, Err(InflateError::Bad(_))), "{bad:?}");
    }
}
