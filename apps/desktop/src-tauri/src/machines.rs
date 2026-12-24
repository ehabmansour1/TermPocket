//! Saved PCs ("machines"): `machines.json` in the config folder, and how to reach this PC.
//!
//! Per PC (file version 2): `{id, name, url, machineId?, routes: {tailscale?, relay?, manual?},
//! deviceId?, lastUsed}`. `routes` are the origins the PC can be reached on; `url` is always one of
//! them (manual, else relay, else Tailscale), so older app versions that read only `url` keep
//! working. Version 1 files (`url` only) read as a manual route. Pairing tokens never go into this
//! file: the app keeps them in the OS keychain (commands.rs). "This PC" is not saved: it is the
//! engine on loopback, listed first with the id [`LOCAL_ID`], and its token is read from the
//! engine's `config.json`.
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
/// The engine's default port (tp-door config.rs; DEFAULTS.port of the 1.x agent).
pub const DEFAULT_PORT: u16 = 8765;

/// The version written; versions 1 and 2 are read.
pub const FILE_VERSION: u32 = 2;
const MAX_ID: usize = 64;
const MAX_NAME: usize = 80;
const MAX_URL: usize = 2048;
const MAX_TOKEN: usize = 1024;
/// The agent's shortest acceptable token (config.js regenerates anything shorter).
const MIN_LOCAL_TOKEN: usize = 16;
/// Length limits of an engine's machine id (tp-door config.rs; `MACHINE_RE` of the 1.x agent).
const MIN_MACHINE_ID: usize = 8;
const MAX_MACHINE_ID: usize = 64;
/// A device id is `d_` and 26 characters of this alphabet (Crockford base32).
const DEVICE_ALPHABET: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const DEVICE_ID_LEN: usize = 26;
/// The device id of a PC reached with its master token ("legacy pairing").
const LEGACY_DEVICE: &str = "legacy";

/// The origins a PC can be reached on, each `http(s)://host[:port]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Routes {
    /// The PC's Tailscale name (`https://pc.tailnet.ts.net`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<String>,
    /// The relay both PCs use (`https://pc.example.com`); the window adds `?m=<machineId>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    /// An address the user typed (a LAN address, an M0/M2 PC).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manual: Option<String>,
}

impl Routes {
    fn is_empty(&self) -> bool {
        self.tailscale.is_none() && self.relay.is_none() && self.manual.is_none()
    }

    /// The address older app versions read: manual, else relay, else Tailscale.
    fn primary(&self) -> Option<String> {
        let first = self.manual.as_ref().or(self.relay.as_ref());
        first.or(self.tailscale.as_ref()).cloned()
    }

    /// Reading: every route normalised, invalid ones dropped.
    fn cleaned(&self) -> Routes {
        Routes {
            tailscale: valid_route(self.tailscale.as_deref()),
            relay: valid_route(self.relay.as_deref()),
            manual: valid_route(self.manual.as_deref()),
        }
    }

    /// Saving: every route normalised; an invalid one is an error. Blank means none.
    fn checked(&self) -> Result<Routes, String> {
        Ok(Routes {
            tailscale: checked_route(self.tailscale.as_deref())?,
            relay: checked_route(self.relay.as_deref())?,
            manual: checked_route(self.manual.as_deref())?,
        })
    }
}

fn valid_route(url: Option<&str>) -> Option<String> {
    normalize_url(url?).ok()
}

fn checked_route(url: Option<&str>) -> Result<Option<String>, String> {
    match url.map(str::trim) {
        None | Some("") => Ok(None),
        Some(text) => normalize_url(text).map(Some),
    }
}

/// A PC as the windows see it. `url` is `http(s)://host[:port]`: no path, no final slash.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Machine {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Always a valid origin: the manual route, else the relay, else Tailscale (older app versions
    /// read only this).
    #[serde(default)]
    pub url: String,
    /// The PC's engine id (config.json `machineId`), learned when pairing or connecting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default)]
    pub routes: Routes,
    /// This computer's device id on that PC (`d_…`, or `legacy` for a master token).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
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
    /// The manual route (an address the user typed). Absent: unchanged.
    #[serde(default)]
    pub url: Option<String>,
    /// Absent: unchanged. Empty: forget it.
    #[serde(default)]
    pub machine_id: Option<String>,
    /// Present: replaces all three routes.
    #[serde(default)]
    pub routes: Option<Routes>,
    /// Absent: unchanged. Empty: forget it.
    #[serde(default)]
    pub device_id: Option<String>,
    /// Absent: keep the stored token. Empty: forget it. Otherwise: store it in the keychain.
    #[serde(default)]
    pub token: Option<String>,
}

