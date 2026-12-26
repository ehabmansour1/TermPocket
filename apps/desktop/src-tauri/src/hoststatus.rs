//! The host's view of its front door: the status model fed by the managed lines (PROTOCOL.md
//! §10.3, m67 D10), the `host-status` payload the windows get, and the runtime copies of bundled
//! programs. The kept half of engine.rs (m67 §2.7 M7; engine.rs, the Node supervisor, went in WP7
//! Phase C).
//!
//! - [`parse_line`] reads one managed line (`ready`, `pair`, `relay`, `tailscale`, `fatal`,
//!   `pair.request`, `pair.done`, `device.connected`) into an [`EngineEvent`];
//!   [`EngineStatus::apply`] folds it into the status. The front door (tp-door, Serve mode, in
//!   this process; frontdoor.rs) hands its lines over through a callback.
//! - [`compose`] turns that status, the host mode and the migration state into the `host-status`
//!   payload; [`status_line`] is the tray's line, [`pair_prompt`] and [`decide_line`] the pairing
//!   dialog and its answer.
//! - [`stage_runtime`] copies a bundled folder to `<runtime>/<prefix><version>/` (copy to a temp
//!   folder, then rename), so an app update never hits a locked program: the terminal host's
//!   `ptyd-<version>/` (ptyd.rs, [`Kind`]).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use serde::Serialize;
use serde_json::Value;

/// The file list with hashes, written by apps/desktop/scripts/stage-resources.mjs.
pub const MANIFEST: &str = "MANIFEST.sha256";
/// The version of a bundled folder (`<bundle>/VERSION`).
pub const VERSION_FILE: &str = "VERSION";
/// Longest text taken from a status line.
const MAX_TEXT: usize = 500;
/// Pairing requests the host keeps (the front door allows three at a time).
const MAX_REQUESTS: usize = 3;
/// Limits of the pairing and device lines.
const MAX_DEVICE_NAME: usize = 64;
const MAX_IP: usize = 64;
const MAX_RELAY_URL: usize = 500;
const MAX_RELAY_VERSION: usize = 32;
const KINDS: [&str; 3] = ["computer", "phone", "browser"];
const VIAS: [&str; 4] = ["local", "direct", "tailscale", "relay"];
/// The device id of a device that uses the master token.
const LEGACY_DEVICE: &str = "legacy";
/// The name shown for a device that sent none.
const UNNAMED_DEVICE: &str = "Unnamed device";
/// A `fatal` line without a message.
const NO_START: &str = "The front door could not start";

// ------------------------------------------------------------------------------------------------
// Status
// ------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineState {
    Starting,
    Running,
    #[default]
    Stopped,
    Crashed,
}

impl EngineState {
    pub fn as_str(self) -> &'static str {
        match self {
            EngineState::Starting => "starting",
            EngineState::Running => "running",
            EngineState::Stopped => "stopped",
            EngineState::Crashed => "crashed",
        }
    }
}

/// `{state: "off"|"connecting"|"connected"|"error", detail?, url?, version?, multi?, isDefault?,
/// app?}`. `url` is the relay's https origin (never the key); `version`, `multi` (several PCs on
/// one relay) and `isDefault` (old phone links open this PC) appear once the relay said so; `app`
/// when relay.json was written by the app (`relay.set`), so the app may remove it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Relay {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multi: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<bool>,
}

impl Default for Relay {
    fn default() -> Self {
        Relay {
            state: "off".into(),
            detail: None,
            url: None,
            version: None,
            multi: None,
            is_default: None,
            app: None,
        }
    }
}

/// `{state: "off"|"on", url?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Tailscale {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Default for Tailscale {
    fn default() -> Self {
        Tailscale {
            state: "off".into(),
            url: None,
        }
    }
}

/// The `{"t":"ready"}` line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ready {
    pub machine_id: Option<String>,
    pub version: Option<String>,
    pub port: Option<u16>,
    pub host: Option<String>,
}

/// A device waiting for this PC's Allow / Deny (the `pair.request` line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairRequest {
    /// `r_…`: the id `pair.decide` answers.
    pub req: String,
    pub name: String,
    /// "computer" | "phone" | "browser".
    pub kind: String,
    /// "local" | "direct" | "tailscale" | "relay".
    pub via: String,
    pub ip: String,
    /// Milliseconds since the epoch; unanswered by then = denied.
    pub expires: u64,
}

/// The last device that connected (the `device.connected` line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSeen {
    /// `d_…`, or `legacy` for a device that uses the master token.
    pub id: String,
    pub name: String,
    pub via: String,
    pub at: u64,
}

/// One managed line of the front door (PROTOCOL.md §10.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    Ready(Ready),
    Relay(Relay),
    Tailscale(Tailscale),
    /// The loopback `/pair` URL.
    Pair(String),
    /// Why the front door could not start (or stopped).
    Fatal(String),
    /// A device asks to be paired.
    PairRequest(PairRequest),
    /// The request with this id was answered, expired or cancelled.
    PairDone(String),
    DeviceConnected(DeviceSeen),
    /// The relay mirrors this desktop version (relay 1.5 push): the updater checks.
    Update(String),
}

/// What the host knows about its front door (`host-status` field `engine`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineStatus {
    pub state: EngineState,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub machine_id: Option<String>,
    pub version: Option<String>,
    pub relay: Relay,
    pub tailscale: Tailscale,
    pub pair_url: Option<String>,
    /// Why the front door is not running (the last fatal message or failure).
    pub detail: Option<String>,
    /// Pairing requests waiting for an answer, oldest first (the newest three).
    pub pair_requests: Vec<PairRequest>,
    pub last_device: Option<DeviceSeen>,
    /// The newest version the relay said it mirrors.
    pub relay_update: Option<String>,
}

