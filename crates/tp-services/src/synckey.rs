//! The sync key K (M4 §3.1–3.2): its derived keys, the 28-character sync code, the stored form
//! kept in the OS keychain, and the ids that depend on K (repository tags, object ids) or on
//! nothing secret (worktree and stream ids, §2.2–2.3).
//!
//! K never leaves this module except as the stored form (for the host's keychain) and the sync
//! code (shown to the user). `Debug` prints only the kid.

use std::path::Path;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use hkdf::Hkdf;
use sha2::Sha256;

use crate::util::{display, hex, hmac_sha256, random_bytes, sha256};

/// The m3 code alphabet (no I, L, O, U).
const CODE_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// HKDF salt of K_index.
const INDEX_SALT: &[u8] = b"termpocket-sync v1";
/// A sync code: 26 characters of K and 2 of check.
const CODE_LEN: usize = 28;
const KEY_CHARS: usize = 26;
/// A typed code longer than this is refused before any work.
const TYPED_MAX: usize = 128;
const NOT_COMPLETE: &str = "that sync code is not complete (28 characters)";
const TYPO: &str = "that sync code has a typo (the check does not match)";
const DAMAGED: &str = "the stored sync key is damaged";

/// K with its derived index key and kid. Never serialised except by [`stored_form`].
pub(crate) struct SyncKey {
    k: [u8; 16],
    index: [u8; 32],
    kid: [u8; 8],
}

impl std::fmt::Debug for SyncKey {
    /// Only the kid: the key bytes never reach a log or a crash text.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SyncKey(kid={})", hex(&self.kid))
    }
}

impl SyncKey {
    /// Derives K_index (HKDF, info "index") and the kid (`HMAC(K_index, "kid")[0..8]`).
    pub(crate) fn from_bytes(k: [u8; 16]) -> Result<SyncKey, String> {
        let hk = Hkdf::<Sha256>::new(Some(INDEX_SALT), &k);
        let mut index = [0u8; 32];
        if hk.expand(b"index", &mut index).is_err() {
            return Err("could not derive the sync index key".to_string());
        }
        let tag = hmac_sha256(&index, b"kid")?;
        let mut kid = [0u8; 8];
        copy_prefix(&mut kid, &tag);
        Ok(SyncKey { k, index, kid })
    }

    /// The 16 raw bytes of K (HKDF input of the object and record keys).
    pub(crate) fn k(&self) -> &[u8; 16] {
        &self.k
    }

    /// The 8 kid bytes (in every object and record header).
    pub(crate) fn kid(&self) -> [u8; 8] {
        self.kid
    }

    /// The kid as 16 lowercase hex.
    pub(crate) fn kid_hex(&self) -> String {
        hex(&self.kid)
    }

    /// `HMAC-SHA256(K_index, msg)`.
    fn mac(&self, msg: &str) -> [u8; 32] {
        // HMAC takes a key of any length: this never fails.
        hmac_sha256(&self.index, msg.as_bytes()).unwrap_or([0u8; 32])
    }

    /// `hex(HMAC(K_index, "root\n" + R))[0..32]`.
    pub(crate) fn root_tag(&self, root_oid: &str) -> String {
        let tag = self.mac(&format!("root\n{root_oid}"));
        hex(tag.get(..16).unwrap_or_default())
    }

    /// `hex(HMAC(K_index, "remote\n" + N))[0..32]` (N from [`norm_remote`]).
    pub(crate) fn remote_tag(&self, normalized: &str) -> String {
        let tag = self.mac(&format!("remote\n{normalized}"));
        hex(tag.get(..16).unwrap_or_default())
    }

    /// The relay tag of a vault ref (relay 1.3): `hex(HMAC(K_index, label))[0..32]`. Labels:
    /// `"catalog\n" + machineId`, `"shelfidx\n" + machineId`, `"shelf\n" + machineId + "\n" + sid`.
    pub(crate) fn vault_tag(&self, label: &str) -> String {
        let tag = self.mac(label);
        hex(tag.get(..16).unwrap_or_default())
    }

    /// The relay id of chunk `i` of `o` (a blob oid or `bundle:<sha256 hex>`) cut at `chunk`
    /// bytes: `hex(HMAC(K_index, "obj\n" + O + "\n" + C + "\n" + i))`.
    pub(crate) fn obj_id(&self, o: &str, chunk: u64, i: u32) -> String {
        hex(&self.mac(&format!("obj\n{o}\n{chunk}\n{i}")))
    }
}