/// One way to reach a PC: `{kind: "tailscale"|"relay"|"manual"|"local", wsUrl}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteUrl {
    pub kind: String,
    pub ws_url: String,
}

/// What `save` does with an optional text field: leave it, clear it, or set it.
enum Change {
    Keep,
    Clear,
    Set(String),
}

impl Change {
    fn apply(self, slot: &mut Option<String>) {
        match self {
            Change::Keep => {}
            Change::Clear => *slot = None,
            Change::Set(value) => *slot = Some(value),
        }
    }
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

/// An engine's machine id: `^[0-9A-Za-z_-]{8,64}$` (tp-door config.rs; `MACHINE_RE` of 1.x).
pub fn check_machine_id(id: &str) -> Result<(), String> {
    let long_enough = (MIN_MACHINE_ID..=MAX_MACHINE_ID).contains(&id.len());
    if long_enough && id.bytes().all(id_char) {
        return Ok(());
    }
    Err("Invalid PC id (machineId)".into())
}

/// A device id a PC gave this computer: `d_` and 26 Crockford base32 characters.
pub fn is_paired_device_id(id: &str) -> bool {
    let Some(body) = id.strip_prefix("d_") else {
        return false;
    };
    let alphabet = DEVICE_ALPHABET.as_bytes();
    body.len() == DEVICE_ID_LEN && body.bytes().all(|b| alphabet.contains(&b))
}

/// `legacy` (a master token) or a paired device id.
fn check_device_id(id: &str) -> Result<(), String> {
    if id == LEGACY_DEVICE || is_paired_device_id(id) {
        return Ok(());
    }
    Err("Invalid device id".into())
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

/// The WebSocket URL of a route; `?m=<machine id>` when given (a relay serving several PCs).
fn route_ws_url(origin: &str, machine_id: Option<&str>) -> Result<String, String> {
    let plain = ws_url(origin)?;
    let Some(id) = machine_id else {
        return Ok(plain);
    };
    let mut parsed = url::Url::parse(&plain).map_err(err_text)?;
    parsed.query_pairs_mut().append_pair("m", id);
    Ok(parsed.to_string())
}

/// Where a window may connect, in the order it tries them: Tailscale, then the relay
/// (`wss://host/ws?m=<machineId>` when the id is known, else `/ws`), then the manual address.
/// Duplicates (same WebSocket URL) are left out.
pub fn route_ws_urls(m: &Machine) -> Result<Vec<RouteUrl>, String> {
    let machine_id = m.machine_id.as_deref();
    let machine_id = machine_id.filter(|id| check_machine_id(id).is_ok());
    // An entry from before routes existed: its address is the manual route.
    let manual = if m.routes.is_empty() {
        Some(m.url.as_str()).filter(|url| !url.is_empty())
    } else {
        m.routes.manual.as_deref()
    };
    let candidates = [
        ("tailscale", m.routes.tailscale.as_deref(), None),
        ("relay", m.routes.relay.as_deref(), machine_id),
        ("manual", manual, None),
    ];
    let mut routes: Vec<RouteUrl> = Vec::new();
    for (kind, origin, query) in candidates {
        let Some(origin) = origin else {
            continue;
        };
        let ws_url = route_ws_url(origin, query)?;
        if routes.iter().any(|r| r.ws_url == ws_url) {
            continue;
        }
        let kind = kind.to_string();
        routes.push(RouteUrl { kind, ws_url });
    }
    Ok(routes)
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

/// The machine id change of a `save`: refused when it is this PC's own id.
fn machine_id_change(input: Option<&str>, own: Option<&str>) -> Result<Change, String> {
    let Some(id) = input.map(str::trim) else {
        return Ok(Change::Keep);
    };
    if id.is_empty() {
        return Ok(Change::Clear);
    }
    check_machine_id(id)?;
    if own == Some(id) {
        return Err("That is this PC".into());
    }
    Ok(Change::Set(id.to_string()))
}

fn device_id_change(input: Option<&str>) -> Result<Change, String> {
    let Some(id) = input.map(str::trim) else {
        return Ok(Change::Keep);
    };
    if id.is_empty() {
        return Ok(Change::Clear);
    }
    check_device_id(id)?;
    Ok(Change::Set(id.to_string()))
}

/// Where `save` finds the entry to update: by id; else by machine id; else by the manual address
/// (unless that entry is known to be another PC).
fn find_entry(machines: &[Machine], input: &MachineInput, manual: Option<&str>) -> Option<usize> {
    if let Some(id) = &input.id {
        return machines.iter().position(|m| m.id == *id);
    }
    let machine_id = input.machine_id.as_deref().map(str::trim);
    let machine_id = machine_id.filter(|id| !id.is_empty());
    if let Some(wanted) = machine_id {
        let same = |m: &Machine| m.machine_id.as_deref() == Some(wanted);
        if let Some(index) = machines.iter().position(same) {
            return Some(index);
        }
    }
    let manual = manual?;
    let other_pc = |m: &Machine| {
        let saved = m.machine_id.as_deref();
        saved.is_some() && machine_id.is_some() && saved != machine_id
    };
    let same = |m: &Machine| m.routes.manual.as_deref() == Some(manual) && !other_pc(m);
    machines.iter().position(same)
}

/// Adds or updates a PC (tokens are the caller's business).
///
/// Without an id, the PC with the same machine id, else the one with the same manual address, is
/// updated instead of saving a duplicate. `routes` replaces all three routes, then `url` sets the
/// manual one; `url` is recomputed. `own_machine_id` is this PC's: saving it is refused.
pub fn save(
    path: &Path,
    input: &MachineInput,
    own_machine_id: Option<&str>,
) -> Result<Machine, String> {
    if let Some(id) = &input.id {
        check_id(id)?;
    }
    let manual = input.url.as_deref().map(normalize_url).transpose()?;
    let routes = input.routes.as_ref().map(Routes::checked).transpose()?;
    let machine_id = machine_id_change(input.machine_id.as_deref(), own_machine_id)?;
    let device_id = device_id_change(input.device_id.as_deref())?;
    let mut machines = read_machines(path)?;
    let index = find_entry(&machines, input, manual.as_deref());
    let existing = index.and_then(|i| machines.get(i)).cloned();
    let mut machine = existing.unwrap_or_else(|| Machine {
        id: input.id.clone().unwrap_or_else(new_id),
        ..Machine::default()
    });
    if let Some(routes) = routes {
        machine.routes = routes;
    }
    if let Some(manual) = manual {
        machine.routes.manual = Some(manual);
    }
    machine_id.apply(&mut machine.machine_id);
    device_id.apply(&mut machine.device_id);
    let Some(url) = machine.routes.primary() else {
        return Err("Enter the PC's address".into());
    };
    machine.name = clean_name(&input.name, &url)?;
    machine.url = url;
    machine.local = false;
    match index.and_then(|i| machines.get_mut(i)) {
        Some(slot) => *slot = machine.clone(),
        None => machines.push(machine.clone()),
    }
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
    for machine in file.machines.into_iter().filter_map(clean_entry) {
        if !machines.iter().any(|m| m.id == machine.id) {
            machines.push(machine);
        }
    }
    Some(machines)
}

/// A saved entry as the app uses it, or None when it is unusable (bad id, no valid address).
///
/// Invalid routes are dropped; an entry without routes (version 1, or rewritten by an older app
/// version) gets its `url` as the manual route. A bad machine or device id is forgotten, the
/// entry kept. `url` is recomputed from the routes.
fn clean_entry(mut machine: Machine) -> Option<Machine> {
    check_id(&machine.id).ok()?;
    let mut routes = machine.routes.cleaned();
    if routes.is_empty() {
        routes.manual = normalize_url(&machine.url).ok();
    }
    machine.url = routes.primary()?;
    machine.routes = routes;
    let machine_id = machine.machine_id.take();
    machine.machine_id = machine_id.filter(|id| check_machine_id(id).is_ok());
    let device_id = machine.device_id.take();
    machine.device_id = device_id.filter(|id| check_device_id(id).is_ok());
    machine.local = false;
    Some(machine)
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
            url: Some("https://pc.example.com/".into()),
            token: Some("secret-token-never-on-disk".into()),
            ..MachineInput::default()
        };
        let saved = save(&path, &office, None).unwrap();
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
        let again = save(&path, &renamed, None).unwrap();
        assert_eq!(again.id, saved.id);
        assert_eq!(again.name, "Office");

        let lan_pc = MachineInput {
            url: Some("http://192.168.1.20:8765".into()),
            ..MachineInput::default()
        };
        let lan = save(&path, &lan_pc, None).unwrap();
        assert_eq!(lan.name, "192.168.1.20:8765");
        assert_ne!(lan.id, saved.id);

        let as_local = MachineInput {
            id: Some(LOCAL_ID.into()),
            ..lan_pc
        };
        assert!(save(&path, &as_local, None).is_err());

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

    const MACHINE_A: &str = "01JFAAAAAAAAAAAAAAAAAAAA-a";
    const MACHINE_B: &str = "01JFBBBBBBBBBBBBBBBBBBBB_b";
    const DEVICE: &str = "d_0123456789ABCDEFGHJKMNPQRS";
    const RELAY: &str = "https://pc.example.com";
    const TAILSCALE: &str = "https://desktop.tailnet.ts.net";
    const LAN: &str = "http://192.168.1.20:8765";

    fn route(kind: &str, ws_url: &str) -> RouteUrl {
        RouteUrl {
            kind: kind.into(),
            ws_url: ws_url.into(),
        }
    }

    fn relay_routes() -> Routes {
        Routes {
            relay: Some(RELAY.into()),
            ..Routes::default()
        }
    }

    #[test]
    fn checks_machine_and_device_ids() {
        assert!(check_machine_id(MACHINE_A).is_ok());
        assert!(check_machine_id("01234567").is_ok());
        assert!(check_machine_id("0123456").is_err());
        assert!(check_machine_id(&"a".repeat(65)).is_err());
        assert!(check_machine_id("01JF AAAAAAA").is_err());
        assert!(check_machine_id("../../etc/x").is_err());
        assert!(is_paired_device_id(DEVICE));
        assert!(check_device_id(DEVICE).is_ok());
        assert!(check_device_id("legacy").is_ok());
        assert!(check_device_id("local").is_err());
        assert!(check_device_id("d_0123456789ABCDEFGHJKMNPQR").is_err());
        // I, L, O and U are not Crockford base32 characters; lower case is not used.
        for bad in ['I', 'L', 'O', 'U', 'a'] {
            let id = format!("d_0123456789ABCDEFGHJKMNPQR{bad}");
            assert!(!is_paired_device_id(&id), "{id}");
        }
    }

    #[test]
    fn reads_version_1_as_manual() {
        let path = temp_file(FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = r#"{"version": 1, "machines": [
            {"id": "abc", "name": "Office", "url": "https://PC.example.com/", "lastUsed": 7}
        ]}"#;
        fs::write(&path, text).unwrap();
        let machines = list(&path).unwrap();
        assert_eq!(machines.len(), 1);
        let office = &machines[0];
        assert_eq!(office.url, RELAY);
        assert_eq!(office.routes.manual.as_deref(), Some(RELAY));
        assert_eq!(office.routes.relay, None);
        assert_eq!(office.routes.tailscale, None);
        assert_eq!(office.machine_id, None);
        assert_eq!(office.device_id, None);
        assert_eq!(office.last_used, Some(7));
        let urls = route_ws_urls(office).unwrap();
        assert_eq!(urls, vec![route("manual", "wss://pc.example.com/ws")]);

        // The next save writes version 2 with the route.
        assert_eq!(touch(&path, "abc", 8), Ok(true));
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 2"));
        assert!(text.contains("\"manual\": \"https://pc.example.com\""));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn version_2_round_trip() {
        let path = temp_file(FILE_NAME);
        let routes = Routes {
            tailscale: Some(TAILSCALE.into()),
            relay: Some("https://PC.example.com/".into()),
            manual: None,
        };
        let paired = MachineInput {
            name: "DESKTOP-PC".into(),
            machine_id: Some(MACHINE_A.into()),
            routes: Some(routes),
            device_id: Some(DEVICE.into()),
            token: Some("d_secret-never-on-disk".into()),
            ..MachineInput::default()
        };
        let saved = save(&path, &paired, None).unwrap();
        // The relay comes before Tailscale as the address older versions read.
        assert_eq!(saved.url, RELAY);
        assert_eq!(saved.routes.relay.as_deref(), Some(RELAY));
        assert_eq!(saved.routes.tailscale.as_deref(), Some(TAILSCALE));
        assert_eq!(saved.routes.manual, None);
        assert_eq!(saved.machine_id.as_deref(), Some(MACHINE_A));
        assert_eq!(saved.device_id.as_deref(), Some(DEVICE));

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"version\": 2"));
        assert!(text.contains("\"machineId\""));
        assert!(text.contains("\"deviceId\""));
        assert!(text.contains("\"routes\""));
        assert!(!text.contains("\"manual\""));
        assert!(!text.contains("secret"));
        assert_eq!(list(&path).unwrap(), vec![saved]);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn recomputes_the_url() {
        let path = temp_file(FILE_NAME);
        let paired = MachineInput {
            name: "DESKTOP-PC".into(),
            machine_id: Some(MACHINE_A.into()),
            routes: Some(relay_routes()),
            device_id: Some(DEVICE.into()),
            ..MachineInput::default()
        };
        let saved = save(&path, &paired, None).unwrap();
        assert_eq!(saved.url, RELAY);

        // A typed address is the manual route and the address older versions read.
        let typed = MachineInput {
            id: Some(saved.id.clone()),
            name: "DESKTOP-PC".into(),
            url: Some(format!("{LAN}/")),
            ..MachineInput::default()
        };
        let updated = save(&path, &typed, None).unwrap();
        assert_eq!(updated.url, LAN);
        assert_eq!(updated.routes.manual.as_deref(), Some(LAN));
        assert_eq!(updated.routes.relay.as_deref(), Some(RELAY));
        assert_eq!(updated.machine_id.as_deref(), Some(MACHINE_A));
        assert_eq!(updated.device_id.as_deref(), Some(DEVICE));

        // `routes` replaces all three; an empty device id forgets it.
        let tailscale_only = Routes {
            tailscale: Some(TAILSCALE.into()),
            ..Routes::default()
        };
        let moved = MachineInput {
            id: Some(saved.id.clone()),
            name: "DESKTOP-PC".into(),
            routes: Some(tailscale_only),
            device_id: Some(String::new()),
            ..MachineInput::default()
        };
        let updated = save(&path, &moved, None).unwrap();
        assert_eq!(updated.url, TAILSCALE);
        assert_eq!(updated.routes.manual, None);
        assert_eq!(updated.routes.relay, None);
        assert_eq!(updated.device_id, None);
        assert_eq!(updated.machine_id.as_deref(), Some(MACHINE_A));

        // No address at all, or an invalid one, is refused and changes nothing.
        let nothing = MachineInput {
            id: Some(saved.id.clone()),
            routes: Some(Routes::default()),
            ..MachineInput::default()
        };
        assert!(save(&path, &nothing, None).is_err());
        let ftp = Routes {
            relay: Some("ftp://pc.example.com".into()),
            ..Routes::default()
        };
        let bad = MachineInput {
            id: Some(saved.id.clone()),
            routes: Some(ftp),
            ..MachineInput::default()
        };
        assert!(save(&path, &bad, None).is_err());
        assert_eq!(list(&path).unwrap(), vec![updated]);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn dedupes_by_machine_id() {
        let path = temp_file(FILE_NAME);
        let first = MachineInput {
            name: "DESKTOP-PC".into(),
            machine_id: Some(MACHINE_A.into()),
            routes: Some(relay_routes()),
            ..MachineInput::default()
        };
        let a = save(&path, &first, None).unwrap();

        // Paired again (no id): the same PC is updated, not added.
        let tailscale = Routes {
            tailscale: Some(TAILSCALE.into()),
            relay: Some(RELAY.into()),
            manual: None,
        };
        let again = MachineInput {
            name: "Desktop".into(),
            machine_id: Some(MACHINE_A.into()),
            routes: Some(tailscale),
            device_id: Some(DEVICE.into()),
            ..MachineInput::default()
        };
        let same = save(&path, &again, None).unwrap();
        assert_eq!(same.id, a.id);
        assert_eq!(same.name, "Desktop");
        assert_eq!(same.routes.tailscale.as_deref(), Some(TAILSCALE));
        assert_eq!(list(&path).unwrap().len(), 1);

        // A LAN address of PC A; another PC (machine id B) that now has that address is new.
        let lan_a = MachineInput {
            id: Some(a.id.clone()),
            name: "Desktop".into(),
            url: Some(LAN.into()),
            ..MachineInput::default()
        };
        save(&path, &lan_a, None).unwrap();
        let lan_b = MachineInput {
            name: "Laptop".into(),
            url: Some(LAN.into()),
            machine_id: Some(MACHINE_B.into()),
            ..MachineInput::default()
        };
        let b = save(&path, &lan_b, None).unwrap();
        assert_ne!(b.id, a.id);
        assert_eq!(list(&path).unwrap().len(), 2);

        // Without a machine id, the manual address finds the entry (as in M2).
        let by_address = MachineInput {
            name: "Laptop B".into(),
            url: Some(LAN.into()),
            ..MachineInput::default()
        };
        let found = save(&path, &by_address, None).unwrap();
        assert!(found.id == a.id || found.id == b.id);
        assert_eq!(list(&path).unwrap().len(), 2);

        // This PC's own machine id is refused.
        let own = MachineInput {
            machine_id: Some(MACHINE_B.into()),
            routes: Some(relay_routes()),
            ..MachineInput::default()
        };
        let refused = save(&path, &own, Some(MACHINE_B));
        assert_eq!(refused, Err("That is this PC".to_string()));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn websocket_urls_of_routes() {
        let mut machine = Machine {
            id: "abc".into(),
            name: "DESKTOP-PC".into(),
            url: LAN.into(),
            machine_id: Some(MACHINE_A.into()),
            routes: Routes {
                tailscale: Some(TAILSCALE.into()),
                relay: Some(RELAY.into()),
                manual: Some(LAN.into()),
            },
            ..Machine::default()
        };
        let tailscale = route("tailscale", "wss://desktop.tailnet.ts.net/ws");
        let relay = format!("wss://pc.example.com/ws?m={MACHINE_A}");
        let want = vec![
            tailscale.clone(),
            route("relay", &relay),
            route("manual", "ws://192.168.1.20:8765/ws"),
        ];
        assert_eq!(route_ws_urls(&machine).unwrap(), want);

        // Unknown or invalid machine id: the relay's plain /ws. A manual route equal to the
        // relay is left out.
        machine.machine_id = Some("bad id&m=x".into());
        machine.routes.manual = Some(RELAY.into());
        let want = vec![tailscale, route("relay", "wss://pc.example.com/ws")];
        assert_eq!(route_ws_urls(&machine).unwrap(), want);

        // An entry without routes: its url.
        let old = Machine {
            id: "old".into(),
            url: LAN.into(),
            ..Machine::default()
        };
        let want = vec![route("manual", "ws://192.168.1.20:8765/ws")];
        assert_eq!(route_ws_urls(&old).unwrap(), want);
        assert!(route_ws_urls(&Machine::default()).unwrap().is_empty());
    }

    #[test]
    fn invalid_ids_are_refused_and_dropped() {
        let path = temp_file(FILE_NAME);
        let short = MachineInput {
            machine_id: Some("short".into()),
            routes: Some(relay_routes()),
            ..MachineInput::default()
        };
        assert!(save(&path, &short, None).is_err());
        let device = MachineInput {
            device_id: Some("d_nope".into()),
            routes: Some(relay_routes()),
            ..MachineInput::default()
        };
        assert!(save(&path, &device, None).is_err());
        assert!(!path.exists());

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = r#"{"version": 2, "machines": [
            {"id": "a1", "name": "A", "url": "nonsense", "machineId": "x y",
             "deviceId": "nope", "routes": {"relay": "https://pc.example.com",
             "tailscale": "javascript:alert(1)"}},
            {"id": "a2", "name": "B", "url": "", "routes": {"manual": "ftp://x"}}
        ]}"#;
        fs::write(&path, text).unwrap();
        let machines = list(&path).unwrap();
        assert_eq!(machines.len(), 1);
        let kept = &machines[0];
        assert_eq!(kept.id, "a1");
        assert_eq!(kept.url, RELAY);
        assert_eq!(kept.routes, relay_routes());
        assert_eq!(kept.machine_id, None);
        assert_eq!(kept.device_id, None);

        let _ = fs::remove_dir_all(path.parent().unwrap());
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
