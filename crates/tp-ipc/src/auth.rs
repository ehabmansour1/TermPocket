//! The terminal-host handshake: HMAC-SHA256 proofs, nonces and secrets, byte-compatible with
//! `agent/src/ptyhost.js` (`hostProof`, `clientProof`).
//!
//! `Ph = b64url(HMAC(utf8(secret), "termpocket-ptyhost\n" + cn + "\n" + sn))` and
//! `Pc = b64url(HMAC(utf8(secret), "termpocket-ptyclient\n" + sn + "\n" + cn))`.

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::util::{b64url, random_bytes};

/// The host's proof label (`proof(secret, HOST_LABEL, cn, sn)`).
pub const HOST_LABEL: &str = "termpocket-ptyhost";
/// The client's proof label (`proof(secret, CLIENT_LABEL, sn, cn)`).
pub const CLIENT_LABEL: &str = "termpocket-ptyclient";

/// `b64url(HMAC-SHA256(utf8(secret), label + "\n" + a + "\n" + b))`. HMAC accepts keys of any
/// length, so this cannot fail; an empty string would come back only if it did, and an empty
/// proof never matches a real one.
pub fn proof(secret: &str, label: &str, a: &str, b: &str) -> String {
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return String::new();
    };
    mac.update(format!("{label}\n{a}\n{b}").as_bytes());
    b64url(&mac.finalize().into_bytes())
}

/// `^[A-Za-z0-9_-]{22,128}$`.
pub fn valid_nonce(s: &str) -> bool {
    let id_byte = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    (22..=128).contains(&s.len()) && s.bytes().all(id_byte)
}

/// 32 random bytes, base64url (43 characters).
pub fn new_nonce() -> Result<String, String> {
    Ok(b64url(&random_bytes(32)?))
}

/// A per-start secret: 32 random bytes, base64url (43 characters). Never logged.
pub fn new_secret() -> Result<String, String> {
    new_nonce()
}

/// Equal strings, without an early exit on the first differing byte.
pub fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "vector-secret-0123456789abcdefghijklmnopqrstu";

    #[test]
    fn binding_vectors_from_ptyhost_js() {
        let cn = "A".repeat(22);
        let sn = "B".repeat(43);
        let host = proof(SECRET, HOST_LABEL, &cn, &sn);
        assert_eq!(host, "UB03x1EY5A1rHeiyP4_lZwHH1AY3Zt73pcwySCeOQOE");
        let client = proof(SECRET, CLIENT_LABEL, &sn, &cn);
        assert_eq!(client, "kAJKwD1l-yKSwfglN8LefyqQHolHNCpadPCXpvvrdOw");
    }

    #[test]
    fn nonce_table() {
        assert!(valid_nonce(&"a".repeat(22)));
        assert!(valid_nonce(&"Z_-9".repeat(32)));
        assert!(!valid_nonce(&"a".repeat(21)));
        assert!(!valid_nonce(&"a".repeat(129)));
        assert!(!valid_nonce(&format!("{}+", "a".repeat(30))));
        assert!(!valid_nonce(&format!("{}=", "a".repeat(30))));
        assert!(!valid_nonce(""));
        let n = new_nonce().unwrap();
        assert_eq!(n.len(), 43);
        assert!(valid_nonce(&n));
        assert_ne!(new_secret().unwrap(), new_secret().unwrap());
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "ab"));
        assert!(ct_eq("", ""));
    }
}