/// Copies as many leading bytes of `src` as `dst` holds.
fn copy_prefix(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = *s;
    }
}

/// The normalised remote URL N (§2.2), or `None` for a local or unusable URL. The credential
/// part is dropped; the URL is never logged.
pub(crate) fn norm_remote(url: &str) -> Option<String> {
    let u = url.trim();
    if u.is_empty() || is_local_url(u) {
        return None;
    }
    let (host, path) = match u.find("://") {
        Some(pos) => url_form(u.get(pos + 3..)?)?,
        None => scp_form(u)?,
    };
    let host = host.to_lowercase();
    if host.is_empty() {
        return None;
    }
    let mut p = path.trim_start_matches('/');
    p = p.strip_prefix("~/").unwrap_or(p);
    p = p.trim_end_matches('/');
    p = p.strip_suffix(".git").unwrap_or(p);
    p = p.trim_end_matches('/');
    if p.is_empty() {
        return None;
    }
    Some(format!("{host}/{p}").to_lowercase())
}

/// `/x`, `./x`, `../x`, `~x`, `file:…`, `C:\x`, `C:/x`, `\\server\x`.
fn is_local_url(u: &str) -> bool {
    let prefixes = ["/", "./", "../", "~", "\\\\"];
    if prefixes.iter().any(|p| u.starts_with(p)) {
        return true;
    }
    if u.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
        return true;
    }
    let b = u.as_bytes();
    let drive = b.first().is_some_and(u8::is_ascii_alphabetic) && b.get(1) == Some(&b':');
    drive && matches!(b.get(2), Some(b'\\') | Some(b'/'))
}

/// `[userinfo@]host[:port]/path` (after `scheme://`): (host, path).
fn url_form(rest: &str) -> Option<(String, &str)> {
    let (auth, path) = match rest.find('/') {
        Some(i) => (rest.get(..i)?, rest.get(i..)?),
        None => (rest, ""),
    };
    let host_port = auth.rsplit('@').next().unwrap_or_default();
    Some((strip_port(host_port), path))
}

/// `[user@]host:path`, where the part before the first `:` has no `/`.
fn scp_form(u: &str) -> Option<(String, &str)> {
    let colon = u.find(':')?;
    let before = u.get(..colon)?;
    if before.contains('/') {
        return None;
    }
    let host = before.rsplit('@').next().unwrap_or_default();
    Some((host.to_string(), u.get(colon + 1..)?))
}

/// `host:22` → `host`; `[::1]:22` → `[::1]`.
fn strip_port(host_port: &str) -> String {
    if host_port.starts_with('[') {
        if let Some(end) = host_port.find(']') {
            return host_port.get(..=end).unwrap_or_default().to_string();
        }
    }
    match host_port.find(':') {
        Some(i) => host_port.get(..i).unwrap_or_default().to_string(),
        None => host_port.to_string(),
    }
}

/// `hex(sha256("wt\n" + machineId + "\n" + G))[0..16]`; G = the per-worktree git dir,
/// lowercased on Windows.
pub(crate) fn worktree_id(machine_id: &str, git_dir: &Path) -> String {
    let mut g = display(git_dir);
    if cfg!(windows) {
        g = g.to_lowercase();
    }
    let digest = sha256(format!("wt\n{machine_id}\n{g}").as_bytes());
    hex(digest.get(..8).unwrap_or_default())
}

/// `hex(sha256("stream\n" + source + "\n" + machine + "\n" + wt + "\n" + branch))[0..16]`.
pub(crate) fn stream_id(source: &str, machine: &str, wt: &str, branch: &str) -> String {
    let text = format!("stream\n{source}\n{machine}\n{wt}\n{branch}");
    let digest = sha256(text.as_bytes());
    hex(digest.get(..8).unwrap_or_default())
}

// ---- codes and the stored form --------------------------------------------------------------

/// A new random K in its stored form `v1.<kid>.<base64url(K)>`.
pub fn generate_stored() -> Result<String, String> {
    let k = random_bytes::<16>()?;
    let key = SyncKey::from_bytes(k)?;
    Ok(stored_form(&key))
}

