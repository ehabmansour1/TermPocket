//! The engine: the Node agent, run hidden by the host from a versioned copy of the bundled files.
//!
//! - [`stage_runtime`] copies `<resources>/engine` to `<runtime>/engine-<version>/` (copy to a
//!   temp folder, then rename), so app updates never hit a locked `node.exe`. The same staging
//!   copies the terminal host to `<runtime>/ptyd-<version>/` (ptyd.rs, [`Kind`]).
//! - [`Supervisor`] starts `node agent/src/index.js --managed` with stdin kept open (closing it
//!   stops the engine; its first line is the file services' endpoint and secret, when the host
//!   runs them; [`Supervisor::send_control`] writes later lines such as the answer to a pairing
//!   request), parses the JSON status lines on stdout ([`parse_line`]), restarts it with
//!   a 1/2/5/30 s backoff, and reports every change to a listener. On Windows the engine runs in a
//!   job object with `KILL_ON_JOB_CLOSE`, so it dies with the host. The terminals are not the
//!   engine's: they run in termpocket-ptyd, which the file services start outside every job, so
//!   stopping the host never ends a terminal.
//! - [`compose`] turns the engine status, the host mode and the migration state into the
//!   `host-status` payload the windows get.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::paths::Paths;
use crate::{append_log, hide_window};

/// The Node binary in the engine folder.
pub const NODE_BIN: &str = if cfg!(windows) { "node.exe" } else { "node" };
/// The file list with hashes, written by apps/desktop/scripts/stage-resources.mjs.
pub const MANIFEST: &str = "MANIFEST.sha256";
/// The app version the engine files belong to.
pub const VERSION_FILE: &str = "VERSION";

/// Delays before restart attempts 1, 2, 3 and every later one.
const BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(30),
];
/// A run this long resets the backoff.
const STABLE_RUN: Duration = Duration::from_secs(60);
/// How long the engine gets to exit after stdin closes before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
/// Longest text taken from a status line.
const MAX_TEXT: usize = 500;
/// Pairing requests the host keeps (the engine allows three at a time).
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
const NO_ENGINE: &str = "This build has no engine files";
const NO_START: &str = "The engine could not start";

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

/// One status line from the engine (`--managed` protocol).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EngineEvent {
    Ready(Ready),
    Relay(Relay),
    Tailscale(Tailscale),
    /// The loopback `/pair` URL.
    Pair(String),
    /// The reason the engine is about to exit.
    Fatal(String),
    /// A device asks to be paired.
    PairRequest(PairRequest),
    /// The request with this id was answered, expired or cancelled.
    PairDone(String),
    DeviceConnected(DeviceSeen),
}

/// What the host knows about its engine.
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
    /// Why the engine is not running (the last fatal message or exit).
    pub detail: Option<String>,
    /// Pairing requests waiting for an answer, oldest first (the newest three).
    pub pair_requests: Vec<PairRequest>,
    pub last_device: Option<DeviceSeen>,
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

    /// Forgets requests whose time is up (the engine denies them itself).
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

    /// Not running: everything that came from the process is gone.
    fn reset(&mut self, state: EngineState) {
        self.state = state;
        self.port = None;
        self.host = None;
        self.relay = Relay::default();
        self.tailscale = Tailscale::default();
        self.pair_url = None;
        self.pair_requests.clear();
        self.last_device = None;
    }
}

/// The engine's JSON status line, or None for anything else (log text, unknown kinds).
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

/// Whether this host runs the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    /// Startup: the legacy check has not finished.
    Deciding,
    /// The engine is this PC's TermPocket.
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
    /// `engine-` or `ptyd-`: the copy is `<runtime>/<prefix><version>`.
    pub prefix: &'static str,
    /// Files (`/`-separated, relative to the copy) a complete copy has, next to its manifest.
    pub required: &'static [&'static str],
}

