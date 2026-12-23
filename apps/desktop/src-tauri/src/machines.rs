//! Saved PCs ("machines"): `machines.json` in the config folder, and how to reach this PC.
//!
//! Only `{id, name, url, lastUsed}` per PC. Pairing tokens never go into this file: the app keeps
//! them in the OS keychain (commands.rs). "This PC" is not saved: it is the engine on loopback,
//! listed first with the id [`LOCAL_ID`], and its token is read from the engine's `config.json`.
//!
//! The M0 app kept the same list in `hosts.json` in its own config folder (the old identifier);
//! [`import_m0`] copies it over once.

use std::cmp::Ordering;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FILE_NAME: &str = "machines.json";
/// The M0 file name (in the M0 app's config folder).
pub const M0_FILE_NAME: &str = "hosts.json";
/// The id of this PC in `machines_list` and `machine_connect`; never saved.
pub const LOCAL_ID: &str = "local";
/// The engine's default port (DEFAULTS.port in agent/src/config.js).
pub const DEFAULT_PORT: u16 = 8765;

const FILE_VERSION: u32 = 1;
const MAX_ID: usize = 64;
const MAX_NAME: usize = 80;
const MAX_URL: usize = 2048;
const MAX_TOKEN: usize = 1024;
/// The agent's shortest acceptable token (config.js regenerates anything shorter).
const MIN_LOCAL_TOKEN: usize = 16;

/// A PC as the windows see it. `url` is `http(s)://host[:port]`: no path, no final slash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub url: String,
    /// Milliseconds since the Unix epoch (like `Date.now()`), null until first opened.
    #[serde(default)]
    pub last_used: Option<u64>,
    /// True only for this PC's entry (never true in the file).
    #[serde(default, skip_deserializing)]
    pub local: bool,
}

/// `machine_save` input: a new PC (no id) or changes to a saved one.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineInput {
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
struct MachinesFile {
    #[serde(default)]
    version: u32,
    #[serde(default, alias = "hosts")]
    machines: Vec<Machine>,
}

/// What machine_save does with the PC's keychain entry.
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

/// Ids name keychain entries, so keep them short and plain. "local" is this PC, never saved.
pub fn check_id(id: &str) -> Result<(), String> {
    if id == LOCAL_ID {
        return Err("This PC cannot be changed here".into());
    }
    if id.is_empty() || id.len() > MAX_ID || !id.bytes().all(id_char) {
        return Err("Invalid machine id".into());
    }
    Ok(())
}

/// The WebSocket URL of a saved PC: `http` → `ws`, `https` → `wss`, plus `/ws`.
pub fn ws_url(url: &str) -> Result<String, String> {
    let origin = normalize_url(url)?;
    if let Some(rest) = origin.strip_prefix("https://") {
        return Ok(format!("wss://{rest}/ws"));
    }
    if let Some(rest) = origin.strip_prefix("http://") {
        return Ok(format!("ws://{rest}/ws"));
    }
    Err("The address must start with http:// or https://".into())
}

// ------------------------------------------------------------------------------------------------
// machines.json
// ------------------------------------------------------------------------------------------------

/// The saved PCs, most recently used first.
pub fn list(path: &Path) -> Result<Vec<Machine>, String> {
    let mut machines = read_machines(path)?;
    machines.sort_by(by_recent);
    Ok(machines)
}

/// One saved PC, or None.
pub fn get(path: &Path, id: &str) -> Result<Option<Machine>, String> {
    let machines = read_machines(path)?;
    Ok(machines.into_iter().find(|m| m.id == id))
}

/// Adds or updates a PC (tokens are the caller's business).
///
/// Without an id, a PC with the same address is updated instead of saving a duplicate.
pub fn save(path: &Path, input: &MachineInput) -> Result<Machine, String> {
    let url = normalize_url(&input.url)?;
    let name = clean_name(&input.name, &url)?;
    if let Some(id) = &input.id {
        check_id(id)?;
    }
    let mut machines = read_machines(path)?;
    let index = match &input.id {
        Some(id) => machines.iter().position(|m| m.id == *id),
        None => machines.iter().position(|m| m.url == url),
    };
    let machine = match index {
        Some(i) => {
            let machine = &mut machines[i];
            machine.name = name;
            machine.url = url;
            machine.clone()
        }
        None => {
            let id = input.id.clone().unwrap_or_else(new_id);
            let machine = Machine {
                id,
                name,
                url,
                last_used: None,
                local: false,
            };
            machines.push(machine.clone());
            machine
        }
    };
    write_machines(path, machines)?;
    Ok(machine)
}

