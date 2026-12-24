//! Small helpers shared by every door module: locks, time, encodings, hashes, constant-time
//! compares, randomness, and the JavaScript string rules the engine's files and messages follow.

use std::sync::{Mutex, MutexGuard};

use subtle::ConstantTimeEq;

/// Locks a mutex; a poisoned lock is recovered (its data is still consistent for our uses).
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    tp_ipc::util::lock(m)
}

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    tp_ipc::util::now_ms()
}

/// Base64url without padding.
#[cfg_attr(not(test), allow(dead_code))] // M7 (devices, pairing)
pub(crate) fn b64url(b: &[u8]) -> String {
    tp_ipc::util::b64url(b)
}

/// SHA-256.
#[cfg_attr(not(test), allow(dead_code))] // M7 (devices, pairing)
pub(crate) fn sha256(b: &[u8]) -> [u8; 32] {
    tp_ipc::util::sha256(b)
}

/// `b64url(HMAC-SHA256(key, label + "\n" + a + "\n" + b))`: the `/ws` and `/vscode` handshake
/// proofs (gate.rs).
pub(crate) fn hmac_b64url(key: &str, label: &str, a: &str, b: &str) -> String {
    tp_ipc::auth::proof(key, label, a, b)
}

/// Constant time on equal lengths; different lengths are simply unequal.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// `n` random bytes from the OS.
pub(crate) fn random_bytes(n: usize) -> Result<Vec<u8>, String> {
    tp_ipc::util::random_bytes(n)
}

/// JavaScript's `\s` (and the set `String.prototype.trim` removes).
pub(crate) fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// A string's JavaScript `length` (UTF-16 code units).
pub(crate) fn js_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, n)` in UTF-16 code units (a pair cut in half is dropped whole).
pub(crate) fn js_slice(s: &str, n: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        units += c.len_utf16();
        if units > n {
            return &s[..i];
        }
    }
    s
}

/// The first `n` bytes of `s` at most, cut at a character boundary.
pub(crate) fn cut_bytes(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// `encodeURIComponent`.
pub(crate) fn encode_uri_component(s: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    const KEEP: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');
    utf8_percent_encode(s, KEEP).to_string()
}

/// `Math.round(ms / 1000)` (seconds in log texts).
pub(crate) fn round_secs(ms: u64) -> u64 {
    (ms + 500) / 1000
}

/// The text of a panic payload.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return (*s).to_string();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return s.clone();
    }
    "panic".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodings_and_hashes() {
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(b64url(b""), "");
        let digest = sha256(b"abc");
        assert_eq!(digest[0], 0xba);
        assert_eq!(digest[31], 0xad);
        assert_eq!(random_bytes(32).unwrap().len(), 32);
        assert!(now_ms() > 1_700_000_000_000);
    }

    #[test]
    fn hmac_labels_match_the_pipe_proofs() {
        let a = hmac_b64url("secret-0123456789", "termpocket-svc", "cn", "sn");
        let b = hmac_b64url("secret-0123456789", "termpocket-svcclient", "sn", "cn");
        assert_eq!(a.len(), 43);
        assert_ne!(a, b);
        assert_eq!(
            a,
            tp_ipc::auth::proof("secret-0123456789", "termpocket-svc", "cn", "sn")
        );
        // The label, a and b are joined with newlines: moving the separator changes the proof.
        let c = hmac_b64url("secret-0123456789", "termpocket-svc", "cn\nsn", "");
        assert_ne!(a, c);
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"abcd"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn javascript_string_rules() {
        assert_eq!(js_trim("\u{FEFF}\u{A0} x \u{2028}\n"), "x");
        assert_eq!(js_len("a\u{1F600}"), 3);
        assert_eq!(js_slice("ab\u{1F600}c", 3), "ab");
        assert_eq!(js_slice("ab\u{1F600}c", 4), "ab\u{1F600}");
        assert_eq!(js_slice("abc", 10), "abc");
        assert_eq!(cut_bytes("aé", 2), "a");
        assert_eq!(cut_bytes("aé", 3), "aé");
        assert_eq!(
            encode_uri_component("a b/c?d=é!*'()~"),
            "a%20b%2Fc%3Fd%3D%C3%A9!*'()~"
        );
        assert_eq!(round_secs(1499), 1);
        assert_eq!(round_secs(1500), 2);
        assert!(is_js_space('\u{3000}'));
        assert!(!is_js_space('\u{200B}'));
    }
}
