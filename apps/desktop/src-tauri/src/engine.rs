//! The engine: the Node agent, run hidden by the host from a versioned copy of the bundled files.
//!
//! - [`stage_runtime`] copies `<resources>/engine` to `<runtime>/engine-<version>/` (copy to a
//!   temp folder, then rename), so app updates never hit a locked `node.exe`. The Node ptyhost the
//!   engine starts inherits `process.execPath`, so it runs from that copy too.
//! - [`Supervisor`] starts `node agent/src/index.js --managed` with stdin kept open (closing it
//!   stops the engine; its first line is the file services' endpoint and secret, when the host
//!   runs them), parses the JSON status lines on stdout ([`parse_line`]), restarts it with
//!   a 1/2/5/30 s backoff, and reports every change to a listener. On Windows the engine runs in a
//!   job object with `KILL_ON_JOB_CLOSE`, so it dies with the host. The ptyhost is started by the
//!   engine through WMI, so it is outside that job: stopping the host never ends a terminal. The
//!   job also lets the engine's children break away silently, so a ptyhost started as a plain
//!   child (the fallback when WMI fails) is outside it too.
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

/// `{state: "off"|"connecting"|"connected"|"error", detail?}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Relay {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Default for Relay {
    fn default() -> Self {
        Relay {
            state: "off".into(),
            detail: None,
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
}

impl EngineStatus {
    pub fn apply(&mut self, event: EngineEvent) {
        match event {
            EngineEvent::Ready(ready) => self.ready(ready),
            EngineEvent::Relay(relay) => self.relay = relay,
            EngineEvent::Tailscale(tailscale) => self.tailscale = tailscale,
            EngineEvent::Pair(url) => self.pair_url = Some(url),
            EngineEvent::Fatal(message) => self.detail = Some(message),
        }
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
    }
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
    }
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

/// Copies the bundled engine to `<runtime_dir>/engine-<version>` unless an identical copy is
/// there; returns the copy's folder.
///
/// The copy is made in a temp folder and renamed into place, so a half copy never counts. When
/// the folder exists with other contents and cannot be replaced (a running process holds its
/// files), the copy goes to `engine-<version>-<content hash>` instead.
pub fn stage_runtime(source: &Path, runtime_dir: &Path, version: &str) -> io::Result<PathBuf> {
    check_version(version)?;
    let manifest = fs::read(source.join(MANIFEST))?;
    let target = runtime_dir.join(format!("engine-{version}"));
    if is_staged(&target, &manifest) {
        return Ok(target);
    }
    let alt_name = format!("engine-{version}-{:08x}", fnv32(&manifest));
    let alt = runtime_dir.join(alt_name);
    if is_staged(&alt, &manifest) {
        return Ok(alt);
    }
    fs::create_dir_all(runtime_dir)?;
    let tmp_name = format!(".engine-{version}.tmp-{}", std::process::id());
    let tmp = runtime_dir.join(tmp_name);
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    if let Err(e) = copy_dir(source, &tmp) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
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
fn is_staged(dir: &Path, manifest: &[u8]) -> bool {
    let listed = fs::read(dir.join(MANIFEST));
    let same = listed.is_ok_and(|m| m == manifest);
    let entry = dir.join("agent").join("src").join("index.js");
    same && dir.join(NODE_BIN).is_file() && entry.is_file()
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

fn trash_name(dir: &Path) -> PathBuf {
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

/// Deletes runtime copies other than `keep` that no process uses, and leftover temp folders.
///
/// Windows: a folder whose files are in use (the engine or a ptyhost runs its `node.exe`) cannot
/// be renamed, so it is kept. macOS has no such lock: an old copy may still run a ptyhost that
/// spawns new terminals from it, so only temp leftovers are removed there.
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
    stdin: Option<ChildStdin>,
    /// Exits since the last start().
    crashes: u32,
    /// The fatal message of the current run.
    fatal: Option<String>,
    staged: Option<PathBuf>,
}

/// Ends every terminal through the engine's own ptyhost client (as uninstall-autostart.ps1 did).
const END_TERMINALS_JS: &str = r#"
const { pathToFileURL } = require('node:url');
const [file, dir] = process.argv.slice(1);
import(pathToFileURL(file).href)
  .then(async (m) => {
    const had = await m.shutdownPtyHost({ pipe: m.resolvePipe(dir), configDir: dir });
    console.log(had ? 'stopped' : 'none');
  })
  .catch((e) => {
    console.log('error: ' + e.message);
    process.exitCode = 1;
  });
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Supervisor {
    pub fn new(setup: EngineSetup, listener: Listener) -> Supervisor {
        let inner = Inner {
            setup,
            shared: Mutex::new(Shared::default()),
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
            shared.status.reset(EngineState::Stopped);
            self.publish(shared);
            return Err(format!("Cannot start the engine: {e}"));
        }
        Ok(())
    }

    /// Stops the engine: closes its stdin, waits up to 5 s, then kills it. Terminals keep running.
    pub fn stop(&self) {
        let mut shared = self.shared();
        shared.wanted = false;
        shared.stdin = None;
        self.inner.changed.notify_all();
        drop(shared);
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

    /// Ends every terminal on this PC (the ptyhost's `shutdown`), with the engine's own Node.
    /// Returns "stopped", or "none" when no ptyhost was running.
    pub fn end_terminals(&self) -> Result<String, String> {
        let dir = self.staged_dir()?;
        let config = &self.inner.setup.paths.config_dir;
        let src = dir.join("agent").join("src");
        let mut cmd = Command::new(dir.join(NODE_BIN));
        cmd.args(["-e", END_TERMINALS_JS]);
        cmd.arg(src.join("ptyhostClient.js"));
        cmd.arg(config);
        cmd.current_dir(dir.join("agent"));
        cmd.env("TERMPOCKET_HOME", config);
        cmd.stdin(Stdio::null());
        hide_window(&mut cmd);
        let out = cmd.output().map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && !text.starts_with("error") {
            return Ok(text);
        }
        Err(format!("Could not end the terminals: {text}"))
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
        let staged = stage_runtime(source, runtime, &setup.version);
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
            let mut shared = self.shared();
            shared.child = None;
            shared.stdin = None;
            if !shared.wanted {
                self.finish(shared);
                return;
            }
            shared.crashes += 1;
            let detail = shared.fatal.take().unwrap_or(reason);
            self.log(&format!("engine stopped: {detail}"));
            shared.status.reset(EngineState::Crashed);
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
        shared.status.reset(EngineState::Stopped);
        self.publish(shared);
    }

    /// One engine process, from spawn to exit. Ok/Err both carry the reason it ended.
    fn run_once(&self) -> Result<String, String> {
        let dir = self.staged_dir()?;
        let mut child = self.spawn(&dir)?;
        self.join_job(&child);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let mut stdin = child.stdin.take();
        // Every spawn (restarts too) learns where the file services listen. Never log the line.
        let services_line = self.inner.setup.services_line.as_deref();
        if let (Some(line), Some(pipe)) = (services_line, stdin.as_mut()) {
            let sent = pipe.write_all(line.as_bytes()).and_then(|()| pipe.flush());
            if let Err(e) = sent {
                let why = format!("could not hand the services endpoint to the engine: {e}");
                self.log(&why);
            }
        }
        {
            let mut shared = self.shared();
            if !shared.wanted {
                drop(shared);
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                return Ok("stopped".into());
            }
            shared.fatal = None;
            shared.stdin = stdin;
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
            shared.status.apply(event);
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
            detail: None,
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

        let dir = stage_runtime(&source, &runtime, "0.2.0").unwrap();
        assert_eq!(dir, runtime.join("engine-0.2.0"));
        let module = dir.join("agent").join("node_modules").join("x");
        assert!(module.join("index.js").is_file());

        // Same manifest: kept as it is (a marker file survives).
        fs::write(dir.join("marker"), "x").unwrap();
        assert_eq!(stage_runtime(&source, &runtime, "0.2.0").unwrap(), dir);
        assert!(dir.join("marker").exists());

        // Other contents for the same version: replaced.
        fs::write(source.join(MANIFEST), "bb  node\n").unwrap();
        assert_eq!(stage_runtime(&source, &runtime, "0.2.0").unwrap(), dir);
        assert!(!dir.join("marker").exists());
        let manifest = fs::read_to_string(dir.join(MANIFEST)).unwrap();
        assert_eq!(manifest, "bb  node\n");

        // No temp folders are left behind; old copies are collected.
        let old = runtime.join("engine-0.1.0");
        fake_engine(&old, "old");
        let leftover = runtime.join(".engine-0.1.0.tmp-1");
        fs::create_dir_all(&leftover).unwrap();
        gc_runtimes(&runtime, &dir);
        assert!(!leftover.exists());
        // Kept elsewhere: an old copy may still run a ptyhost (Windows removes it unless in use).
        if !cfg!(windows) {
            assert!(old.exists());
        }
        assert!(dir.exists());

        assert!(stage_runtime(&source, &runtime, "../x").is_err());
        assert!(stage_runtime(&root, &runtime, "0.2.0").is_err());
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
        assert!(engine.end_terminals().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn backoff_is_short_then_long() {
        let secs: Vec<u64> = BACKOFF.iter().map(Duration::as_secs).collect();
        assert_eq!(secs, vec![1, 2, 5, 30]);
        assert_eq!(fnv32(b""), 0x811c_9dc5);
    }
}
