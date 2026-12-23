//! The svc pipe handshake: HMAC-SHA256 proofs, nonces, the per-start secret and the pipe name.
//!
//! The secret is base64url text; the HMAC key is its UTF-8 bytes, exactly what Node's
//! `createHmac('sha256', secret)` uses on the engine side.

use std::path::Path;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use crate::util::{b64url, display, hex, is_id_byte, random_bytes, sha256};

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> Result<[u8; 32], String> {
    let mut mac = match Hmac::<Sha256>::new_from_slice(key) {
        Ok(m) => m,
        Err(e) => return Err(e.to_string()),
    };
    mac.update(msg);
    let tag = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&tag);
    Ok(out)
}

/// `b64url(HMAC(secret, label + "\n" + a + "\n" + b))`.
pub fn proof(secret: &str, label: &str, a: &str, b: &str) -> Result<String, String> {
    let msg = format!("{label}\n{a}\n{b}");
    let tag = hmac_sha256(secret.as_bytes(), msg.as_bytes())?;
    Ok(b64url(&tag))
}

/// The host's proof (sent first, checked first by the engine).
pub fn server_proof(secret: &str, cn: &str, sn: &str) -> Result<String, String> {
    proof(secret, "termpocket-svc", cn, sn)
}

/// The engine's proof: the other label, the nonces swapped.
pub fn client_proof(secret: &str, cn: &str, sn: &str) -> Result<String, String> {
    proof(secret, "termpocket-svcclient", sn, cn)
}

/// Equal bytes, without an early exit on the first difference.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    diff == 0
}

/// `^[A-Za-z0-9_-]{22,128}$`.
pub fn valid_nonce(s: &str) -> bool {
    (22..=128).contains(&s.len()) && s.bytes().all(is_id_byte)
}

/// 32 random bytes, base64url (43 characters).
pub fn new_nonce() -> Result<String, String> {
    let bytes = random_bytes::<32>()?;
    Ok(b64url(&bytes))
}

/// The per-start secret: 32 random bytes, base64url. Never logged, never written to disk.
pub fn new_secret() -> Result<String, String> {
    new_nonce()
}

/// `\\.\pipe\termpocket-svc-<h>` (Windows) or `$TMPDIR/tp-svc-<h>.sock`, with
/// h = the first 16 hex of sha256(lower(user) + "\n" + lower(config_dir)).
pub fn default_pipe_name(config_dir: &Path) -> String {
    let var = if cfg!(windows) { "USERNAME" } else { "USER" };
    let user = std::env::var(var).unwrap_or_default();
    let mut user = user.to_lowercase();
    if user.is_empty() {
        user = "user".to_string();
    }
    let dir = display(config_dir).to_lowercase();
    let digest = hex(&sha256(format!("{user}\n{dir}").as_bytes()));
    let h = digest.get(..16).unwrap_or_default();
    if cfg!(windows) {
        return format!(r"\\.\pipe\termpocket-svc-{h}");
    }
    let socket = std::env::temp_dir().join(format!("tp-svc-{h}.sock"));
    display(&socket)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc_4231_case_2() {
        let tag = hmac_sha256(b"Jefe", b"what do ya want for nothing?").unwrap();
        let want = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843";
        assert_eq!(hex(&tag), want);
    }

    #[test]
    fn proofs_use_their_label_and_order() {
        let (cn, sn) = ("client-nonce", "server-nonce");
        let server = server_proof("s3cret", cn, sn).unwrap();
        let want = proof("s3cret", "termpocket-svc", cn, sn).unwrap();
        assert_eq!(server, want);
        let client = client_proof("s3cret", cn, sn).unwrap();
        let want = proof("s3cret", "termpocket-svcclient", sn, cn).unwrap();
        assert_eq!(client, want);
        let unswapped = proof("s3cret", "termpocket-svcclient", cn, sn).unwrap();
        assert_ne!(client, unswapped);
        assert_ne!(server, client);
        assert_eq!(server.len(), 43);
    }

    #[test]
    fn nonces() {
        assert!(valid_nonce(&"a".repeat(22)));
        assert!(valid_nonce(&"Z_-9".repeat(32)));
        assert!(!valid_nonce(&"a".repeat(21)));
        assert!(!valid_nonce(&"a".repeat(129)));
        assert!(!valid_nonce(&format!("{}+", "a".repeat(30))));
        let nonce = new_nonce().unwrap();
        assert!(valid_nonce(&nonce));
        assert_eq!(new_secret().unwrap().len(), 43);
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
        assert!(ct_eq(b"", b""));
    }

    #[test]
    fn pipe_name_shape() {
        let dir = std::env::temp_dir().join("tp-svc-pipe-name-test");
        let name = default_pipe_name(&dir);
        let suffix = if cfg!(windows) {
            let rest = name.strip_prefix(r"\\.\pipe\termpocket-svc-");
            rest.unwrap().to_string()
        } else {
            let file = Path::new(&name).file_name().unwrap().to_string_lossy();
            let rest = file.strip_prefix("tp-svc-").unwrap();
            rest.strip_suffix(".sock").unwrap().to_string()
        };
        assert_eq!(suffix.len(), 16);
        assert!(suffix.bytes().all(crate::util::is_lower_hex));
        assert_eq!(name, default_pipe_name(&dir));
    }
}
