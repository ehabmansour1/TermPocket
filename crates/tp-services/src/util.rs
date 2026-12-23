//! Small helpers shared by every module: hashing, encodings, time, files, path comparison.

use std::cmp::Ordering;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{self, AtomicU64};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use sha2::{Digest, Sha256};

const HEX: &[u8; 16] = b"0123456789abcdef";
const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

/// Numbers the temporary files of [`atomic_write`] within this process.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Locks a mutex, recovering from poisoning (a panic elsewhere must not stop the services).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// The SHA-256 of a file, read in 64 KiB chunks.
pub fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hasher.update(buf.get(..n).unwrap_or_default());
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// Lowercase hex.
pub fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(table_char(HEX, b >> 4));
        out.push(table_char(HEX, b & 0x0f));
    }
    out
}

/// Base64url (RFC 4648 §5) without padding.
pub fn b64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        // 1, 2 or 3 input bytes give 2, 3 or 4 characters.
        for i in 0..=chunk.len() {
            let shift = 18 - 6 * i;
            let index = (n >> shift) & 0x3f;
            out.push(table_char(B64URL, index as u8));
        }
    }
    out
}

fn table_char(table: &[u8], index: u8) -> char {
    let byte = table.get(usize::from(index)).copied().unwrap_or(b'?');
    char::from(byte)
}

/// `N` bytes from the system's random source.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    let mut buf = [0u8; N];
    if let Err(e) = getrandom::fill(&mut buf) {
        return Err(format!("no system randomness: {e}"));
    }
    Ok(buf)
}

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map(duration_ms).unwrap_or(0)
}

/// The modification time in milliseconds, 0 when it is not available.
pub fn mtime_ms(meta: &std::fs::Metadata) -> u64 {
    let Ok(modified) = meta.modified() else {
        return 0;
    };
    let since = modified.duration_since(UNIX_EPOCH);
    since.map(duration_ms).unwrap_or(0)
}

fn duration_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Writes `<name>.tmp-<pid>-<n>` next to `path`, then renames it over `path` (creating the parent
/// folder). The rename is retried 3 times, 50 ms apart, on PermissionDenied (Windows antivirus).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = tmp_name(path);
    if let Err(e) = write_synced(&tmp, bytes) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let mut retries = 0;
    loop {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::PermissionDenied && retries < 3 => {
                retries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
}

fn tmp_name(path: &Path) -> PathBuf {
    let n = TMP_COUNTER.fetch_add(1, atomic::Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let pid = std::process::id();
    path.with_file_name(format!("{name}.tmp-{pid}-{n}"))
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// A JSON file (a UTF-8 BOM is skipped); `None` on any error.
pub fn read_json(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    parse_json(&bytes)
}

fn parse_json(bytes: &[u8]) -> Option<Value> {
    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    serde_json::from_slice(body).ok()
}

/// One of the services' own JSON files: `Ok(None)` when it does not exist. A file that is not
/// JSON is renamed to `<name>.bad-<ms>` and reported as `Err(line to log)`.
pub fn load_json(path: &Path) -> Result<Option<Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", display(path))),
    };
    match parse_json(&bytes) {
        Some(v) => Ok(Some(v)),
        None => Err(quarantine(path)),
    }
}

/// Sets a corrupt file aside as `<name>.bad-<ms>`; returns the line to log.
pub fn quarantine(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let bad = path.with_file_name(format!("{name}.bad-{}", now_ms()));
    let from = display(path);
    let to = display(&bad);
    match std::fs::rename(path, &bad) {
        Ok(()) => format!("{from} was corrupt: kept as {to}"),
        Err(e) => format!("{from} is corrupt and could not be set aside: {e}"),
    }
}

/// Compact JSON bytes.
pub fn json_bytes(v: &Value) -> Vec<u8> {
    serde_json::to_vec(v).unwrap_or_default()
}

/// The string field `key` of `v`, or "".
pub fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `[0-9a-f]`.
pub fn is_lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
}

/// `[A-Za-z0-9_-]` (ids, nonces, base64url).
pub fn is_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Natural order: digit runs by value, then non-alphanumeric < digit < letter, letters by their
/// lowercase form; ties fall back to the plain string order.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let x: Vec<char> = a.chars().collect();
    let y: Vec<char> = b.chars().collect();
    let (mut i, mut j) = (0, 0);
    while let (Some(&cx), Some(&cy)) = (x.get(i), y.get(j)) {
        if cx.is_ascii_digit() && cy.is_ascii_digit() {
            let end_x = digit_run_end(&x, i);
            let end_y = digit_run_end(&y, j);
            let run_x = x.get(i..end_x).unwrap_or_default();
            let run_y = y.get(j..end_y).unwrap_or_default();
            let ord = cmp_digits(run_x, run_y);
            if ord != Ordering::Equal {
                return ord;
            }
            i = end_x;
            j = end_y;
            continue;
        }
        let ord = char_class(cx).cmp(&char_class(cy));
        let ord = ord.then_with(|| cx.to_lowercase().cmp(cy.to_lowercase()));
        if ord != Ordering::Equal {
            return ord;
        }
        i += 1;
        j += 1;
    }
    let rest = (i < x.len()).cmp(&(j < y.len()));
    rest.then_with(|| a.cmp(b))
}