impl EngineStatus {
    pub fn apply(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::Ready(ready) => self.ready(ready),
            EngineEvent::Relay(relay) => self.relay = relay,
            EngineEvent::Tailscale(tailscale) => self.tailscale = tailscale,
            EngineEvent::Pair(url) => self.pair_url = Some(url),
            EngineEvent::Fatal(message) => self.detail = Some(message),
            EngineEvent::PairRequest(request) => self.add_request(request),
            EngineEvent::PairDone(req) => self.pair_requests.retain(|r| r.req != req),
            EngineEvent::DeviceConnected(seen) => self.last_device = Some(seen),
            EngineEvent::Update(version) => self.relay_update = Some(version),
        }
    }

    /// A new request, or a newer copy of a known one; only the newest few are kept.
    fn add_request(&mut self, request: PairRequest) {
        let req = request.req.as_str();
        let known = self.pair_requests.iter_mut().find(|r| r.req == req);
        if let Some(slot) = known {
            *slot = request;
            return;
        }
        self.pair_requests.push(request);
        let extra = self.pair_requests.len().saturating_sub(MAX_REQUESTS);
        if extra > 0 {
            self.pair_requests = self.pair_requests.split_off(extra);
        }
    }

    /// Forgets requests whose time is up (the front door denies them itself).
    pub fn prune_requests(&mut self, now_ms: u64) {
        self.pair_requests.retain(|r| r.expires > now_ms);
    }

    fn ready(&mut self, ready: Ready) {
        self.state = EngineState::Running;
        self.port = ready.port;
        self.host = ready.host;
        if ready.machine_id.is_some() {
            self.machine_id = ready.machine_id;
        }
        self.version = ready.version;
        self.detail = None;
    }

    /// Not running: everything that came from the running front door is gone.
    pub fn reset(&mut self, state: EngineState) {
        self.state = state;
        self.port = None;
        self.host = None;
        self.relay = Relay::default();
        self.tailscale = Tailscale::default();
        self.pair_url = None;
        self.pair_requests.clear();
        self.last_device = None;
        self.relay_update = None;
    }
}

/// A managed JSON line, or None for anything else (log text, unknown kinds).
pub fn parse_line(line: &str) -> Option<EngineEvent> {
    let line = line.trim();
    if !line.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(line).ok()?;
    match value.get("t")?.as_str()? {
        "ready" => Some(EngineEvent::Ready(ready_of(&value))),
        "relay" => Some(EngineEvent::Relay(relay_of(&value))),
        "tailscale" => Some(EngineEvent::Tailscale(tailscale_of(&value))),
        "pair" => pair_of(&value).map(EngineEvent::Pair),
        "fatal" => Some(EngineEvent::Fatal(fatal_of(&value))),
        "pair.request" => pair_request_of(&value).map(EngineEvent::PairRequest),
        "pair.done" => request_id(&value).map(EngineEvent::PairDone),
        "device.connected" => device_seen_of(&value).map(EngineEvent::DeviceConnected),
        "update" => update_of(&value).map(EngineEvent::Update),
        _ => None,
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key)?.as_str()?;
    Some(text.chars().take(MAX_TEXT).collect())
}

fn port_of(value: &Value) -> Option<u16> {
    let port = value.get("port")?.as_u64()?;
    u16::try_from(port).ok().filter(|p| *p != 0)
}

fn ready_of(value: &Value) -> Ready {
    Ready {
        machine_id: text(value, "machineId"),
        version: text(value, "version"),
        port: port_of(value),
        host: text(value, "host"),
    }
}

fn state_of(value: &Value) -> String {
    text(value, "state").unwrap_or_else(|| "off".into())
}

fn relay_of(value: &Value) -> Relay {
    Relay {
        state: state_of(value),
        detail: text(value, "detail"),
        url: relay_url(value),
        version: short_text(value, "version", MAX_RELAY_VERSION),
        multi: flag(value, "multi"),
        is_default: flag(value, "isDefault"),
        app: flag(value, "app"),
    }
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key)?.as_bool()
}

/// A string of at most `max` characters without control characters, else None.
fn short_text(value: &Value, key: &str, max: usize) -> Option<String> {
    let text = value.get(key)?.as_str()?;
    let fits = text.chars().count() <= max;
    let clean = !text.chars().any(char::is_control);
    (fits && clean).then(|| text.to_string())
}

/// The relay's address as an http(s) origin, else None.
fn relay_url(value: &Value) -> Option<String> {
    let text = value.get("url")?.as_str()?;
    if text.len() > MAX_RELAY_URL {
        return None;
    }
    let parsed = url::Url::parse(text).ok()?;
    let web = matches!(parsed.scheme(), "http" | "https");
    let ok = web && parsed.host().is_some();
    ok.then(|| parsed.origin().ascii_serialization())
}

/// `r_` and 8 to 40 characters of `[A-Za-z0-9_-]`.
fn request_id(value: &Value) -> Option<String> {
    let req = value.get("req")?.as_str()?;
    let body = req.strip_prefix("r_")?;
    let sized = (8..=40).contains(&body.len());
    let plain = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
    let ok = sized && body.bytes().all(plain);
    ok.then(|| req.to_string())
}

