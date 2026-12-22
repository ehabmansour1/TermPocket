//! Saved PCs: hosts.json in the app config dir.
//!
//! Only `{id, name, url, lastUsed}` per PC. Pairing tokens never go into this file: the app keeps
//! them in the OS keychain (commands.rs).

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "hosts.json";
const FILE_VERSION: u32 = 1;
const MAX_ID: usize = 64;
const MAX_NAME: usize = 80;
const MAX_URL: usize = 2048;
const MAX_TOKEN: usize = 1024;

/// A saved PC as the launcher sees it. `url` is `http(s)://host[:port]`: no path, no final slash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    pub id: String,
    pub name: String,
    pub url: String,
    /// Milliseconds since the Unix epoch (like `Date.now()`), null until first opened.
    #[serde(default)]
    pub last_used: Option<u64>,
}

/// `host_save` input: a new PC (no id) or changes to a saved one.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInput {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
    pub url: String,
    /// Absent: keep the stored token. Empty: forget it. Otherwise: store it in the keychain.
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct HostsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    hosts: Vec<Host>,
}

/// What host_save does with the PC's keychain entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenChange {
    Keep,
    Set(String),
    Clear,
}

// ------------------------------------------------------------------------------------------------
// Validation
// ------------------------------------------------------------------------------------------------

/// Absent: keep the stored token. Blank: forget it. Otherwise: store it (trimmed).
pub fn token_change(token: Option<&str>) -> Result<TokenChange, String> {
    let Some(token) = token.map(str::trim) else {
        return Ok(TokenChange::Keep);
    };
    if token.is_empty() {
        return Ok(TokenChange::Clear);
    }
    if token.len() > MAX_TOKEN || token.chars().any(char::is_control) {
        return Err("That pairing token is not valid".into());
    }
    Ok(TokenChange::Set(token.to_string()))
}

/// The saved form of an address: `http(s)://host[:port]`.
///
/// Lower-case host, default port dropped, no trailing slash. Paths, queries, fragments and
/// credentials are refused with a message for the user: the app adds `/ws` itself.
fn normalize_url(input: &str) -> Result<String, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("Enter the PC's address".into());
    }
    if text.len() > MAX_URL {
        return Err("That address is too long".into());
    }
    let parsed = match url::Url::parse(text) {
        Ok(parsed) => parsed,
        Err(e) => return Err(format!("Not a valid address: {e}")),
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("The address must start with http:// or https://".into());
    }
    if parsed.host().is_none() {
        return Err("The address has no host name".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Leave the user name and password out".into());
    }
    let extra = parsed.query().is_some() || parsed.fragment().is_some();
    if extra || !parsed.path().trim_matches('/').is_empty() {
        return Err("Remove the path: use https://host[:port] only".into());
    }
    Ok(parsed.origin().ascii_serialization())
}

fn clean_name(name: &str, url: &str) -> Result<String, String> {
    let name = name.trim();
    if name.chars().any(char::is_control) {
        return Err("The name contains control characters".into());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!("The name is too long (max {MAX_NAME})"));
    }
    if name.is_empty() {
        // Default: the address without its scheme ("pc.example.com", "127.0.0.1:8765").
        let bare = url.split_once("://").map_or(url, |(_, rest)| rest);
        return Ok(bare.to_string());
    }
    Ok(name.to_string())
}

fn id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Ids name keychain entries, so keep them short and plain.
pub fn check_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > MAX_ID || !id.bytes().all(id_char) {
        return Err("Invalid host id".into());
    }
    Ok(())
}

// ------------------------------------------------------------------------------------------------
// hosts.json
// ------------------------------------------------------------------------------------------------

/// The saved PCs, most recently used first.
pub fn list(path: &Path) -> Result<Vec<Host>, String> {
    let mut hosts = read_hosts(path)?;
    hosts.sort_by(by_recent);
    Ok(hosts)
}