/// `v1.<kid 16 hex>.<base64url(K), 22 chars>`.
pub(crate) fn stored_form(key: &SyncKey) -> String {
    format!("v1.{}.{}", key.kid_hex(), URL_SAFE_NO_PAD.encode(key.k))
}

/// A typed sync code (any case, dashes, spaces, `·`, O/I/L typos) → the stored form.
pub fn stored_from_code(code: &str) -> Result<String, String> {
    let values = normalize_code(code)?;
    let k = decode_sync(&values)?;
    let key = SyncKey::from_bytes(k)?;
    Ok(stored_form(&key))
}

/// The display form of the sync code of a stored key: `XXXX-XXXX-…` (7 groups of 4).
pub fn code_from_stored(stored: &str) -> Result<String, String> {
    let key = key_from_stored(stored)?;
    Ok(display_code(&sync_code(key.k())))
}

/// The kid (16 hex) of a stored key; refuses a damaged value.
pub fn kid_from_stored(stored: &str) -> Result<String, String> {
    Ok(key_from_stored(stored)?.kid_hex())
}

/// Parses the stored form; the kid is recomputed and must match.
pub(crate) fn key_from_stored(stored: &str) -> Result<SyncKey, String> {
    let mut parts = stored.trim().split('.');
    let (Some("v1"), Some(kid), Some(b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(DAMAGED.to_string());
    };
    if b64.len() != 22 {
        return Err(DAMAGED.to_string());
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(b64) else {
        return Err(DAMAGED.to_string());
    };
    let Ok(k) = <[u8; 16]>::try_from(bytes.as_slice()) else {
        return Err(DAMAGED.to_string());
    };
    let key = SyncKey::from_bytes(k)?;
    if key.kid_hex() != kid {
        return Err(DAMAGED.to_string());
    }
    Ok(key)
}

/// The 28-character sync code: 26 characters of K (2 padding bits 0), 2 of check.
fn sync_code(k: &[u8; 16]) -> String {
    let mut out = encode_bits(k, 128);
    out.push_str(&encode_bits(&check_hash(k), 10));
    out
}

/// `sha256("termpocket-sync-code\n" ‖ K)`; its first 10 bits are the check.
fn check_hash(k: &[u8; 16]) -> [u8; 32] {
    let mut msg = b"termpocket-sync-code\n".to_vec();
    msg.extend_from_slice(k);
    sha256(&msg)
}

/// The first `nbits` bits of `bytes` (MSB first), zero-padded to a multiple of 5, as alphabet
/// characters.
fn encode_bits(bytes: &[u8], nbits: usize) -> String {
    let mut bits: Vec<u8> = Vec::with_capacity(nbits + 4);
    for b in bytes {
        for shift in (0..8).rev() {
            bits.push((b >> shift) & 1);
        }
    }
    bits.truncate(nbits);
    while !bits.len().is_multiple_of(5) {
        bits.push(0);
    }
    let mut out = String::with_capacity(bits.len() / 5);
    for group in bits.chunks(5) {
        let bits = group.iter();
        let v = bits.fold(0usize, |acc, bit| (acc << 1) | usize::from(*bit));
        let c = CODE_ALPHABET.get(v).copied().unwrap_or(b'0');
        out.push(char::from(c));
    }
    out
}

/// Typed text → 28 alphabet values (0–31). Uppercase; `-`, white space and `·` removed;
/// O→0, I→1, L→1; anything else outside the alphabet is a typo.
fn normalize_code(text: &str) -> Result<Vec<u8>, String> {
    if text.len() > TYPED_MAX {
        return Err(NOT_COMPLETE.to_string());
    }
    let mut values = Vec::with_capacity(CODE_LEN);
    for c in text.chars() {
        if c == '-' || c == '·' || c.is_whitespace() {
            continue;
        }
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            other => other,
        };
        let found = CODE_ALPHABET.iter().position(|a| char::from(*a) == c);
        let Some(v) = found else {
            return Err(TYPO.to_string());
        };
        values.push(u8::try_from(v).unwrap_or(0));
    }
    if values.len() != CODE_LEN {
        return Err(NOT_COMPLETE.to_string());
    }
    Ok(values)
}

/// 28 values → K, checking the padding bits and the check characters.
fn decode_sync(values: &[u8]) -> Result<[u8; 16], String> {
    let mut bits: Vec<u8> = Vec::with_capacity(CODE_LEN * 5);
    for v in values {
        for shift in (0..5).rev() {
            bits.push((v >> shift) & 1);
        }
    }
    let key_bits = bits.get(..128).unwrap_or_default();
    let padding = bits.get(128..KEY_CHARS * 5).unwrap_or_default();
    let check = bits.get(KEY_CHARS * 5..).unwrap_or_default();
    if key_bits.len() != 128 || check.len() != 10 || padding.iter().any(|b| *b != 0) {
        return Err(TYPO.to_string());
    }
    let mut k = [0u8; 16];
    for (byte, group) in k.iter_mut().zip(key_bits.chunks(8)) {
        *byte = group.iter().fold(0u8, |acc, bit| (acc << 1) | bit);
    }
    let want = check_hash(&k);
    let mut want_bits = Vec::with_capacity(10);
    for b in want.iter().take(2) {
        for shift in (0..8).rev() {
            want_bits.push((b >> shift) & 1);
        }
    }
    want_bits.truncate(10);
    if want_bits != check {
        return Err(TYPO.to_string());
    }
    Ok(k)
}

/// `XXXX-XXXX-…`.
fn display_code(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    let groups: Vec<String> = chars.chunks(4).map(|g| g.iter().collect()).collect();
    groups.join("-")
}

/// The §3.9 test key `000102…0f`.
#[cfg(test)]
pub(crate) const K: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// The §3.9 test key, for the tests of every sync module.
#[cfg(test)]
pub(crate) fn test_key() -> SyncKey {
    SyncKey::from_bytes(K).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STORED: &str = "v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw";

    #[test]
    fn vectors() {
        let (prk, _) = Hkdf::<Sha256>::extract(Some(INDEX_SALT), &K);
        let want = "67fd80f102fc56f50756761a32cb0fee56ac0a406e9e5cf7e2ff6198b5db1eee";
        assert_eq!(hex(&prk), want);
        let key = test_key();
        let index = "6d5134730b6f8751381f0bf32e99b3fb2a48b03463d33947ebcec81f6194b831";
        assert_eq!(hex(&key.index), index);
        assert_eq!(key.kid_hex(), "bdf301efdecf499b");
        assert_eq!(sync_code(&K), "000G40R40M30E209185GR38E1WXG");
        let shown = "000G-40R4-0M30-E209-185G-R38E-1WXG";
        assert_eq!(code_from_stored(STORED).unwrap(), shown);
        assert_eq!(stored_form(&key), STORED);
        let root = key.root_tag("e83c5163316f89bfbde7d9ab23ca2e25604af290");
        assert_eq!(root, "d70bb4348da240ef48f3c0c3697b9a99");
        let remote = key.remote_tag("github.com/owner/repo");
        assert_eq!(remote, "fbfa57677ef63f874b0136c646e75471");
        let remote = key.remote_tag("gitlab.example.com/group/sub/proj");
        assert_eq!(remote, "3b42ad19f945d59381fc0c2156d43c56");
        let catalog = key.vault_tag("catalog\n01JF0000000000000000000000");
        assert_eq!(catalog, "020b2cd344c0ebd4363953750b7bfcc2");
        let shelf = key.vault_tag("shelfidx\n01JF0000000000000000000000");
        assert_ne!(shelf, catalog);
        let machine = "01JF0000000000000000000000";
        let wt = worktree_id(machine, Path::new(r"c:\users\me\proj\.git"));
        assert_eq!(wt, "8137a7268401bf52");
        let id = stream_id("server", machine, &wt, "main");
        assert_eq!(id, "27849e3a443d31b7");
        let id = key.obj_id("ce013625030ba8dba906f756967f9e9ca394464a", 1_047_552, 0);
        assert_eq!(
            id,
            "881adfb53a25fe4e42e59c24ca087c0a6aa4f438372a93de9197a6267fb4b3e7"
        );
    }

    #[test]
    fn codes_normalise_and_check() {
        let stored = stored_from_code("000G-40R4-0M30-E209-185G-R38E-1WXG").unwrap();
        assert_eq!(stored, STORED);
        let typed = " 000g 40r4 om3o e2o9 185g r38e 1wxg ";
        assert_eq!(stored_from_code(typed).unwrap(), STORED);
        let dotted = stored_from_code("000G·40R4·0M30·E209·185G·R38E·1WXG");
        assert_eq!(dotted.unwrap(), STORED);
        // I and L read as 1.
        let ones = "000G40R40M30E2O9I85GR38E1WXG";
        assert_eq!(stored_from_code(ones).unwrap(), STORED);
        let read = stored_from_code("000G40R40M30E209L85GR38E1WXG");
        assert_eq!(read.unwrap(), STORED);
        let short = stored_from_code("000G40R40M30E209185GR38E1WX").unwrap_err();
        assert_eq!(short, NOT_COMPLETE);
        let long = stored_from_code("000G40R40M30E209185GR38E1WXG0").unwrap_err();
        assert_eq!(long, NOT_COMPLETE);
        let changed = stored_from_code("100G40R40M30E209185GR38E1WXG").unwrap_err();
        assert_eq!(changed, TYPO);
        let bad = stored_from_code("000G40R40M30E209185GR38E1WX!");
        assert_eq!(bad.unwrap_err(), TYPO);
        // The 26th character carries 3 key bits and the 2 padding bits: W = 11100, X = 11101.
        let padding = stored_from_code("000G40R40M30E209185GR38E1XXG").unwrap_err();
        assert_eq!(padding, TYPO);
    }

    #[test]
    fn stored_form_round_trip_and_damage() {
        let stored = generate_stored().unwrap();
        let key = key_from_stored(&stored).unwrap();
        assert_eq!(kid_from_stored(&stored).unwrap(), key.kid_hex());
        let code = code_from_stored(&stored).unwrap();
        assert_eq!(code.len(), 34);
        assert_eq!(stored_from_code(&code).unwrap(), stored);
        let wrong_kid = "v1.0000000000000000.AAECAwQFBgcICQoLDA0ODw";
        assert!(key_from_stored(wrong_kid).is_err());
        assert!(key_from_stored("v2.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw").is_err());
        assert!(key_from_stored("v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0O").is_err());
        assert!(key_from_stored("v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw.x").is_err());
        assert!(key_from_stored("").is_err());
        let kid = kid_from_stored(&format!(" {STORED}\n"));
        assert_eq!(kid.unwrap(), "bdf301efdecf499b");
    }

    #[test]
    fn debug_shows_only_the_kid() {
        let key = test_key();
        let text = format!("{key:?}");
        assert_eq!(text, "SyncKey(kid=bdf301efdecf499b)");
        assert!(!text.contains(&hex(&K)));
        assert!(!text.contains("AAECAwQFBgcICQoLDA0ODw"));
        assert!(!text.contains(&hex(&key.index)));
    }

    #[test]
    fn remote_urls() {
        let cases = [
            (
                "git@github.com:Owner/Repo.git",
                Some("github.com/owner/repo"),
            ),
            (
                "https://user:tok@GitHub.com/Owner/Repo.git/",
                Some("github.com/owner/repo"),
            ),
            (
                "ssh://git@github.com:22/owner/repo",
                Some("github.com/owner/repo"),
            ),
            (
                "https://gitlab.example.com/group/sub/proj",
                Some("gitlab.example.com/group/sub/proj"),
            ),
            ("http://host:8080/a/b/", Some("host/a/b")),
            ("user@host:~/x.git", Some("host/x")),
            ("  https://Host.example.com/x  ", Some("host.example.com/x")),
            (r"C:\repos\x.git", None),
            ("C:/repos/x.git", None),
            ("/srv/x.git", None),
            ("file:///srv/x", None),
            ("../x", None),
            ("./x", None),
            ("~/x", None),
            (r"\\server\share\x", None),
            ("", None),
            ("   ", None),
            ("scheme://host/", None),
            ("https://host", None),
            ("plainname", None),
        ];
        for (input, want) in cases {
            assert_eq!(norm_remote(input).as_deref(), want, "{input}");
        }
    }

    #[test]
    fn worktree_ids_differ_per_git_dir() {
        let a = worktree_id("01JF0000000000000000000000", Path::new("/a/.git"));
        let b = worktree_id("01JF0000000000000000000000", Path::new("/b/.git"));
        assert_ne!(a, b);
        assert_eq!(a.len(), 16);
        let live = stream_id("live", "01JF0000000000000000000000", &a, "main");
        let server = stream_id("server", "01JF0000000000000000000000", &a, "main");
        assert_ne!(live, server);
    }
}