/// The engine: Node and the agent.
pub const ENGINE: Kind = Kind {
    prefix: "engine-",
    required: &[NODE_BIN, "agent/src/index.js"],
};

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
    let message = format!("bad engine version {version:?}");
    Err(io::Error::new(io::ErrorKind::InvalidInput, message))
}

/// Copies a bundled folder (the engine, or ptyd) to `<runtime_dir>/<prefix><version>` unless an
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

pub(crate) fn trash_name(dir: &Path) -> PathBuf {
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

/// Deletes engine copies other than `keep` that no process uses, and leftover temp folders.
/// `ptyd-*` copies have their own gc (ptyd.rs `gc_ptyd`).
///
/// Windows: a folder whose files are in use (the engine, or a Node ptyhost, runs its `node.exe`)
/// cannot be renamed, so it is kept. macOS has no such lock: an old copy may still run a ptyhost
/// that spawns new terminals from it, so only temp leftovers are removed there.
pub fn gc_runtimes(runtime_dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(runtime_dir) else {
        return;
    };
    for entry in entries.map_while(Result::ok) {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let leftover = name.starts_with(".engine-") || name.starts_with(".trash-");
        let old_copy = name.starts_with("engine-") && cfg!(windows);
        if path == keep || !(leftover || old_copy) {
            continue;
        }
        if leftover {
            let _ = fs::remove_dir_all(&path);
            continue;
        }
        let trash = trash_name(&path);
        if fs::rename(&path, &trash).is_ok() {
            let _ = fs::remove_dir_all(trash);
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Supervisor
// ------------------------------------------------------------------------------------------------

/// What the supervisor runs.
pub struct EngineSetup {
    pub paths: Paths,
    /// `<resource_dir>/engine`, or None when the build has no engine files (dev builds).
    pub source: Option<PathBuf>,
    /// The runtime copy's version (the bundled VERSION file).
    pub version: String,
    /// The file services' handoff line (`{"t":"svc","pipe","secret"}` + newline), written to the
    /// engine's stdin after every spawn. It holds the secret: never logged.
    pub services_line: Option<String>,
}

/// Called with the new status after every change.
pub type Listener = Box<dyn Fn(&EngineStatus) + Send + Sync>;

/// Starts, watches, restarts and stops the engine. Cheap to clone (shared state).
#[derive(Clone)]
pub struct Supervisor {
    inner: Arc<Inner>,
}

struct Inner {
    setup: EngineSetup,
    shared: Mutex<Shared>,
    /// The running engine's stdin, apart from `shared`: a blocked pipe write must never hold the
    /// status lock. Never locked while `shared` is held.
    stdin: Mutex<Option<ChildStdin>>,
    changed: Condvar,
    staging: Mutex<()>,
    listener: Listener,
}

#[derive(Default)]
struct Shared {
    status: EngineStatus,
    /// The host wants the engine running.
    wanted: bool,
    /// The supervision thread is alive.
    running: bool,
    child: Option<Child>,
    /// Exits since the last start().
    crashes: u32,
    /// The fatal message of the current run.
    fatal: Option<String>,
    staged: Option<PathBuf>,
    /// The door's last `relay` line (`Supervisor::external_line`).
    external_relay: Option<Relay>,
}

impl Shared {
    /// `EngineStatus::reset`, keeping the door's relay status.
    fn reset(&mut self, state: EngineState) {
        self.status.reset(state);
        self.keep_external_relay();
    }

    fn keep_external_relay(&mut self) {
        if let Some(relay) = &self.external_relay {
            self.status.relay = relay.clone();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Supervisor {
    pub fn new(setup: EngineSetup, listener: Listener) -> Supervisor {
        let inner = Inner {
            setup,
            shared: Mutex::new(Shared::default()),
            stdin: Mutex::new(None),
            changed: Condvar::new(),
            staging: Mutex::new(()),
            listener,
        };
        Supervisor {
            inner: Arc::new(inner),
        }
    }

    pub fn status(&self) -> EngineStatus {
        self.shared().status.clone()
    }

    /// The host wants the engine running (it may be starting or restarting).
    pub fn is_wanted(&self) -> bool {
        self.shared().wanted
    }

    pub fn paths(&self) -> &Paths {
        &self.inner.setup.paths
    }

    fn shared(&self) -> MutexGuard<'_, Shared> {
        lock(&self.inner.shared)
    }

    /// A status line from the door (tp-door, in-process, M6): applied as if the engine had
    /// printed it. The door's last `relay` line is kept and re-applied after every reset and
    /// every `ready` (m67 §2.7, review RC27): while the door owns the relay, a Node restart never
    /// shows "relay off".
    pub fn external_line(&self, line: &str) {
        let Some(event) = parse_line(line) else {
            return;
        };
        let mut shared = self.shared();
        if let EngineEvent::Relay(relay) = &event {
            shared.external_relay = Some(relay.clone());
        }
        shared.status.apply(event);
        self.publish(shared);
    }

    /// Wakes waiters, then tells the listener (without holding the lock).
    fn publish(&self, shared: MutexGuard<'_, Shared>) {
        let status = shared.status.clone();
        self.inner.changed.notify_all();
        drop(shared);
        (self.inner.listener)(&status);
    }

    fn log(&self, line: &str) {
        let file = self.inner.setup.paths.logs_dir.join("engine.log");
        append_log(&file, line);
    }

    /// Runs the engine (and keeps it running) until [`Supervisor::stop`].
    pub fn start(&self) -> Result<(), String> {
        if self.inner.setup.source.is_none() {
            return Err(NO_ENGINE.into());
        }
        let mut shared = self.shared();
        shared.wanted = true;
        shared.crashes = 0;
        if shared.running {
            return Ok(());
        }
        shared.running = true;
        shared.status.state = EngineState::Starting;
        self.publish(shared);
        let me = self.clone();
        let spawned = thread::Builder::new()
            .name("engine-supervisor".into())
            .spawn(move || me.supervise());
        if let Err(e) = spawned {
            let mut shared = self.shared();
            shared.running = false;
            shared.wanted = false;
            shared.reset(EngineState::Stopped);
            self.publish(shared);
            return Err(format!("Cannot start the engine: {e}"));
        }
        Ok(())
    }

    /// Writes one control line (`{"t":"pair.decide",…}` and a newline) to the engine's stdin.
    pub fn send_control(&self, line: &str) -> Result<(), String> {
        let mut stdin = lock(&self.inner.stdin);
        let Some(pipe) = stdin.as_mut() else {
            return Err("The engine is not running".into());
        };
        let sent = pipe.write_all(line.as_bytes()).and_then(|()| pipe.flush());
        sent.map_err(|e| format!("Cannot write to the engine: {e}"))
    }

    /// Stops the engine: closes its stdin, waits up to 5 s, then kills it. Terminals keep running.
    pub fn stop(&self) {
        let mut shared = self.shared();
        shared.wanted = false;
        self.inner.changed.notify_all();
        drop(shared);
        // After `wanted` is false: run_once checks it after handing over a new stdin.
        *lock(&self.inner.stdin) = None;
        let deadline = Instant::now() + STOP_GRACE;
        while !self.child_gone() && Instant::now() < deadline {
            thread::sleep(POLL);
        }
        if let Some(child) = self.shared().child.as_mut() {
            let _ = child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut shared = self.shared();
        while shared.running {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let waited = self.inner.changed.wait_timeout(shared, deadline - now);
            shared = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn child_gone(&self) -> bool {
        let mut shared = self.shared();
        match shared.child.as_mut() {
            None => true,
            Some(child) => !matches!(child.try_wait(), Ok(None)),
        }
    }

    /// Waits until the engine is listening. Fails when it exits or stops first, or on timeout.
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut shared = self.shared();
        loop {
            if shared.status.state == EngineState::Running {
                return Ok(());
            }
            if shared.crashes > 0 {
                let detail = shared.status.detail.clone();
                return Err(detail.unwrap_or_else(|| "The engine stopped".into()));
            }
            if !shared.wanted {
                return Err("The engine is not running".into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("The engine did not start in time".into());
            }
            let waited = self.inner.changed.wait_timeout(shared, deadline - now);
            shared = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Stages the runtime copy now (so a later start, e.g. a migration's, is quick).
    pub fn prepare(&self) -> Result<PathBuf, String> {
        self.staged_dir()
    }

    /// The runtime copy, staged on first use.
    fn staged_dir(&self) -> Result<PathBuf, String> {
        let _staging = lock(&self.inner.staging);
        if let Some(dir) = self.shared().staged.clone() {
            return Ok(dir);
        }
        let setup = &self.inner.setup;
        let Some(source) = &setup.source else {
            return Err(NO_ENGINE.into());
        };
        let runtime = &setup.paths.runtime_dir;
        let staged = stage_runtime(&ENGINE, source, runtime, &setup.version);
        let dir = staged.map_err(|e| format!("Cannot copy the engine: {e}"))?;
        gc_runtimes(runtime, &dir);
        self.shared().staged = Some(dir.clone());
        Ok(dir)
    }

    fn supervise(&self) {
        let mut attempt: usize = 0;
        loop {
            let began = Instant::now();
            let reason = match self.run_once() {
                Ok(reason) | Err(reason) => reason,
            };
            *lock(&self.inner.stdin) = None;
            let mut shared = self.shared();
            shared.child = None;
            if !shared.wanted {
                self.finish(shared);
                return;
            }
            shared.crashes += 1;
            let detail = shared.fatal.take().unwrap_or(reason);
            self.log(&format!("engine stopped: {detail}"));
            shared.reset(EngineState::Crashed);
            shared.status.detail = Some(detail);
            if began.elapsed() >= STABLE_RUN {
                attempt = 0;
            }
            let delay = BACKOFF[attempt.min(BACKOFF.len() - 1)];
            attempt += 1;
            self.publish(shared);
            let deadline = Instant::now() + delay;
            let mut shared = self.shared();
            while shared.wanted {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let waited = self.inner.changed.wait_timeout(shared, deadline - now);
                shared = waited.unwrap_or_else(PoisonError::into_inner).0;
            }
            if !shared.wanted {
                self.finish(shared);
                return;
            }
            shared.status.state = EngineState::Starting;
            self.publish(shared);
        }
    }

    /// The supervision thread ends: the engine is stopped.
    fn finish(&self, mut shared: MutexGuard<'_, Shared>) {
        shared.running = false;
        shared.reset(EngineState::Stopped);
        self.publish(shared);
    }

    /// One engine process, from spawn to exit. Ok/Err both carry the reason it ended.
    fn run_once(&self) -> Result<String, String> {
        let dir = self.staged_dir()?;
        let mut child = self.spawn(&dir)?;
        self.join_job(&child);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        self.hand_stdin(child.stdin.take());
        {
            let mut shared = self.shared();
            if !shared.wanted {
                drop(shared);
                *lock(&self.inner.stdin) = None;
                let _ = child.kill();
                let _ = child.wait();
                return Ok("stopped".into());
            }
            shared.fatal = None;
            shared.child = Some(child);
        }
        if let Some(stderr) = stderr {
            self.pipe_to_log(stderr);
        }
        let finished = stdout.map(|out| self.watch_status(out));
        let reason = self.wait_exit();
        // The last lines (a fatal message) may still be on their way.
        if let Some(finished) = finished {
            let _ = finished.recv_timeout(Duration::from_millis(500));
        }
        reason
    }

    /// Keeps a new engine's stdin for [`Supervisor::send_control`]. Every spawn (restarts too)
    /// first learns where the file services listen: that line goes out under the same lock, so it
    /// is the first line the engine reads. Never log the line (it holds the secret).
    fn hand_stdin(&self, stdin: Option<ChildStdin>) {
        let mut slot = lock(&self.inner.stdin);
        *slot = stdin;
        let services_line = self.inner.setup.services_line.as_deref();
        if let (Some(line), Some(pipe)) = (services_line, slot.as_mut()) {
            let sent = pipe.write_all(line.as_bytes()).and_then(|()| pipe.flush());
            if let Err(e) = sent {
                let why = format!("could not hand the services endpoint to the engine: {e}");
                self.log(&why);
            }
        }
    }

    /// Reads the status lines on their own thread, so a grandchild that keeps stdout open cannot
    /// hide the engine's exit. The receiver gets a message (or disconnects) when reading ends.
    fn watch_status(&self, stdout: ChildStdout) -> Receiver<()> {
        let (done, finished) = mpsc::channel();
        let me = self.clone();
        let spawned = thread::Builder::new()
            .name("engine-stdout".into())
            .spawn(move || {
                me.read_status(stdout);
                let _ = done.send(());
            });
        if let Err(e) = spawned {
            self.log(&format!("cannot read the engine's stdout: {e}"));
        }
        finished
    }

    /// Windows: the engine ends with the host (its ptyhost is outside the job).
    #[cfg(windows)]
    fn join_job(&self, child: &Child) {
        if let Err(e) = job::assign(child) {
            self.log(&format!("job object: {e}"));
        }
    }

    #[cfg(not(windows))]
    fn join_job(&self, _child: &Child) {}

    fn spawn(&self, dir: &Path) -> Result<Child, String> {
        let config = &self.inner.setup.paths.config_dir;
        let entry = dir.join("agent").join("src").join("index.js");
        let mut cmd = Command::new(dir.join(NODE_BIN));
        cmd.arg(entry);
        cmd.arg("--managed");
        cmd.current_dir(dir.join("agent"));
        cmd.env("TERMPOCKET_HOME", config);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        hide_window(&mut cmd);
        let child = cmd.spawn();
        child.map_err(|e| format!("Engine start failed: {e}"))
    }

    /// Applies the status lines until stdout closes; other lines go to engine.log.
    fn read_status(&self, stdout: impl Read) {
        let reader = BufReader::new(stdout);
        for line in reader.split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line);
            let Some(event) = parse_line(&line) else {
                self.log(line.trim_end());
                continue;
            };
            let mut shared = self.shared();
            if let EngineEvent::Fatal(message) = &event {
                shared.fatal = Some(message.clone());
            }
            let ready = matches!(event, EngineEvent::Ready(_));
            shared.status.apply(event);
            if ready {
                shared.keep_external_relay();
            }
            self.publish(shared);
        }
    }

    fn pipe_to_log(&self, stderr: impl Read + Send + 'static) {
        let me = self.clone();
        let spawned = thread::Builder::new()
            .name("engine-stderr".into())
            .spawn(move || me.copy_to_log(stderr));
        if let Err(e) = spawned {
            self.log(&format!("cannot read the engine's stderr: {e}"));
        }
    }

    fn copy_to_log(&self, stream: impl Read) {
        let reader = BufReader::new(stream);
        for line in reader.split(b'\n').map_while(Result::ok) {
            self.log(String::from_utf8_lossy(&line).trim_end());
        }
    }

    fn wait_exit(&self) -> Result<String, String> {
        loop {
            {
                let mut shared = self.shared();
                let Some(child) = shared.child.as_mut() else {
                    return Ok("stopped".into());
                };
                match child.try_wait() {
                    Ok(Some(status)) => return Ok(exit_reason(status)),
                    Ok(None) => {}
                    Err(e) => return Err(e.to_string()),
                }
            }
            thread::sleep(POLL);
        }
    }
}

/// migrate.rs drives the engine through this during a migration and its health check.
impl crate::migrate::EngineControl for Supervisor {
    fn start(&self) -> Result<(), String> {
        Supervisor::start(self)
    }

    fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
        Supervisor::wait_ready(self, timeout)
    }

    fn stop(&self) {
        Supervisor::stop(self)
    }
}

fn exit_reason(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("The engine exited with code {code}"),
        None => "The engine was ended".into(),
    }
}

/// The Windows job object that ends the engine with the host.
#[cfg(windows)]
mod job {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::sync::OnceLock;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    };

    /// The job handle as an integer (a HANDLE is not Send). Never closed: the system closes it
    /// when the host exits, and that ends every process in the job.
    static JOB: OnceLock<Result<usize, String>> = OnceLock::new();

    /// Only the engine itself is in the job: what it starts breaks away silently. Above all the
    /// ptyhost, should it ever be started as a plain detached child (ptyhostClient.js falls back
    /// to that when WMI fails): closing the job must never end the terminals. The engine's other
    /// children (the screen helper) exit by themselves once the engine's pipes close.
    fn create() -> Result<usize, String> {
        let basic = JOBOBJECT_BASIC_LIMIT_INFORMATION {
            LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
            ..Default::default()
        };
        let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
            BasicLimitInformation: basic,
            ..Default::default()
        };
        let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>();
        let size = u32::try_from(size).map_err(|e| e.to_string())?;
        let info_ptr: *const c_void = std::ptr::addr_of!(info).cast();
        // SAFETY: plain Win32 calls; `info` outlives the call and `size` is its size.
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null());
            let job = job.map_err(|e| e.to_string())?;
            let class = JobObjectExtendedLimitInformation;
            let set = SetInformationJobObject(job, class, info_ptr, size);
            set.map_err(|e| e.to_string())?;
            Ok(job.0 as usize)
        }
    }

    /// Puts the engine in the job.
    pub fn assign(child: &Child) -> Result<(), String> {
        let job = JOB.get_or_init(create).clone()?;
        let job = HANDLE(job as *mut c_void);
        let process = HANDLE(child.as_raw_handle());
        // SAFETY: both handles are valid: the job is never closed and the child is alive.
        let assigned = unsafe { AssignProcessToJobObject(job, process) };
        assigned.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let unique = format!("termpocket-engine-test-{name}-{}", std::process::id());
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

    fn fake_engine(dir: &Path, manifest: &str) {
        let src = dir.join("agent").join("src");
        let module = dir.join("agent").join("node_modules").join("x");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&module).unwrap();
        fs::write(dir.join(NODE_BIN), "node").unwrap();
        fs::write(src.join("index.js"), "//").unwrap();
        fs::write(module.join("index.js"), "//").unwrap();
        fs::write(dir.join(VERSION_FILE), "0.2.0\n").unwrap();
        fs::write(dir.join(MANIFEST), manifest).unwrap();
    }

    #[test]
    fn stages_runtime_copies() {
        let root = temp_dir("stage");
        let source = root.join("resources").join("engine");
        let runtime = root.join("runtime");
        fake_engine(&source, "aa  node\n");
        assert_eq!(bundled_version(&source, "9.9.9"), "0.2.0");
        assert_eq!(bundled_version(&root, "9.9.9"), "9.9.9");

        let dir = stage_runtime(&ENGINE, &source, &runtime, "0.2.0").unwrap();
        assert_eq!(dir, runtime.join("engine-0.2.0"));
        let module = dir.join("agent").join("node_modules").join("x");
        assert!(module.join("index.js").is_file());

        // Same manifest: kept as it is (a marker file survives).
        fs::write(dir.join("marker"), "x").unwrap();
        let again = stage_runtime(&ENGINE, &source, &runtime, "0.2.0");
        assert_eq!(again.unwrap(), dir);
        assert!(dir.join("marker").exists());

        // Other contents for the same version: replaced.
        fs::write(source.join(MANIFEST), "bb  node\n").unwrap();
        let again = stage_runtime(&ENGINE, &source, &runtime, "0.2.0");
        assert_eq!(again.unwrap(), dir);
        assert!(!dir.join("marker").exists());
        let manifest = fs::read_to_string(dir.join(MANIFEST)).unwrap();
        assert_eq!(manifest, "bb  node\n");

        // No temp folders are left behind; old copies are collected.
        let old = runtime.join("engine-0.1.0");
        fake_engine(&old, "old");
        let leftover = runtime.join(".engine-0.1.0.tmp-1");
        fs::create_dir_all(&leftover).unwrap();
        // The terminal host's copies have their own gc (ptyd.rs).
        let ptyd = runtime.join("ptyd-2.0.0");
        fs::create_dir_all(&ptyd).unwrap();
        gc_runtimes(&runtime, &dir);
        assert!(!leftover.exists());
        assert!(ptyd.exists());
        // Kept elsewhere: an old copy may still run a ptyhost (Windows removes it unless in use).
        if !cfg!(windows) {
            assert!(old.exists());
        }
        assert!(dir.exists());

        assert!(stage_runtime(&ENGINE, &source, &runtime, "../x").is_err());
        assert!(stage_runtime(&ENGINE, &root, &runtime, "0.2.0").is_err());
        // A bundle without the agent is refused, and leaves nothing behind.
        let broken = root.join("broken");
        fake_engine(&broken, "cc  node\n");
        fs::remove_file(broken.join("agent").join("src").join("index.js")).unwrap();
        assert!(stage_runtime(&ENGINE, &broken, &runtime, "0.3.0").is_err());
        assert!(!runtime.join("engine-0.3.0").exists());
        for entry in fs::read_dir(&runtime).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().starts_with(".engine-0.3.0"));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supervisor_without_engine_files() {
        let root = temp_dir("supervisor");
        let setup = EngineSetup {
            paths: Paths::under(&root),
            source: None,
            version: "0.2.0".into(),
            services_line: None,
        };
        let engine = Supervisor::new(setup, Box::new(|_| {}));
        assert!(engine.start().is_err());
        assert!(!engine.is_wanted());
        let waited = engine.wait_ready(Duration::from_millis(10));
        assert!(waited.is_err());
        engine.stop();
        assert_eq!(engine.status().state, EngineState::Stopped);
        let sent = engine.send_control(&decide_line("r_12345678", true));
        assert!(sent.is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn the_door_relay_survives_engine_resets() {
        let root = temp_dir("external-relay");
        let setup = EngineSetup {
            paths: Paths::under(&root),
            source: None,
            version: "0.2.0".into(),
            services_line: None,
        };
        let engine = Supervisor::new(setup, Box::new(|_| {}));
        engine.external_line("not json");
        assert_eq!(engine.status().relay, Relay::default());
        let line = r#"{"t":"relay","state":"connected","url":"https://pc.example.com"}"#;
        engine.external_line(line);
        assert_eq!(engine.status().relay.state, "connected");
        let mut shared = engine.shared();
        shared.reset(EngineState::Crashed);
        assert_eq!(shared.status.relay.state, "connected");
        shared.status.apply(EngineEvent::Relay(Relay::default()));
        shared.keep_external_relay();
        assert_eq!(shared.status.relay.state, "connected");
        drop(shared);
        engine.external_line(r#"{"t":"relay","state":"off"}"#);
        let mut shared = engine.shared();
        shared.reset(EngineState::Stopped);
        assert_eq!(shared.status.relay.state, "off");
        drop(shared);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn backoff_is_short_then_long() {
        let secs: Vec<u64> = BACKOFF.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, vec![1, 2, 5, 30]);
        assert_eq!(fnv32(b""), 0x811c_9dc5);
    }
}