/// 1 to 64 characters, no control characters.
fn device_name(name: &str) -> Option<String> {
    let count = name.chars().count();
    let clean = !name.chars().any(char::is_control);
    let ok = (1..=MAX_DEVICE_NAME).contains(&count) && clean;
    ok.then(|| name.to_string())
}

/// `value[key]` when it is one of `allowed`, else `fallback`.
fn one_of(value: &Value, key: &str, allowed: &[&str], fallback: &str) -> String {
    let given = value.get(key).and_then(Value::as_str).unwrap_or("");
    let known = allowed.iter().find(|a| **a == given);
    known.copied().unwrap_or(fallback).to_string()
}

fn pair_request_of(value: &Value) -> Option<PairRequest> {
    let req = request_id(value)?;
    let name = device_name(value.get("name")?.as_str()?)?;
    let ip = match value.get("ip") {
        None | Some(Value::Null) => String::new(),
        Some(ip) => ip.as_str()?.to_string(),
    };
    let printable = ip.bytes().all(|b| b.is_ascii_graphic());
    if ip.len() > MAX_IP || !printable {
        return None;
    }
    Some(PairRequest {
        req,
        name,
        kind: one_of(value, "kind", &KINDS, "browser"),
        via: one_of(value, "via", &VIAS, "direct"),
        ip,
        expires: value.get("expires")?.as_u64()?,
    })
}

fn device_seen_of(value: &Value) -> Option<DeviceSeen> {
    // `id` per the line contract; `deviceId` (the event's name for it) is accepted too.
    let id = value.get("id").or_else(|| value.get("deviceId"));
    let id = id?.as_str()?;
    if id != LEGACY_DEVICE && !crate::machines::is_paired_device_id(id) {
        return None;
    }
    let name = match value.get("name") {
        None | Some(Value::Null) => "",
        Some(name) => name.as_str()?,
    };
    let name = if name.trim().is_empty() {
        UNNAMED_DEVICE.to_string()
    } else {
        device_name(name)?
    };
    Some(DeviceSeen {
        id: id.to_string(),
        name,
        via: one_of(value, "via", &VIAS, "direct"),
        at: value.get("at")?.as_u64()?,
    })
}

fn tailscale_of(value: &Value) -> Tailscale {
    Tailscale {
        state: state_of(value),
        url: text(value, "url"),
    }
}

fn fatal_of(value: &Value) -> String {
    let message = text(value, "message");
    message.unwrap_or_else(|| NO_START.into())
}

/// The version of an `update` line: 5–64 characters of `[0-9A-Za-z.+-]` (the updater compares it
/// as semver).
fn update_of(value: &Value) -> Option<String> {
    let version = value.get("version")?.as_str()?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-');
    let ok = (5..=64).contains(&version.len()) && version.chars().all(allowed);
    ok.then(|| version.to_string())
}

/// The pairing page URL, only when it is plain http on this computer's loopback.
fn pair_of(value: &Value) -> Option<String> {
    let parsed = url::Url::parse(&text(value, "url")?).ok()?;
    if parsed.scheme() != "http" {
        return None;
    }
    let loopback = match parsed.host()? {
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
        url::Host::Domain(name) => name == "localhost",
    };
    loopback.then(|| parsed.to_string())
}

// ------------------------------------------------------------------------------------------------
// host-status
// ------------------------------------------------------------------------------------------------

/// Whether this host runs the front door.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    /// Startup: the legacy check has not finished.
    Deciding,
    /// The front door is this PC's TermPocket.
    Managed,
    /// A legacy agent install owns this PC (not moved yet, or the user said "Not now").
    Legacy,
}

/// `migration` in host-status: `{state, detail?, revertUntil?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationInfo {
    /// "none" | "pending" | "done" | "declined" | "failed".
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Milliseconds since the epoch; "Revert" is offered until then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revert_until: Option<u64>,
}

impl Default for MigrationInfo {
    fn default() -> Self {
        MigrationInfo {
            state: "none".into(),
            detail: None,
            revert_until: None,
        }
    }
}

impl MigrationInfo {
    /// "Revert to previous agent" is offered: moved, and still within the revert window.
    pub fn can_revert(&self, now_ms: u64) -> bool {
        let until = self.revert_until.unwrap_or(0);
        self.state == "done" && now_ms < until
    }
}

/// The `host-status` payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    /// "starting" | "running" | "stopped" | "crashed" | "legacy".
    pub engine: String,
    pub port: Option<u16>,
    pub machine_id: Option<String>,
    pub relay: Relay,
    pub tailscale: Tailscale,
    pub pair_url: Option<String>,
    pub migration: MigrationInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Devices waiting for Allow / Deny.
    pub pair_requests: Vec<PairRequest>,
    /// The last device that connected (for the tray), null until one did.
    pub last_device: Option<DeviceSeen>,
}

/// The host-status payload. `legacy_port` is where the legacy agent listens (config.json).
pub fn compose(
    engine: &EngineStatus,
    mode: HostMode,
    mut migration: MigrationInfo,
    legacy_port: u16,
) -> HostStatus {
    let idle = engine.state == EngineState::Stopped;
    let state = match mode {
        HostMode::Deciding => "starting",
        HostMode::Legacy if idle => "legacy",
        _ => engine.state.as_str(),
    };
    if mode == HostMode::Legacy && migration.state == "none" {
        migration.state = "pending".into();
    }
    let port = match state {
        "legacy" => Some(legacy_port),
        _ => engine.port,
    };
    HostStatus {
        engine: state.to_string(),
        port,
        machine_id: engine.machine_id.clone(),
        relay: engine.relay.clone(),
        tailscale: engine.tailscale.clone(),
        pair_url: engine.pair_url.clone(),
        migration,
        detail: engine.detail.clone(),
        pair_requests: engine.pair_requests.clone(),
        last_device: engine.last_device.clone(),
    }
}