/// Adds or updates a PC (tokens are the caller's business).
///
/// Without an id, a PC with the same address is updated instead of saving a duplicate.
pub fn save(path: &Path, input: &HostInput) -> Result<Host, String> {
    let url = normalize_url(&input.url)?;
    let name = clean_name(&input.name, &url)?;
    if let Some(id) = &input.id {
        check_id(id)?;
    }
    let mut hosts = read_hosts(path)?;
    let index = match &input.id {
        Some(id) => hosts.iter().position(|h| h.id == *id),
        None => hosts.iter().position(|h| h.url == url),
    };
    let host = match index {
        Some(i) => {
            let host = &mut hosts[i];
            host.name = name;
            host.url = url;
            host.clone()
        }
        None => {
            let id = input.id.clone().unwrap_or_else(new_id);
            let host = Host {
                id,
                name,
                url,
                last_used: None,
            };
            hosts.push(host.clone());
            host
        }
    };
    write_hosts(path, hosts)?;
    Ok(host)
}

/// Forgets a PC (unknown ids are fine).
pub fn remove(path: &Path, id: &str) -> Result<(), String> {
    let mut hosts = read_hosts(path)?;
    let before = hosts.len();
    hosts.retain(|h| h.id != id);
    if hosts.len() == before {
        return Ok(());
    }
    write_hosts(path, hosts)
}

/// Sets `lastUsed`; false when the id is unknown.
pub fn touch(path: &Path, id: &str, now: u64) -> Result<bool, String> {
    let mut hosts = read_hosts(path)?;
    let Some(host) = hosts.iter_mut().find(|h| h.id == id) else {
        return Ok(false);
    };
    host.last_used = Some(now);
    write_hosts(path, hosts)?;
    Ok(true)
}

fn read_hosts(path: &Path) -> Result<Vec<Host>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
    };
    if let Some(hosts) = parse_hosts(&text) {
        return Ok(hosts);
    }
    // Keep a garbled file for the user to inspect instead of overwriting it on the next save.
    let _ = fs::rename(path, path.with_extension("json.corrupt"));
    Ok(Vec::new())
}

/// The valid entries of hosts.json, or None when the file is not JSON of the expected shape.
fn parse_hosts(text: &str) -> Option<Vec<Host>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let file: HostsFile = serde_json::from_str(text).ok()?;
    let mut hosts: Vec<Host> = Vec::new();
    for host in file.hosts {
        let valid = check_id(&host.id).is_ok() && normalize_url(&host.url).is_ok();
        if valid && !hosts.iter().any(|h| h.id == host.id) {
            hosts.push(host);
        }
    }
    Some(hosts)
}

/// Writes through a temp file and a rename, so a crash never leaves half a file.
fn write_hosts(path: &Path, hosts: Vec<Host>) -> Result<(), String> {
    let file = HostsFile {
        version: FILE_VERSION,
        hosts,
    };
    let mut text = serde_json::to_string_pretty(&file).map_err(err_text)?;
    text.push('\n');
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(err_text)?;
    }
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(err_text)?;
    fs::rename(tmp, path).map_err(err_text)
}