/// Forgets a PC (unknown ids are fine).
pub fn remove(path: &Path, id: &str) -> Result<(), String> {
    let mut machines = read_machines(path)?;
    let before = machines.len();
    machines.retain(|m| m.id != id);
    if machines.len() == before {
        return Ok(());
    }
    write_machines(path, machines)
}

/// Sets `lastUsed`; false when the id is unknown.
pub fn touch(path: &Path, id: &str, now: u64) -> Result<bool, String> {
    let mut machines = read_machines(path)?;
    let Some(machine) = machines.iter_mut().find(|m| m.id == id) else {
        return Ok(false);
    };
    machine.last_used = Some(now);
    write_machines(path, machines)?;
    Ok(true)
}

/// Copies the M0 app's `hosts.json` to `machines.json`, once.
///
/// Nothing happens when `machines.json` exists already or there is no M0 file. Returns how many
/// PCs were imported. Their keychain entries keep working: same ids, same keychain service.
pub fn import_m0(path: &Path, m0_file: &Path) -> Result<usize, String> {
    if path.exists() {
        return Ok(0);
    }
    let text = match fs::read_to_string(m0_file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(format!("Cannot read {}: {e}", m0_file.display())),
    };
    let machines = parse_machines(&text).unwrap_or_default();
    let count = machines.len();
    write_machines(path, machines)?;
    Ok(count)
}

fn read_machines(path: &Path) -> Result<Vec<Machine>, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
    };
    if let Some(machines) = parse_machines(&text) {
        return Ok(machines);
    }
    // Keep a garbled file for the user to inspect instead of overwriting it on the next save.
    let _ = fs::rename(path, path.with_extension("json.corrupt"));
    Ok(Vec::new())
}

/// The valid entries of machines.json (or the M0 hosts.json), or None when it is not JSON of the
/// expected shape.
fn parse_machines(text: &str) -> Option<Vec<Machine>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let file: MachinesFile = serde_json::from_str(text).ok()?;
    let mut machines: Vec<Machine> = Vec::new();
    for machine in file.machines {
        let valid = check_id(&machine.id).is_ok() && normalize_url(&machine.url).is_ok();
        if valid && !machines.iter().any(|m| m.id == machine.id) {
            machines.push(machine);
        }
    }
    Some(machines)
}

/// Writes through a temp file and a rename, so a crash never leaves half a file.
fn write_machines(path: &Path, machines: Vec<Machine>) -> Result<(), String> {
    let file = MachinesFile {
        version: FILE_VERSION,
        machines,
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
fn by_recent(a: &Machine, b: &Machine) -> Ordering {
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

// ------------------------------------------------------------------------------------------------
// This PC
// ------------------------------------------------------------------------------------------------

/// What the engine's config.json says about reaching it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalConfig {
    /// Where to connect: `127.0.0.1` unless the engine listens on one specific address.
    pub host: String,
    pub port: u16,
    /// The pairing token; None until the engine has written one.
    pub token: Option<String>,
}

impl LocalConfig {
    /// `http://<host>:<port>`.
    pub fn url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    /// `ws://<host>:<port>/ws`.
    pub fn ws_url(&self) -> String {
        format!("ws://{}:{}/ws", self.host, self.port)
    }
}

impl Default for LocalConfig {
    fn default() -> Self {
        LocalConfig {
            host: "127.0.0.1".into(),
            port: DEFAULT_PORT,
            token: None,
        }
    }
}

/// The engine's config.json in `config_dir`; defaults when it is missing or unreadable.
pub fn local_config(config_dir: &Path) -> LocalConfig {
    let file = config_dir.join("config.json");
    let text = fs::read_to_string(file).unwrap_or_default();
    parse_local_config(&text).unwrap_or_default()
}

/// Port, token and address from config.json text; None when it is not JSON of the right shape.
pub fn parse_local_config(text: &str) -> Option<LocalConfig> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let config: Value = serde_json::from_str(text).ok()?;
    let config = config.as_object()?;
    let token = config.get("token").and_then(Value::as_str);
    let token = token.filter(|t| t.len() >= MIN_LOCAL_TOKEN);
    // The agent takes Number(config.port), so a numeric string works too.
    let port = match config.get("port") {
        None => u64::from(DEFAULT_PORT),
        Some(Value::Number(n)) => n.as_u64()?,
        Some(Value::String(s)) => s.trim().parse().ok()?,
        Some(_) => return None,
    };
    // Port 0 means "any free port": nothing to connect to from here.
    let port = u16::try_from(port).ok().filter(|p| *p != 0)?;
    let host = config.get("host").and_then(Value::as_str);
    Some(LocalConfig {
        host: connect_host(host),
        port,
        token: token.map(str::to_string),
    })
}

/// Where to reach the engine: 127.0.0.1 unless config.host is one specific address.
///
/// An agent bound to a Tailscale or LAN IP (`"host": "100.x.y.z"`) or to `::1` does not answer on
/// 127.0.0.1. Wildcards (0.0.0.0, ::) and names (localhost, ...) mean loopback works.
pub fn connect_host(host: Option<&str>) -> String {
    let bare = host.unwrap_or("").trim();
    let bare = bare.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) if ip.is_unspecified() => "127.0.0.1".to_string(),
        Ok(IpAddr::V4(v4)) => v4.to_string(),
        Ok(IpAddr::V6(v6)) => format!("[{v6}]"),
        Err(_) => "127.0.0.1".to_string(),
    }
}