/// The text of the Allow / Deny dialog for a pairing request.
pub fn pair_prompt(r: &PairRequest) -> String {
    let route = match r.via.as_str() {
        "relay" => "through your relay",
        "tailscale" => "over Tailscale",
        "local" => "from this PC",
        _ => "on the local network",
    };
    let from = if r.ip.is_empty() || r.via == "local" {
        String::new()
    } else {
        format!(", from {}", r.ip)
    };
    let (name, kind) = (&r.name, &r.kind);
    let ask = format!("{name} ({kind}) wants to connect to this PC {route}{from}.");
    format!("{ask}\n\nAllow it only if you are pairing that device right now.")
}

/// The stdin line that answers a pairing request: `{"t":"pair.decide","req":…,"allow":…}`.
pub fn decide_line(req: &str, allow: bool) -> String {
    let line = serde_json::json!({ "t": "pair.decide", "req": req, "allow": allow });
    format!("{line}\n")
}

/// The tray's status line.
pub fn status_line(status: &HostStatus) -> String {
    match status.engine.as_str() {
        "starting" => "Starting…".into(),
        "legacy" => "Phone access: by the previous TermPocket agent".into(),
        "stopped" => "Phone access: off".into(),
        "crashed" => "Phone access: restarting…".into(),
        _ => phone_access(status),
    }
}

fn phone_access(status: &HostStatus) -> String {
    let mut routes: Vec<&str> = Vec::new();
    match status.relay.state.as_str() {
        "connected" => routes.push("relay ✓"),
        "connecting" => routes.push("relay …"),
        "error" => routes.push("relay ✗"),
        _ => {}
    }
    if status.tailscale.state == "on" {
        routes.push("Tailscale ✓");
    }
    if routes.is_empty() {
        return "Phone access: this PC's network only".into();
    }
    format!("Phone access: {}", routes.join(" · "))
}

// ------------------------------------------------------------------------------------------------
// Runtime copies
// ------------------------------------------------------------------------------------------------

/// What a runtime copy is: its folder prefix and the files a complete copy holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kind {
    /// `ptyd-`: the copy is `<runtime>/<prefix><version>`.
    pub prefix: &'static str,
    /// Files (`/`-separated, relative to the copy) a complete copy has, next to its manifest.
    pub required: &'static [&'static str],
}

/// The version named by `<source>/VERSION`, else `fallback`.
pub fn bundled_version(source: &Path, fallback: &str) -> String {
    let text = fs::read_to_string(source.join(VERSION_FILE));
    let text = text.unwrap_or_default();
    let version = text.trim();
    if check_version(version).is_ok() {
        return version.to_string();
    }
    fallback.to_string()
}

fn check_version(version: &str) -> io::Result<()> {
    let ok_char = |c: char| c.is_ascii_alphanumeric() || ".-+_".contains(c);
    let ok = !version.is_empty() && version.len() <= 64;
    if ok && version.chars().all(ok_char) {
        return Ok(());
    }
    let message = format!("bad version {version:?}");
    Err(io::Error::new(io::ErrorKind::InvalidInput, message))
}

/// Copies a bundled folder (ptyd) to `<runtime_dir>/<prefix><version>` unless an
/// identical copy is there; returns the copy's folder.
///
/// The copy is made in a temp folder and renamed into place, so a half copy never counts. When
/// the folder exists with other contents and cannot be replaced (a running process holds its
/// files), the copy goes to `<prefix><version>-<content hash>` instead. A bundle without the
/// kind's files is refused.
pub fn stage_runtime(
    kind: &Kind,
    source: &Path,
    runtime_dir: &Path,
    version: &str,
) -> io::Result<PathBuf> {
    check_version(version)?;
    let manifest = fs::read(source.join(MANIFEST))?;
    let prefix = kind.prefix;
    let target = runtime_dir.join(format!("{prefix}{version}"));
    if is_staged(kind, &target, &manifest) {
        return Ok(target);
    }
    let alt_name = format!("{prefix}{version}-{:08x}", fnv32(&manifest));
    let alt = runtime_dir.join(alt_name);
    if is_staged(kind, &alt, &manifest) {
        return Ok(alt);
    }
    fs::create_dir_all(runtime_dir)?;
    let tmp_name = format!(".{prefix}{version}.tmp-{}", std::process::id());
    let tmp = runtime_dir.join(tmp_name);
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    if let Err(e) = copy_dir(source, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if !is_staged(kind, &tmp, &manifest) {
        let _ = fs::remove_dir_all(&tmp);
        let message = format!("the bundle in {} is incomplete", source.display());
        return Err(io::Error::new(io::ErrorKind::NotFound, message));
    }
    if install(&tmp, &target).is_ok() {
        return Ok(target);
    }
    let installed = install(&tmp, &alt);
    if installed.is_err() {
        let _ = fs::remove_dir_all(tmp);
    }
    installed.map(|()| alt)
}

/// A complete copy of the files `manifest` lists.
pub(crate) fn is_staged(kind: &Kind, dir: &Path, manifest: &[u8]) -> bool {
    let listed = fs::read(dir.join(MANIFEST));
    let same = listed.is_ok_and(|m| m == manifest);
    same && kind.required.iter().all(|file| has_file(dir, file))
}

/// `dir/<a/b/c>` is a file.
fn has_file(dir: &Path, relative: &str) -> bool {
    let mut path = dir.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
    }
    path.is_file()
}