fn digit_run_end(s: &[char], from: usize) -> usize {
    let run = s.iter().skip(from).take_while(|c| c.is_ascii_digit());
    from + run.count()
}

fn cmp_digits(a: &[char], b: &[char]) -> Ordering {
    let a = trim_zeros(a);
    let b = trim_zeros(b);
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn trim_zeros(s: &[char]) -> &[char] {
    let start = s.iter().position(|&c| c != '0').unwrap_or(s.len());
    s.get(start..).unwrap_or_default()
}

fn char_class(c: char) -> u8 {
    if c.is_ascii_digit() {
        return 1;
    }
    if c.is_alphanumeric() {
        return 2;
    }
    0
}

/// The same path, component by component (case-insensitive on Windows and macOS).
pub fn same_path(a: &Path, b: &Path) -> bool {
    path_keys(a) == path_keys(b)
}

/// `path` is `base` or inside it, component by component (same case rules as [`same_path`]).
pub fn path_starts_with(path: &Path, base: &Path) -> bool {
    let path = path_keys(path);
    let base = path_keys(base);
    path.starts_with(&base)
}

fn path_keys(p: &Path) -> Vec<String> {
    p.components().map(component_key).collect()
}

fn component_key(c: Component<'_>) -> String {
    let mut key = c.as_os_str().to_string_lossy().into_owned();
    if cfg!(windows) {
        key = key.replace('/', "\\");
    }
    if cfg!(any(windows, target_os = "macos")) {
        key = key.to_lowercase();
    }
    key
}

/// A path as text (lossy).
pub fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn natural_order() {
        let mut names = vec!["b.txt", "a.txt", "blob.dat"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, vec!["a.txt", "b.txt", "blob.dat"]);
        assert_eq!(natural_cmp("file2", "file10"), Ordering::Less);
        assert_eq!(natural_cmp("Zdir", "sub"), Ordering::Greater);
        assert_eq!(natural_cmp("a", "a1"), Ordering::Less);
        assert_eq!(natural_cmp("_x", "1x"), Ordering::Less);
        assert_eq!(natural_cmp("1x", "ax"), Ordering::Less);
        assert_eq!(natural_cmp("x007", "x7"), "x007".cmp("x7"));
        assert_eq!(natural_cmp("same", "same"), Ordering::Equal);
    }

    #[test]
    fn path_comparison() {
        let base = std::env::temp_dir().join("proj");
        let inside = base.join("src").join("a.ts");
        let sibling = std::env::temp_dir().join("proj2").join("a.ts");
        assert!(path_starts_with(&inside, &base));
        assert!(path_starts_with(&base, &base));
        assert!(!path_starts_with(&sibling, &base));
        assert!(!path_starts_with(&base, &inside));
        assert!(same_path(&base, &base.join(".")));
        let upper = PathBuf::from(display(&base).to_uppercase());
        let insensitive = cfg!(any(windows, target_os = "macos"));
        assert_eq!(same_path(&base, &upper), insensitive);
    }

    #[test]
    fn atomic_write_replaces_a_file() {
        let dir = temp("util-atomic");
        let file = dir.join("sub").join("x.json");
        atomic_write(&file, b"one").unwrap();
        atomic_write(&file, b"two").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"two");
        let left = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(left, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn json_with_a_bom() {
        let dir = temp("util-json");
        let file = dir.join("config.json");
        std::fs::write(&file, b"\xEF\xBB\xBF{\"machineId\":\"abc\"}").unwrap();
        let v = read_json(&file).unwrap();
        assert_eq!(v["machineId"], "abc");
        std::fs::write(&file, b"{nope").unwrap();
        assert!(read_json(&file).is_none());
        assert!(load_json(&file).is_err());
        assert!(!file.exists());
        assert_eq!(load_json(&file).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn encodings() {
        assert_eq!(hex(&[0x00, 0x9f, 0xff]), "009fff");
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(b"foobar"), "Zm9vYmFy");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        let digest = hex(&sha256(b"abc"));
        let want = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(digest, want);
        let a = random_bytes::<32>().unwrap();
        let b = random_bytes::<32>().unwrap();
        assert_ne!(a, b);
    }

    #[test]
    fn file_hash_matches_bytes() {
        let dir = temp("util-hash");
        let file = dir.join("big.bin");
        let bytes: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&file, &bytes).unwrap();
        assert_eq!(sha256_file(&file).unwrap(), sha256(&bytes));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