/// This PC's name for the machines list: the computer name, else "This PC".
pub fn this_pc_name() -> String {
    let name = computer_name().unwrap_or_default();
    let name = name.trim().trim_end_matches(".local");
    if name.is_empty() || name.chars().any(char::is_control) {
        return "This PC".to_string();
    }
    name.chars().take(MAX_NAME).collect()
}

#[cfg(windows)]
fn computer_name() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

#[cfg(not(windows))]
fn computer_name() -> Option<String> {
    // macOS: the friendly name from System Settings ("Alex's MacBook"), else the host name.
    let scutil = std::process::Command::new("scutil")
        .args(["--get", "ComputerName"])
        .output();
    if let Ok(out) = scutil {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !name.is_empty() {
            return Some(name);
        }
    }
    let out = std::process::Command::new("hostname").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    const TOKEN: &str = "0123456789abcdefXYZ";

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
    fn websocket_urls() {
        let wss = ws_url("https://pc.example.com");
        assert_eq!(wss.as_deref(), Ok("wss://pc.example.com/ws"));
        let ws = ws_url("http://127.0.0.1:8765/");
        assert_eq!(ws.as_deref(), Ok("ws://127.0.0.1:8765/ws"));
        assert!(ws_url("ftp://pc.example.com").is_err());
    }

    #[test]
    fn checks_ids_names_and_tokens() {
        assert!(check_id("a1B2-c3_d4").is_ok());
        assert!(check_id("").is_err());
        assert!(check_id("local").is_err());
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
    fn machines_round_trip() {
        let path = temp_file(FILE_NAME);
        assert_eq!(list(&path), Ok(Vec::new()));

        let office = MachineInput {
            name: "Office PC".into(),
            url: "https://pc.example.com/".into(),
            token: Some("secret-token-never-on-disk".into()),
            ..MachineInput::default()
        };
        let saved = save(&path, &office).unwrap();
        assert_eq!(saved.name, "Office PC");
        assert_eq!(saved.url, "https://pc.example.com");
        assert_eq!(saved.last_used, None);
        assert!(!saved.local);
        assert!(check_id(&saved.id).is_ok());

        // The same address again updates that PC instead of adding a second one.
        let renamed = MachineInput {
            name: "Office".into(),
            ..office
        };
        let again = save(&path, &renamed).unwrap();
        assert_eq!(again.id, saved.id);
        assert_eq!(again.name, "Office");

        let lan_pc = MachineInput {
            url: "http://192.168.1.20:8765".into(),
            ..MachineInput::default()
        };
        let lan = save(&path, &lan_pc).unwrap();
        assert_eq!(lan.name, "192.168.1.20:8765");
        assert_ne!(lan.id, saved.id);

        let as_local = MachineInput {
            id: Some(LOCAL_ID.into()),
            ..lan_pc
        };
        assert!(save(&path, &as_local).is_err());

        assert_eq!(touch(&path, &lan.id, 42), Ok(true));
        assert_eq!(touch(&path, "missing", 42), Ok(false));
        let machines = list(&path).unwrap();
        assert_eq!(machines.len(), 2);
        assert_eq!(machines[0].id, lan.id);
        assert_eq!(machines[0].last_used, Some(42));
        assert_eq!(machines[1], again);
        assert_eq!(get(&path, &lan.id).unwrap().unwrap().id, lan.id);
        assert_eq!(get(&path, "missing"), Ok(None));

        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("secret-token"));
        assert!(text.contains("\"lastUsed\": 42"));
        assert!(text.contains("\"machines\""));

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

        // Invalid entries are dropped, valid ones kept; "local" is never a saved id.
        let text = r#"{"machines": [
            {"id": "ok-1", "name": "A", "url": "https://pc.example.com"},
            {"id": "../bad", "name": "B", "url": "https://pc.example.com"},
            {"id": "local", "name": "L", "url": "https://pc.example.com"},
            {"id": "ok-2", "name": "C", "url": "ftp://pc.example.com"}
        ]}"#;
        fs::write(&path, text).unwrap();
        let machines = list(&path).unwrap();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].id, "ok-1");
        assert_eq!(machines[0].last_used, None);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn imports_m0_hosts_once() {
        let path = temp_file(FILE_NAME);
        let dir = path.parent().unwrap().to_path_buf();
        let m0 = dir.join("m0").join(M0_FILE_NAME);

        // No M0 file: nothing imported, and no machines.json is created.
        assert_eq!(import_m0(&path, &m0), Ok(0));
        assert!(!path.exists());

        fs::create_dir_all(m0.parent().unwrap()).unwrap();
        let text = r#"{"version": 1, "hosts": [
            {"id": "abc", "name": "Office", "url": "https://pc.example.com", "lastUsed": 7}
        ]}"#;
        fs::write(&m0, text).unwrap();
        assert_eq!(import_m0(&path, &m0), Ok(1));
        let machines = list(&path).unwrap();
        assert_eq!(machines.len(), 1);
        assert_eq!(machines[0].id, "abc");
        assert_eq!(machines[0].last_used, Some(7));

        // Once only: a later delete is not undone by importing again.
        remove(&path, "abc").unwrap();
        assert_eq!(import_m0(&path, &m0), Ok(0));
        assert_eq!(list(&path).unwrap().len(), 0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_local_config() {
        let text = format!("\u{feff}{{\"port\": 9000, \"token\": \"{TOKEN}\"}}");
        let local = parse_local_config(&text).unwrap();
        assert_eq!(local.url(), "http://127.0.0.1:9000");
        assert_eq!(local.ws_url(), "ws://127.0.0.1:9000/ws");
        assert_eq!(local.token.as_deref(), Some(TOKEN));

        let text = format!("{{\"token\": \"{TOKEN}\", \"host\": \"0.0.0.0\"}}");
        let local = parse_local_config(&text).unwrap();
        assert_eq!(local.url(), "http://127.0.0.1:8765");

        let text = format!("{{\"port\": \" 8800\", \"token\": \"{TOKEN}\"}}");
        let local = parse_local_config(&text).unwrap();
        assert_eq!(local.port, 8800);

        // An agent bound to one address is reached there.
        let text = format!("{{\"token\": \"{TOKEN}\", \"host\": \"100.64.0.7\"}}");
        let local = parse_local_config(&text).unwrap();
        assert_eq!(local.url(), "http://100.64.0.7:8765");

        // A short token is not a token (the agent replaces it on start).
        let text = "{\"port\": 8765, \"token\": \"short\"}";
        assert_eq!(parse_local_config(text).unwrap().token, None);
    }

    #[test]
    fn ignores_unusable_local_config() {
        let bad = [
            String::new(),
            "not json".to_string(),
            "[]".to_string(),
            format!("{{\"port\": 0, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": 70000, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": -1, \"token\": \"{TOKEN}\"}}"),
            format!("{{\"port\": null, \"token\": \"{TOKEN}\"}}"),
        ];
        for text in &bad {
            assert_eq!(parse_local_config(text), None, "{text}");
        }
        let missing = temp_file("config.json");
        let local = local_config(missing.parent().unwrap());
        assert_eq!(local, LocalConfig::default());
    }

    #[test]
    fn picks_the_address_to_connect_to() {
        let cases = [
            (None, "127.0.0.1"),
            (Some("127.0.0.1"), "127.0.0.1"),
            (Some("0.0.0.0"), "127.0.0.1"),
            (Some("::"), "127.0.0.1"),
            (Some("localhost"), "127.0.0.1"),
            (Some("mypc"), "127.0.0.1"),
            (Some("::1"), "[::1]"),
            (Some("[::1]"), "[::1]"),
            (Some(" 192.168.1.20 "), "192.168.1.20"),
        ];
        for (host, want) in cases {
            assert_eq!(connect_host(host), want, "{host:?}");
        }
    }

    #[test]
    fn names_this_pc() {
        let name = this_pc_name();
        assert!(!name.is_empty());
        assert!(!name.ends_with(".local"));
    }
}