/// Renames `tmp` to `target`, moving an old `target` out of the way first.
fn install(tmp: &Path, target: &Path) -> io::Result<()> {
    if target.exists() {
        let trash = trash_name(target);
        fs::rename(target, &trash)?;
        let _ = fs::remove_dir_all(trash);
    }
    fs::rename(tmp, target)
}

static TRASH_SEQ: AtomicU32 = AtomicU32::new(0);

/// `<parent>/.trash-<name>-<pid>-<n>`: where a folder goes before it is deleted (a rename fails
/// while a program runs from it on Windows, so a folder in use stays).
pub fn trash_name(dir: &Path) -> PathBuf {
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let seq = TRASH_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let trash = format!(".trash-{name}-{}-{seq}", std::process::id());
    dir.with_file_name(trash)
}

fn copy_dir(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let dest = to.join(entry.file_name());
        if kind.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else if kind.is_symlink() {
            copy_link(&entry.path(), &dest)?;
        } else {
            fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    let target = fs::read_link(from)?;
    std::os::unix::fs::symlink(target, to)
}

#[cfg(not(unix))]
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    // Windows: copy what the link points to.
    if from.is_dir() {
        return copy_dir(from, to);
    }
    fs::copy(from, to).map(|_| ())
}

/// FNV-1a: a short, stable name for a manifest (not a security check).
fn fnv32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in bytes {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!("termpocket-hoststatus-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn parses_status_lines() {
        let ready = serde_json::json!({
            "t": "ready", "machineId": "01J", "version": "1.1.0", "port": 8765, "host": "127.0.0.1"
        });
        let line = ready.to_string();
        let want = Ready {
            machine_id: Some("01J".into()),
            version: Some("1.1.0".into()),
            port: Some(8765),
            host: Some("127.0.0.1".into()),
        };
        assert_eq!(parse_line(&line), Some(EngineEvent::Ready(want)));

        let line = r#" {"t":"relay","state":"error","detail":"401","extra":1} "#;
        let relay = Relay {
            state: "error".into(),
            detail: Some("401".into()),
            ..Relay::default()
        };
        assert_eq!(parse_line(line), Some(EngineEvent::Relay(relay)));

        let line = r#"{"t":"tailscale","state":"on","url":"https://pc.example.com"}"#;
        let event = parse_line(line).unwrap();
        let EngineEvent::Tailscale(tailscale) = event else {
            panic!("not a tailscale line");
        };
        assert_eq!(tailscale.state, "on");

        let line = r#"{"t":"fatal","message":"port 8765 is in use"}"#;
        let fatal = EngineEvent::Fatal("port 8765 is in use".into());
        assert_eq!(parse_line(line), Some(fatal));
        let fatal = parse_line(r#"{"t":"fatal"}"#).unwrap();
        assert!(matches!(fatal, EngineEvent::Fatal(_)));
    }

    #[test]
    fn ignores_other_lines() {
        let lines = [
            "",
            "2026-12-23 10:00:00 INFO  listening on 127.0.0.1:8765",
            "{not json",
            "[1,2]",
            r#"{"no":"type"}"#,
            r#"{"t":"something-new","x":1}"#,
            r#"{"t":"devices.warning","detail":"devices.json was damaged"}"#,
            r#"{"t":5}"#,
        ];
        for line in lines {
            assert_eq!(parse_line(line), None, "{line}");
        }
    }

    #[test]
    fn update_lines_name_a_version() {
        let line = r#"{"t":"update","version":"2.4.1"}"#;
        assert_eq!(parse_line(line), Some(EngineEvent::Update("2.4.1".into())));
        let pre = r#"{"t":"update","version":"2.4.1-preview+b.7"}"#;
        let want = EngineEvent::Update("2.4.1-preview+b.7".into());
        assert_eq!(parse_line(pre), Some(want));
        let long = format!(r#"{{"t":"update","version":"1.2.3-{}"}}"#, "a".repeat(59));
        let bad = [
            r#"{"t":"update"}"#.to_string(),
            r#"{"t":"update","version":5}"#.to_string(),
            r#"{"t":"update","version":"2.4"}"#.to_string(),
            r#"{"t":"update","version":"../x/y"}"#.to_string(),
            r#"{"t":"update","version":"2.4.1 "}"#.to_string(),
            long,
        ];
        for line in bad {
            assert_eq!(parse_line(&line), None, "{line}");
        }
        let mut status = EngineStatus::default();
        status.apply(EngineEvent::Update("2.4.1".into()));
        assert_eq!(status.relay_update.as_deref(), Some("2.4.1"));
        status.apply(EngineEvent::Update("2.4.2".into()));
        assert_eq!(status.relay_update.as_deref(), Some("2.4.2"));
        status.reset(EngineState::Stopped);
        assert_eq!(status.relay_update, None);
    }

    #[test]
    fn pair_url_must_be_loopback_http() {
        let ok = [
            "http://127.0.0.1:8765/pair",
            "http://localhost:8765/pair",
            "http://[::1]:8765/pair",
        ];
        for url in ok {
            let line = format!(r#"{{"t":"pair","url":"{url}"}}"#);
            assert_eq!(parse_line(&line), Some(EngineEvent::Pair(url.into())));
        }
        let bad = [
            "https://pc.example.com/pair",
            "http://192.168.1.2:8765/pair",
            "javascript:alert(1)",
            "file:///etc/passwd",
        ];
        for url in bad {
            let line = format!(r#"{{"t":"pair","url":"{url}"}}"#);
            assert_eq!(parse_line(&line), None, "{url}");
        }
    }

    #[test]
    fn status_follows_events() {
        let mut status = EngineStatus::default();
        assert_eq!(status.state, EngineState::Stopped);
        status.state = EngineState::Starting;
        let ready = Ready {
            machine_id: Some("01J".into()),
            port: Some(9000),
            ..Ready::default()
        };
        status.apply(EngineEvent::Ready(ready));
        assert_eq!(status.state, EngineState::Running);
        assert_eq!(status.port, Some(9000));
        let relay = Relay {
            state: "connected".into(),
            ..Relay::default()
        };
        status.apply(EngineEvent::Relay(relay));
        let pair = "http://127.0.0.1:9000/pair".to_string();
        status.apply(EngineEvent::Pair(pair.clone()));
        assert_eq!(status.pair_url, Some(pair));

        status.reset(EngineState::Crashed);
        assert_eq!(status.port, None);
        assert_eq!(status.pair_url, None);
        assert_eq!(status.relay, Relay::default());
        assert_eq!(status.machine_id.as_deref(), Some("01J"));
    }

    #[test]
    fn offers_revert_within_the_window() {
        let done = MigrationInfo {
            state: "done".into(),
            detail: None,
            revert_until: Some(2000),
        };
        assert!(done.can_revert(1999));
        assert!(!done.can_revert(2000));
        let failed = MigrationInfo {
            state: "failed".into(),
            ..done
        };
        assert!(!failed.can_revert(0));
        assert!(!MigrationInfo::default().can_revert(0));
    }

    #[test]
    fn composes_host_status() {
        let mut engine = EngineStatus::default();
        let none = MigrationInfo::default();

        let deciding = compose(&engine, HostMode::Deciding, none.clone(), 8765);
        assert_eq!(deciding.engine, "starting");

        // Legacy agent, not moved: engine off, migration pending, its port.
        let legacy = compose(&engine, HostMode::Legacy, none.clone(), 8765);
        assert_eq!(legacy.engine, "legacy");
        assert_eq!(legacy.port, Some(8765));
        assert_eq!(legacy.migration.state, "pending");

        // During a migration the engine runs while the mode is still Legacy.
        engine.state = EngineState::Running;
        engine.port = Some(8765);
        engine.pair_url = Some("http://127.0.0.1:8765/pair".into());
        let moving = compose(&engine, HostMode::Legacy, none.clone(), 1);
        assert_eq!(moving.engine, "running");
        assert_eq!(moving.port, Some(8765));

        let managed = compose(&engine, HostMode::Managed, none, 1);
        let json = serde_json::to_value(&managed).unwrap();
        assert_eq!(json["engine"], "running");
        assert_eq!(json["pairUrl"], "http://127.0.0.1:8765/pair");
        assert_eq!(json["relay"]["state"], "off");
        assert_eq!(json["tailscale"]["state"], "off");
        assert_eq!(json["migration"]["state"], "none");
        assert_eq!(json["machineId"], Value::Null);
        assert!(json.get("detail").is_none());
        assert_eq!(json["pairRequests"], serde_json::json!([]));
        assert_eq!(json["lastDevice"], Value::Null);
        // A relay that has not reported its version yet has no such fields.
        assert!(json["relay"].get("version").is_none());
        assert!(json["relay"].get("isDefault").is_none());
    }

    const REQ: &str = "r_5f2a9c0d1e";
    const DEVICE: &str = "d_0123456789ABCDEFGHJKMNPQRS";

    fn request(req: &str, expires: u64) -> PairRequest {
        PairRequest {
            req: req.into(),
            name: "LAPTOP-B".into(),
            kind: "computer".into(),
            via: "relay".into(),
            ip: "203.0.113.5".into(),
            expires,
        }
    }

    fn request_ids(status: &EngineStatus) -> Vec<&str> {
        let requests = &status.pair_requests;
        requests.iter().map(|r| r.req.as_str()).collect()
    }

    #[test]
    fn parses_pairing_lines() {
        let line = serde_json::json!({
            "t": "pair.request", "req": REQ, "name": "LAPTOP-B", "kind": "computer",
            "via": "relay", "ip": "203.0.113.5", "expires": 1_766_400_120_000_u64
        });
        let want = request(REQ, 1_766_400_120_000);
        let parsed = parse_line(&line.to_string());
        assert_eq!(parsed, Some(EngineEvent::PairRequest(want)));

        let line = format!(r#"{{"t":"pair.done","req":"{REQ}","result":"allowed"}}"#);
        let done = EngineEvent::PairDone(REQ.into());
        assert_eq!(parse_line(&line), Some(done));

        let line = serde_json::json!({
            "t": "device.connected", "id": DEVICE, "name": "LAPTOP-B", "kind": "computer",
            "via": "relay", "at": 1_766_400_000_000_u64
        });
        let want = DeviceSeen {
            id: DEVICE.into(),
            name: "LAPTOP-B".into(),
            via: "relay".into(),
            at: 1_766_400_000_000,
        };
        let parsed = parse_line(&line.to_string());
        assert_eq!(parsed, Some(EngineEvent::DeviceConnected(want)));

        // A phone with the master token may have no name; `deviceId` is accepted for `id`.
        let line = r#"{"t":"device.connected","deviceId":"legacy","via":"tailscale","at":5}"#;
        let Some(EngineEvent::DeviceConnected(seen)) = parse_line(line) else {
            panic!("not a device line");
        };
        assert_eq!(seen.id, "legacy");
        assert_eq!(seen.name, UNNAMED_DEVICE);
        assert_eq!(seen.via, "tailscale");

        // Unknown kinds and routes get safe defaults.
        let line = serde_json::json!({
            "t": "pair.request", "req": REQ, "name": "Tablet", "kind": "toaster",
            "via": "carrier-pigeon", "expires": 9
        });
        let Some(EngineEvent::PairRequest(odd)) = parse_line(&line.to_string()) else {
            panic!("not a pairing line");
        };
        assert_eq!(odd.kind, "browser");
        assert_eq!(odd.via, "direct");
        assert_eq!(odd.ip, "");
    }

    #[test]
    fn refuses_garbage_pairing_fields() {
        let good = serde_json::json!({
            "t": "pair.request", "req": REQ, "name": "LAPTOP-B", "kind": "computer",
            "via": "relay", "ip": "203.0.113.5", "expires": 1
        });
        assert!(parse_line(&good.to_string()).is_some());
        let long_name = "n".repeat(65);
        let bad_fields = [
            ("req", serde_json::json!("x_12345678")),
            ("req", serde_json::json!("r_1234567")),
            ("req", serde_json::json!("r_1234567890/../x")),
            ("req", serde_json::json!(5)),
            ("name", serde_json::json!("")),
            ("name", serde_json::json!(long_name)),
            ("name", serde_json::json!("LAPTOP\u{7}B")),
            ("ip", serde_json::json!("203.0.113.5\nINFO")),
            ("ip", serde_json::json!("1".repeat(65))),
            ("expires", serde_json::json!(-1)),
            ("expires", serde_json::json!("soon")),
        ];
        for (key, value) in bad_fields {
            let mut line = good.clone();
            line[key] = value;
            assert_eq!(parse_line(&line.to_string()), None, "{key}");
        }
        let lines = [
            r#"{"t":"pair.done","req":"nope"}"#,
            r#"{"t":"pair.done"}"#,
            r#"{"t":"device.connected","id":"d_short","name":"X","via":"relay","at":1}"#,
            r#"{"t":"device.connected","id":"local","name":"X","via":"relay","at":1}"#,
            r#"{"t":"device.connected","id":"legacy","name":"X","via":"relay"}"#,
        ];
        for line in lines {
            assert_eq!(parse_line(line), None, "{line}");
        }
    }

    #[test]
    fn parses_the_extended_relay_line() {
        let line = serde_json::json!({
            "t": "relay", "state": "connected", "url": "https://pc.example.com/",
            "version": "1.1.0", "multi": true, "isDefault": false, "app": true
        });
        let Some(EngineEvent::Relay(relay)) = parse_line(&line.to_string()) else {
            panic!("not a relay line");
        };
        assert_eq!(relay.url.as_deref(), Some("https://pc.example.com"));
        assert_eq!(relay.version.as_deref(), Some("1.1.0"));
        assert_eq!(relay.multi, Some(true));
        assert_eq!(relay.is_default, Some(false));
        assert_eq!(relay.app, Some(true));
        let json = serde_json::to_value(&relay).unwrap();
        assert_eq!(json["isDefault"], false);
        assert_eq!(json["url"], "https://pc.example.com");
        assert!(json.get("detail").is_none());

        // Only http(s) addresses, short versions and real booleans are taken.
        let line = serde_json::json!({
            "t": "relay", "state": "connected", "url": "wss://pc.example.com",
            "version": "1".repeat(40), "multi": "yes"
        });
        let Some(EngineEvent::Relay(relay)) = parse_line(&line.to_string()) else {
            panic!("not a relay line");
        };
        assert_eq!(relay.url, None);
        assert_eq!(relay.version, None);
        assert_eq!(relay.multi, None);
        assert_eq!(relay.state, "connected");
    }

    #[test]
    fn pairing_requests_follow_events() {
        let mut status = EngineStatus::default();
        for (n, expires) in [(1, 100), (2, 200), (3, 300)] {
            let req = format!("r_request{n}");
            status.apply(EngineEvent::PairRequest(request(&req, expires)));
        }
        assert_eq!(status.pair_requests.len(), 3);
        // The same request again replaces its entry; a fourth one drops the oldest.
        status.apply(EngineEvent::PairRequest(request("r_request2", 250)));
        assert_eq!(status.pair_requests.len(), 3);
        assert_eq!(status.pair_requests[1].expires, 250);
        status.apply(EngineEvent::PairRequest(request("r_request4", 400)));
        let want = ["r_request2", "r_request3", "r_request4"];
        assert_eq!(request_ids(&status), want);

        status.apply(EngineEvent::PairDone("r_request3".into()));
        status.apply(EngineEvent::PairDone("r_unknown1".into()));
        assert_eq!(request_ids(&status), ["r_request2", "r_request4"]);

        status.prune_requests(250);
        assert_eq!(request_ids(&status), ["r_request4"]);

        let seen = DeviceSeen {
            id: DEVICE.into(),
            name: "LAPTOP-B".into(),
            via: "relay".into(),
            at: 7,
        };
        status.apply(EngineEvent::DeviceConnected(seen.clone()));
        assert_eq!(status.last_device, Some(seen.clone()));
        let host = compose(&status, HostMode::Managed, MigrationInfo::default(), 1);
        assert_eq!(host.pair_requests, status.pair_requests);
        assert_eq!(host.last_device, Some(seen));
        let json = serde_json::to_value(&host).unwrap();
        assert_eq!(json["pairRequests"][0]["req"], "r_request4");
        assert_eq!(json["lastDevice"]["name"], "LAPTOP-B");

        status.reset(EngineState::Crashed);
        assert!(status.pair_requests.is_empty());
        assert_eq!(status.last_device, None);
    }

    #[test]
    fn pairing_prompt_and_answer() {
        let want = "LAPTOP-B (computer) wants to connect to this PC through your relay, from \
                    203.0.113.5.\n\nAllow it only if you are pairing that device right now.";
        assert_eq!(pair_prompt(&request(REQ, 1)), want);
        let routes = [
            ("tailscale", "over Tailscale, from 203.0.113.5."),
            ("direct", "on the local network, from 203.0.113.5."),
            ("local", "from this PC."),
        ];
        for (via, text) in routes {
            let r = PairRequest {
                via: via.into(),
                ..request(REQ, 1)
            };
            assert!(pair_prompt(&r).contains(text), "{via}");
        }
        let quiet = PairRequest {
            ip: String::new(),
            ..request(REQ, 1)
        };
        assert!(pair_prompt(&quiet).contains("through your relay."));

        let line = decide_line(REQ, true);
        assert!(line.ends_with('\n'));
        assert_eq!(line.matches('\n').count(), 1);
        let value: Value = serde_json::from_str(line.trim_end()).unwrap();
        let want = serde_json::json!({ "t": "pair.decide", "req": REQ, "allow": true });
        assert_eq!(value, want);
        let deny: Value = serde_json::from_str(&decide_line(REQ, false)).unwrap();
        assert_eq!(deny["allow"], false);
    }

    #[test]
    fn tray_status_line() {
        let mut engine = EngineStatus {
            state: EngineState::Running,
            ..EngineStatus::default()
        };
        let none = MigrationInfo::default();
        let status = compose(&engine, HostMode::Managed, none.clone(), 1);
        assert!(status_line(&status).contains("network only"));
        engine.relay.state = "connected".into();
        engine.tailscale.state = "on".into();
        let status = compose(&engine, HostMode::Managed, none, 1);
        let line = status_line(&status);
        assert_eq!(line, "Phone access: relay ✓ · Tailscale ✓");
    }

    /// A runtime copy kind for the staging tests only.
    const TEST_KIND: Kind = Kind {
        prefix: "test-",
        required: &["bin/tool"],
    };

    fn fake_bundle(dir: &Path, manifest: &str) {
        let bin = dir.join("bin");
        let module = dir.join("lib").join("x");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&module).unwrap();
        fs::write(bin.join("tool"), "tool").unwrap();
        fs::write(module.join("index.js"), "//").unwrap();
        fs::write(dir.join(VERSION_FILE), "0.2.0\n").unwrap();
        fs::write(dir.join(MANIFEST), manifest).unwrap();
    }

    #[test]
    fn stages_runtime_copies() {
        let root = temp_dir("stage");
        let source = root.join("resources").join("bundle");
        let runtime = root.join("runtime");
        fake_bundle(&source, "aa  tool\n");
        assert_eq!(bundled_version(&source, "9.9.9"), "0.2.0");
        assert_eq!(bundled_version(&root, "9.9.9"), "9.9.9");

        let dir = stage_runtime(&TEST_KIND, &source, &runtime, "0.2.0").unwrap();
        assert_eq!(dir, runtime.join("test-0.2.0"));
        let module = dir.join("lib").join("x");
        assert!(module.join("index.js").is_file());

        // Same manifest: kept as it is (a marker file survives).
        fs::write(dir.join("marker"), "x").unwrap();
        let again = stage_runtime(&TEST_KIND, &source, &runtime, "0.2.0");
        assert_eq!(again.unwrap(), dir);
        assert!(dir.join("marker").exists());

        // Other contents for the same version: replaced.
        fs::write(source.join(MANIFEST), "bb  tool\n").unwrap();
        let again = stage_runtime(&TEST_KIND, &source, &runtime, "0.2.0");
        assert_eq!(again.unwrap(), dir);
        assert!(!dir.join("marker").exists());
        let manifest = fs::read_to_string(dir.join(MANIFEST)).unwrap();
        assert_eq!(manifest, "bb  tool\n");

        assert!(stage_runtime(&TEST_KIND, &source, &runtime, "../x").is_err());
        assert!(stage_runtime(&TEST_KIND, &root, &runtime, "0.2.0").is_err());
        // A bundle without the kind's files is refused, and leaves nothing behind.
        let broken = root.join("broken");
        fake_bundle(&broken, "cc  tool\n");
        fs::remove_file(broken.join("bin").join("tool")).unwrap();
        assert!(stage_runtime(&TEST_KIND, &broken, &runtime, "0.3.0").is_err());
        assert!(!runtime.join("test-0.3.0").exists());
        // No temp folders are left behind.
        for entry in fs::read_dir(&runtime).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with(".test-"), "{name:?}");
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn trash_names_stay_next_to_the_folder() {
        let dir = std::env::temp_dir().join("runtime").join("ptyd-2.0.0");
        let one = trash_name(&dir);
        let two = trash_name(&dir);
        assert_ne!(one, two);
        assert_eq!(one.parent(), dir.parent());
        let name = one.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with(".trash-ptyd-2.0.0-"), "{name}");
    }

    #[test]
    fn manifest_names_are_fnv1a() {
        assert_eq!(fnv32(b""), 0x811c_9dc5);
        assert_eq!(fnv32(b"a"), 0xe40c_292c);
    }
}