/// Most recently used first, never-used PCs last, then by name.
fn by_recent(a: &Host, b: &Host) -> Ordering {
    let names = a.name.to_lowercase().cmp(&b.name.to_lowercase());
    b.last_used.cmp(&a.last_used).then(names)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Milliseconds since the Unix epoch, like `Date.now()`.
pub fn now_ms() -> u64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    let ms = elapsed.unwrap_or_default().as_millis();
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn err_text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    fn temp_file(name: &str) -> PathBuf {
        let unique = format!("termpocket-desktop-test-{}", new_id());
        std::env::temp_dir().join(unique).join(name)
    }

    #[test]
    fn normalizes_urls() {
        let want = "https://pc.example.com";
        let same = [
            "https://pc.example.com",
            "  https://PC.Example.com/  ",
            "https://pc.example.com:443",
            "https://pc.example.com//",
        ];
        for input in same {
            assert_eq!(normalize_url(input).as_deref(), Ok(want), "{input}");
        }
        let kept = [
            "http://127.0.0.1:8765",
            "http://[::1]:8765",
            "https://pc.example.com:8443",
            "https://pc.tailnet.ts.net",
        ];
        for input in kept {
            assert_eq!(normalize_url(input).as_deref(), Ok(input));
        }
    }

    #[test]
    fn refuses_bad_urls() {
        let long = format!("https://{}.example.com", "a".repeat(MAX_URL));
        let bad = [
            "",
            "   ",
            "pc.example.com",
            "localhost:8765",
            "ftp://pc.example.com",
            "file:///C:/Users",
            "javascript:alert(1)",
            "https://user:pw@pc.example.com",
            "https://pc.example.com/ws",
            "https://pc.example.com/?token=x",
            "https://pc.example.com/#token=x",
            long.as_str(),
        ];
        for input in bad {
            assert!(normalize_url(input).is_err(), "{input}");
        }
    }

    #[test]
    fn checks_ids_names_and_tokens() {
        assert!(check_id("a1B2-c3_d4").is_ok());
        assert!(check_id("").is_err());
        assert!(check_id("../x").is_err());
        assert!(check_id(&"a".repeat(MAX_ID + 1)).is_err());
        let url = "https://pc.example.com";
        assert_eq!(clean_name("  Office  ", url).as_deref(), Ok("Office"));
        assert_eq!(clean_name("", url).as_deref(), Ok("pc.example.com"));
        assert!(clean_name("a\nb", url).is_err());
        assert!(clean_name(&"n".repeat(MAX_NAME + 1), url).is_err());
        assert_eq!(token_change(None), Ok(TokenChange::Keep));
        assert_eq!(token_change(Some(" ")), Ok(TokenChange::Clear));
        let set = TokenChange::Set("abc".into());
        assert_eq!(token_change(Some(" abc ")), Ok(set));
        assert!(token_change(Some("a\u{0}b")).is_err());
    }

    #[test]
    fn hosts_round_trip() {
        let path = temp_file(FILE_NAME);
        assert_eq!(list(&path), Ok(Vec::new()));

        let office = HostInput {
            name: "Office PC".into(),
            url: "https://pc.example.com/".into(),
            token: Some("secret-token-never-on-disk".into()),
            ..HostInput::default()
        };
        let saved = save(&path, &office).unwrap();
        assert_eq!(saved.name, "Office PC");
        assert_eq!(saved.url, "https://pc.example.com");
        assert_eq!(saved.last_used, None);
        assert!(check_id(&saved.id).is_ok());

        // The same address again updates that PC instead of adding a second one.
        let renamed = HostInput {
            name: "Office".into(),
            ..office
        };
        let again = save(&path, &renamed).unwrap();
        assert_eq!(again.id, saved.id);
        assert_eq!(again.name, "Office");

        let this_pc = HostInput {
            url: "http://127.0.0.1:8765".into(),
            ..HostInput::default()
        };
        let local = save(&path, &this_pc).unwrap();
        assert_eq!(local.name, "127.0.0.1:8765");
        assert_ne!(local.id, saved.id);

        assert_eq!(touch(&path, &local.id, 42), Ok(true));
        assert_eq!(touch(&path, "missing", 42), Ok(false));
        let hosts = list(&path).unwrap();
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0].id, local.id);
        assert_eq!(hosts[0].last_used, Some(42));
        assert_eq!(hosts[1], again);

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret-token"));
        assert!(text.contains("\"lastUsed\": 42"));

        remove(&path, &saved.id).unwrap();
        remove(&path, "missing").unwrap();
        assert_eq!(list(&path).unwrap().len(), 1);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn garbled_file_is_kept_aside() {
        let path = temp_file(FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(list(&path), Ok(Vec::new()));
        assert!(path.with_extension("json.corrupt").exists());
        assert!(!path.exists());

        // Invalid entries are dropped, valid ones kept.
        let text = r#"{"hosts": [
            {"id": "ok-1", "name": "A", "url": "https://pc.example.com"},
            {"id": "../bad", "name": "B", "url": "https://pc.example.com"},
            {"id": "ok-2", "name": "C", "url": "ftp://pc.example.com"}
        ]}"#;
        fs::write(&path, text).unwrap();
        let hosts = list(&path).unwrap();
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].id, "ok-1");
        assert_eq!(hosts[0].last_used, None);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
