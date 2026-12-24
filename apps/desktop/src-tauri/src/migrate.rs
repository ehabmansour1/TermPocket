//! Moving the TermPocket install from before the app into the app (Windows).
//!
//! The old install is a git checkout, or `%LOCALAPPDATA%\Programs\TermPocket` from install.ps1.
//! It starts at logon through the scheduled tasks "TermPocket Agent" and "TermPocket Monitor" (or
//! Startup-folder shortcuts), which run VBScript launchers in `%APPDATA%\TermPocket`
//! (scripts/install-autostart.ps1). Before the rename these were "VS Control Agent" and
//! "VS Control Monitor" with launchers in `%APPDATA%\VSControl`.
//!
//! The old agent and the engine share the config folder (pairing token, port, relay.json), so a
//! move only changes who runs it: disable the old tasks, set the Startup shortcuts aside, stop the
//! old agent and its tray monitor, start the engine and wait until it is ready. If anything fails,
//! all of that is switched back. The terminals host (`agent\src\ptyhost.js`) is never stopped:
//! the engine reconnects to it, so the terminals keep running.
//!
//! Stopping is narrow on purpose: one process at a time (never a tree), only processes matched by
//! their command line, never anything that runs below a terminals host (a shell, a test run, an
//! agent someone started in a terminal) or below this app's engine, and each one only if it is
//! still the process that was listed (same name and start time: Windows reuses pids quickly).
//!
//! A move deletes nothing. [`deferred_cleanup`] deletes the old tasks, and the folder of a release
//! install (never a git checkout), once the 14-day revert window is over and the old terminals
//! host has exited. It never touches the registry (the Settings > Apps entry) or the config folder.
//!
//! Every outside command goes through [`Runner`], so the tests use a fake. On macOS there is no
//! old install: [`detect`] finds nothing and [`state`] is always `none`.
//!
//! At host start, call [`deferred_cleanup`] first (it also rolls back a move that a crash
//! interrupted), then [`detect`] and [`state`]. The public functions never run at the same time
//! in one process: a second move or revert while one runs is refused.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard, TryLockError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::paths::Paths;

/// How long "Revert to previous agent" stays available after a move (14 days).
pub const REVERT_WINDOW_MS: u64 = 14 * 24 * 60 * 60 * 1000;
/// How long the engine has to report ready before a move is rolled back.
pub const READY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the old agent has to free its port once stopped.
const PORT_FREE_MS: u64 = 15_000;
/// `migrate --revert` (another process) leaves a "pending" move younger than this alone: the app
/// may be in the middle of it. The app itself rolls back a pending move at its next start.
const INTERRUPTED_MS: u64 = 5 * 60 * 1000;
/// How far up the parent chain [`sheltered`] looks for a terminals host.
const MAX_DEPTH: usize = 32;
/// The agent's default port (DEFAULTS.port in agent/src/config.js).
const DEFAULT_PORT: u16 = 8765;

/// In `data_dir`: the move's state, and the Startup shortcuts set aside until cleanup.
const STATE_FILE: &str = "migration.json";
const BACKUP_DIR: &str = "migration-backup";
/// In `logs_dir`.
const LOG_FILE: &str = "migrate.log";
const REPORT_FILE: &str = "migrate-report.txt";

/// A release install's marker files (scripts/install.ps1).
const INSTALL_MARKER: &str = "termpocket-install.json";
const BUNDLE_MARKER: &str = "termpocket-bundle.json";

/// Command-line fragments, compared lowercase with forward slashes (see [`norm`]).
const AGENT_ENTRY: &str = "agent/src/index.js";
const ENTRY_TAIL: &str = "/agent/src/index.js";
const MONITOR_TAIL: &str = "/scripts/monitor-tray.ps1";
const MONITOR_SCRIPT: &str = "monitor-tray.ps1";
const PTYHOST_SCRIPT: &str = "ptyhost.js";
/// monitor-tray.ps1's test modes: they exit by themselves, and they are not the old install.
const MONITOR_TEST_FLAGS: [&str; 4] = [
    "-once",
    "-smokeseconds",
    "-saveiconsto",
    "-processtargetstest",
];

/// Under `%WINDIR%` and `%APPDATA%`.
const POWERSHELL: &str = r"System32\WindowsPowerShell\v1.0\powershell.exe";
const STARTUP: &str = r"Microsoft\Windows\Start Menu\Programs\Startup";

const NOTHING_HERE: &str = "There is no previous TermPocket install to move on this system.";
const NOTHING_HERE_REPORT: &str = "TermPocket migrate --dry-run

Nothing to move: on this system TermPocket is always a fresh install.
";
const NOT_FOUND: &str = "No previous TermPocket install was found.";
const MOVED: &str = "TermPocket now runs inside the app. Your terminals kept running.";
const ALREADY_MOVED: &str = "TermPocket already runs inside the app.";
const REVERTED: &str = "The previous TermPocket agent runs again.";
const DECLINED: &str = "Not now: the previous TermPocket agent keeps running.";
const NOTHING_TO_REVERT: &str = "There is no move to revert.";
const ALREADY_REMOVED: &str = "The previous install was already removed.";
const INTERRUPTED: &str = "The move was interrupted; the previous agent was started again.";
pub const BUSY: &str = "A move or revert is already running.";
const MOVE_RUNNING: &str = "A move is running (or stopped less than 5 minutes ago). Try again in \
a few minutes, or start TermPocket: it rolls back an interrupted move.";
/// The engine uses the settings folder the old agent uses; without its config.json there is no
/// pairing to keep (or the old install keeps its settings elsewhere), so nothing is moved.
const NO_CONFIG: &str = "Nothing was changed: the previous agent's settings (config.json) are \
not in the settings folder the app uses. Start the previous agent once, then try again.";
/// `"ptyHost": false` keeps the terminals inside the agent process: stopping it would end them.
const IN_PROCESS: &str = "Nothing was changed: your terminals run inside the previous agent \
(\"ptyHost\": false in config.json), so stopping it would end them. Remove that setting and \
restart the previous agent first.";

const DRY_RUN_NOTE: &str = "Nothing was changed. This is what \"Move\" in the app would do.";
const TASKS_TITLE: &str = "Scheduled tasks (disabled by a move, deleted after the revert window):";
const SHORTCUTS_TITLE: &str = "Startup shortcuts (set aside by a move):";
const LAUNCHERS_TITLE: &str = "Launchers (kept):";
const ROOTS_TITLE: &str = "Install folders:";
const STOP_TITLE: &str = "Processes a move stops, in this order:";
const KEEP_TITLE: &str = "Processes a move never touches:";
const PLAN: &str = r"What a move does:
  1. Saves the tasks' current state to <data>\migration.json.
  2. Disables the tasks above (schtasks /Change /DISABLE) and moves the Startup shortcuts
     to <data>\migration-backup. Nothing is deleted.
  3. Stops the processes listed above, one at a time and never their children. The terminals
     host keeps running, and so do your terminals and everything started in them.
  4. Waits until the old agent's port is free, starts the engine with the same settings
     folder (same pairing, port and relay) and waits up to 60 s until it is ready.
  5. If anything fails, it stops the engine, re-enables the old tasks and starts them again.
  6. Revert to previous agent stays available for 14 days. After that, once the old
     terminals host has exited, the old tasks are deleted, and so is
     %LOCALAPPDATA%\Programs\TermPocket if it is the install. A git checkout is never deleted.
";

/// Lists every process as JSON (`CreationMs`: start time, Unix ms), so the parent chains are
/// whole (a shell below a terminals host may run through bash.exe or claude.exe); the command line
/// only for the programs the old install runs.
const PS_LIST: &str = r#"$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$epoch = [datetime]'1970-01-01'
$names = 'node.exe', 'wscript.exe', 'cscript.exe', 'cmd.exe', 'powershell.exe', 'pwsh.exe'
$list = @(Get-CimInstance Win32_Process | ForEach-Object {
  $ms = $null
  if ($_.CreationDate) { $ms = [long]($_.CreationDate.ToUniversalTime() - $epoch).TotalMilliseconds }
  $cl = $null
  if ($names -contains $_.Name) { $cl = $_.CommandLine }
  [pscustomobject]@{
    ProcessId = $_.ProcessId; ParentProcessId = $_.ParentProcessId; Name = $_.Name
    CommandLine = $cl; CreationMs = $ms
  }
})
ConvertTo-Json -InputObject $list -Compress -Depth 2
"#;

/// Ends processes one by one (`Stop-Verified <pid> '<name>' <CreationMs or -1>` lines follow),
/// each only while that pid is still the listed process: same name and, when known, the same
/// start time, computed as in [`PS_LIST`]. Never a process tree. One line of output per pid.
const PS_STOP: &str = r#"$ProgressPreference = 'SilentlyContinue'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$epoch = [datetime]'1970-01-01'
function Stop-Verified([long]$Id, [string]$Name, [long]$Ms) {
  $p = Get-CimInstance Win32_Process -Filter "ProcessId=$Id" -ErrorAction SilentlyContinue
  if (-not $p) { "gone $Id"; return }
  if ($p.Name -ne $Name) { "skipped $Id (now $($p.Name))"; return }
  $c = -1
  if ($p.CreationDate) { $c = [long]($p.CreationDate.ToUniversalTime() - $epoch).TotalMilliseconds }
  if ($Ms -ge 0 -and $c -ne $Ms) { "skipped $Id (another process has that pid now)"; return }
  try { Stop-Process -Id $Id -Force -ErrorAction Stop; "stopped $Id" }
  catch { "failed $Id $($_.Exception.Message)" }
}
"#;

/// Asks a running tray monitor to quit cleanly (it also removes its icon), like the scripts do.
const PS_MONITOR_EXIT: &str = r"$ProgressPreference = 'SilentlyContinue'
foreach ($name in 'Local\TermPocket.Monitor.Exit', 'Local\VSControl.Monitor.Exit') {
  try {
    $ev = [Threading.EventWaitHandle]::OpenExisting($name)
    [void]$ev.Set()
    $ev.Dispose()
  } catch { }
}
";

/// One thing the old install starts at logon: a task, or a Startup shortcut, runs a launcher.
struct Entry {
    task: &'static str,
    shortcut: &'static str,
    folder: &'static str,
    launcher: &'static str,
    role: Role,
}

impl Entry {
    /// The launcher in `%APPDATA%`.
    fn launcher_in(&self, locs: &Locations) -> PathBuf {
        locs.appdata.join(self.folder).join(self.launcher)
    }
}

/// Agents before monitors, so a restored install starts its agent first.
const ENTRIES: [Entry; 4] = [
    Entry {
        task: "TermPocket Agent",
        shortcut: "TermPocket Agent.lnk",
        folder: "TermPocket",
        launcher: "termpocket-agent.vbs",
        role: Role::AgentLauncher,
    },
    Entry {
        task: "TermPocket Monitor",
        shortcut: "TermPocket Monitor.lnk",
        folder: "TermPocket",
        launcher: "termpocket-monitor.vbs",
        role: Role::MonitorLauncher,
    },
    Entry {
        task: "VS Control Agent",
        shortcut: "VS Control Agent.lnk",
        folder: "VSControl",
        launcher: "vscontrol-agent.vbs",
        role: Role::AgentLauncher,
    },
    Entry {
        task: "VS Control Monitor",
        shortcut: "VS Control Monitor.lnk",
        folder: "VSControl",
        launcher: "vscontrol-monitor.vbs",
        role: Role::MonitorLauncher,
    },
];

// ---- public types -----------------------------------------------------------------------------

/// Where a move stands (persisted in `<data>/migration.json`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Never moved, never declined.
    #[default]
    None,
    /// A move is running (or was interrupted: [`deferred_cleanup`] rolls it back).
    Pending,
    /// Moved: the engine runs; the old tasks stay disabled until cleanup.
    Done,
    /// "Not now", or reverted: the old agent runs and the app does not move it by itself.
    Declined,
    /// The last move failed and was rolled back; `detail` says why.
    Failed,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::None => "none",
            Phase::Pending => "pending",
            Phase::Done => "done",
            Phase::Declined => "declined",
            Phase::Failed => "failed",
        }
    }
}

/// The move's state as `host_status` reports it: `{state, detail?, revertUntil?}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MigrationState {
    pub state: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Until when (Unix ms) the window is over; set only while revert is possible (`done`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revert_until: Option<u64>,
}

/// `<data>/migration.json`: the state plus what a rollback, revert or cleanup needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct MigrationRecord {
    pub state: Phase,
    pub detail: Option<String>,
    /// The old tasks as they were before the move.
    pub tasks: Vec<TaskRecord>,
    /// Startup shortcuts that were set aside.
    pub shortcuts: Vec<ShortcutRecord>,
    /// The old install's folders (git checkouts, release installs).
    pub roots: Vec<String>,
    /// `%LOCALAPPDATA%\Programs\TermPocket` when it was the release install.
    pub install_dir: Option<PathBuf>,
    pub port: u16,
    pub started_at: Option<u64>,
    pub finished_at: Option<u64>,
    pub revert_until: Option<u64>,
    pub cleaned_at: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TaskRecord {
    pub name: String,
    pub enabled: bool,
}

impl TaskRecord {
    fn of(task: &LegacyTask) -> TaskRecord {
        TaskRecord {
            name: task.name.clone(),
            enabled: task.enabled,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ShortcutRecord {
    pub original: PathBuf,
    pub backup: PathBuf,
}

/// A scheduled task of the old install (`schtasks /Query /XML`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyTask {
    pub name: String,
    pub enabled: bool,
    pub command: String,
    pub arguments: String,
    pub working_directory: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RootKind {
    /// A release install (has termpocket-install.json).
    Installed,
    /// A git checkout: never deleted.
    Checkout,
    Unknown,
}

/// A folder the old install runs from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyRoot {
    pub path: String,
    pub kind: RootKind,
}

/// What a process is to a move. The order is the order a move stops them in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Role {
    /// wscript.exe running termpocket-monitor.vbs (it would restart the monitor).
    MonitorLauncher,
    /// powershell.exe scripts\monitor-tray.ps1, the old tray icon.
    Monitor,
    /// wscript.exe running termpocket-agent.vbs (it would restart the agent).
    AgentLauncher,
    /// The launcher's `cmd.exe /c node ...\agent\src\index.js >> agent.log`.
    AgentShell,
    /// node.exe ...\agent\src\index.js of the old install.
    Agent,
    /// node.exe ...\agent\src\ptyhost.js: holds the terminals, never stopped.
    PtyHost,
    /// An agent that is not the old install's (another checkout, tests): not touched.
    OtherAgent,
    /// Would be stopped by its command line, but runs below a terminals host (in a terminal) or
    /// below this app's engine: never touched.
    InTerminal,
    /// This app's own engine or terminals host (under `runtime_dir`, or `--managed`).
    Ours,
}

impl Role {
    /// Whether a move stops processes in this role.
    pub fn stops(self) -> bool {
        !matches!(
            self,
            Role::PtyHost | Role::OtherAgent | Role::InTerminal | Role::Ours
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Role::MonitorLauncher => "monitor launcher",
            Role::Monitor => "tray monitor",
            Role::AgentLauncher => "agent launcher",
            Role::AgentShell => "agent launcher shell",
            Role::Agent => "agent",
            Role::PtyHost => "terminals host, never stopped",
            Role::OtherAgent => "another agent, not touched",
            Role::InTerminal => "runs in a terminal, not touched",
            Role::Ours => "this app's engine",
        }
    }
}

/// A process of (or near) the old install.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyProcess {
    pub pid: u32,
    pub name: String,
    pub role: Role,
    pub command_line: String,
    /// Its start time (Unix ms): a stop checks it, as Windows reuses pids quickly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<u64>,
}

/// What [`detect`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyReport {
    pub tasks: Vec<LegacyTask>,
    pub shortcuts: Vec<PathBuf>,
    /// The launchers that exist (they are kept, so a revert can use them).
    pub launchers: Vec<PathBuf>,
    pub roots: Vec<LegacyRoot>,
    /// `%LOCALAPPDATA%\Programs\TermPocket` when it holds a release install.
    pub install_dir: Option<PathBuf>,
    /// What a move stops, in order.
    pub stop: Vec<LegacyProcess>,
    /// What a move leaves running (the terminals host, other agents).
    pub keep: Vec<LegacyProcess>,
    /// The pid in `<config>/ptyhost.json`.
    pub ptyhost_pid: Option<u64>,
    /// The agent port from `<config>/config.json`.
    pub port: u16,
    pub port_in_use: bool,
    /// Set when the process list could not be read (a move then changes nothing).
    pub process_error: Option<String>,
}

impl LegacyReport {
    /// Autostart or an install folder is there (even with nothing running).
    pub fn installed(&self) -> bool {
        let autostart = !self.tasks.is_empty() || !self.shortcuts.is_empty();
        autostart || self.install_dir.is_some()
    }

    /// An old agent, monitor or launcher runs.
    pub fn running(&self) -> bool {
        !self.stop.is_empty()
    }

    /// There is something to move.
    pub fn detected(&self) -> bool {
        self.installed() || self.running()
    }

    fn verdict(&self) -> &'static str {
        if self.detected() {
            return "found";
        }
        "not found"
    }
}

/// The engine, as a move drives it (the host's front door, frontdoor.rs `DoorControl`, implements
/// this since M7).
pub trait EngineControl {
    /// Starts the engine (returns once it is spawned).
    fn start(&self) -> Result<(), String>;
    /// Waits until the engine is ready (its `{"t":"ready"}` line), at most `timeout`.
    fn wait_ready(&self, timeout: Duration) -> Result<(), String>;
    /// Stops the engine; terminals keep running.
    fn stop(&self);
}

/// The output of a command that ran to the end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Everything a move does outside its own files: commands, the port check and the clock.
pub trait Runner {
    /// Runs `program` with `args` to the end (no window, no input).
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOutput>;
    /// Whether something accepts connections on 127.0.0.1:`port`.
    fn port_open(&self, port: u16) -> bool;
    fn sleep(&self, duration: Duration);
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> u64;
}

/// The real [`Runner`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOutput> {
        let mut command = Command::new(program);
        command.args(args).stdin(Stdio::null());
        hide_console(&mut command);
        let output = command.output()?;
        Ok(CmdOutput {
            code: output.status.code().unwrap_or(-1),
            stdout: decode(&output.stdout),
            stderr: decode(&output.stderr),
        })
    }

    fn port_open(&self, port: u16) -> bool {
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let timeout = Duration::from_millis(500);
        TcpStream::connect_timeout(&addr, timeout).is_ok()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn now_ms(&self) -> u64 {
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
        let ms = elapsed.unwrap_or_default().as_millis();
        u64::try_from(ms).unwrap_or(u64::MAX)
    }
}

/// The commands run without a console window (the app has none).
#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

/// The user folders the old install lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locations {
    /// `%APPDATA%`: the launchers are in `TermPocket\` (`VSControl\` before the rename).
    pub appdata: PathBuf,
    /// `%LOCALAPPDATA%`: a release install is `Programs\TermPocket`.
    pub local_appdata: PathBuf,
    /// The Startup folder (the fallback autostart shortcuts).
    pub startup: PathBuf,
    /// `%WINDIR%`: schtasks, wscript and powershell are taken from System32.
    pub windir: PathBuf,
}

impl Locations {
    /// This user's folders, from the environment.
    pub fn from_env() -> Locations {
        let home = env_dir("USERPROFILE").unwrap_or_default();
        let roaming = home.join("AppData").join("Roaming");
        let appdata = env_dir("APPDATA").unwrap_or(roaming);
        let local = home.join("AppData").join("Local");
        let local_appdata = env_dir("LOCALAPPDATA").unwrap_or(local);
        let windir = env_dir("WINDIR").or_else(|| env_dir("SystemRoot"));
        let windir = windir.unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let startup = appdata.join(STARTUP);
        Locations {
            appdata,
            local_appdata,
            startup,
            windir,
        }
    }

    fn system32(&self, exe: &str) -> String {
        let path = self.windir.join("System32").join(exe);
        path.to_string_lossy().into_owned()
    }
}

fn env_dir(name: &str) -> Option<PathBuf> {
    let value = std::env::var_os(name)?;
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

/// What a move works with: the app's folders, the old install's folders and the outside world.
pub struct Context<'a> {
    paths: &'a Paths,
    locs: &'a Locations,
    runner: &'a dyn Runner,
}

// ---- the contract API (the real system) -------------------------------------------------------

/// What of the old install is on this PC (nothing on macOS).
pub fn detect(paths: &Paths) -> LegacyReport {
    if !cfg!(windows) {
        return LegacyReport::default();
    }
    on_this_pc(paths, detect_in)
}

/// `migrate --dry-run`: writes `<logs>/migrate-report.txt` (what a move would do) and returns its
/// path. Changes nothing else.
pub fn dry_run(paths: &Paths) -> io::Result<PathBuf> {
    if !cfg!(windows) {
        return write_report(paths, NOTHING_HERE_REPORT);
    }
    on_this_pc(paths, dry_run_in)
}

/// Moves the old install into the app (see the module docs). `Ok` and `Err` carry a sentence for
/// the user. On `Err` the old agent runs again (or was never stopped).
pub fn run(paths: &Paths, engine: &dyn EngineControl) -> Result<String, String> {
    if !cfg!(windows) {
        return Err(NOTHING_HERE.to_string());
    }
    let _gate = try_gate()?;
    on_this_pc(paths, |cx| run_in(cx, engine))
}

/// "Revert to previous agent": re-enables and starts the old tasks; the state becomes `declined`,
/// so the app does not move it again by itself.
///
/// The caller stops the engine first (it holds the old agent's port) and turns off the app's own
/// autostart.
pub fn revert(paths: &Paths) -> Result<String, String> {
    if !cfg!(windows) {
        return Err(NOTHING_HERE.to_string());
    }
    let _gate = try_gate()?;
    on_this_pc(paths, revert_in)
}

/// The move's state (macOS: always `none`).
pub fn state(paths: &Paths) -> MigrationState {
    if !cfg!(windows) {
        return MigrationState::default();
    }
    state_of(&load_record(paths))
}

/// "Not now": the old agent keeps running and the app does not move it by itself.
pub fn decline(paths: &Paths) {
    if cfg!(windows) {
        let _gate = gate();
        on_this_pc(paths, decline_in);
    }
}

/// On each host start: rolls back an interrupted move; after the revert window, deletes what the
/// old install left behind (see the module docs).
pub fn deferred_cleanup(paths: &Paths) {
    if cfg!(windows) {
        let _gate = gate();
        on_this_pc(paths, deferred_cleanup_in);
    }
}

/// One move, revert, decline or cleanup at a time in this process (a double click on "Move", the
/// tray's revert during a move). Across processes: single-instance, and [`MOVE_RUNNING`].
static GATE: Mutex<()> = Mutex::new(());

fn gate() -> MutexGuard<'static, ()> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a move, revert or cleanup runs right now in this process.
pub fn busy() -> bool {
    matches!(GATE.try_lock(), Err(TryLockError::WouldBlock))
}

/// The gate, or [`BUSY`] when a move or revert runs right now.
fn try_gate() -> Result<MutexGuard<'static, ()>, String> {
    match GATE.try_lock() {
        Ok(guard) => Ok(guard),
        Err(TryLockError::Poisoned(e)) => Ok(e.into_inner()),
        Err(TryLockError::WouldBlock) => Err(BUSY.to_string()),
    }
}

/// Runs `f` against this user's real folders and commands.
fn on_this_pc<T>(paths: &Paths, f: impl FnOnce(&Context<'_>) -> T) -> T {
    let locs = Locations::from_env();
    f(&Context::new(paths, &locs, &SystemRunner))
}

// ---- the same with a given context (tests) ----------------------------------------------------

impl<'a> Context<'a> {
    pub fn new(paths: &'a Paths, locs: &'a Locations, runner: &'a dyn Runner) -> Context<'a> {
        Context {
            paths,
            locs,
            runner,
        }
    }
}

/// [`detect`] in a given context.
pub fn detect_in(cx: &Context<'_>) -> LegacyReport {
    let mut tasks = Vec::new();
    let mut shortcuts = Vec::new();
    let mut launchers = Vec::new();
    let mut known = Vec::new();
    let mut roots = Roots::default();
    for entry in &ENTRIES {
        let launcher = entry.launcher_in(cx.locs);
        known.push((path_key(&launcher), entry.role));
        if launcher.is_file() {
            roots.add_launcher(&launcher);
            launchers.push(launcher);
        }
        if let Some(task) = cx.query_task(entry.task) {
            let started = first_arg(&task.arguments);
            if started.to_ascii_lowercase().ends_with(".vbs") {
                known.push((norm_dir(&started), entry.role));
                roots.add_launcher(Path::new(&started));
            }
            roots.add(&task.working_directory);
            tasks.push(task);
        }
        let shortcut = cx.locs.startup.join(entry.shortcut);
        if shortcut.is_file() {
            shortcuts.push(shortcut);
        }
    }
    let install = cx.locs.local_appdata.join("Programs").join("TermPocket");
    let install_dir = if is_release_install(&install) {
        roots.add(&install.to_string_lossy());
        Some(install)
    } else {
        None
    };
    let matcher = Matcher::new(cx, known, &roots.0);
    let (stop, keep, process_error) = match cx.processes() {
        Ok(procs) => {
            let (stop, keep) = classify(&procs, &matcher);
            (stop, keep, None)
        }
        Err(e) => (Vec::new(), Vec::new(), Some(e)),
    };
    for p in &stop {
        roots.add_process(p);
    }
    let host_info = read_json(&cx.paths.config_dir.join("ptyhost.json"));
    let ptyhost_pid = host_info.and_then(|info| json_u64(&info, "pid"));
    let port = config_port(&cx.paths.config_file());
    LegacyReport {
        tasks,
        shortcuts,
        launchers,
        roots: roots.described(),
        install_dir,
        stop,
        keep,
        ptyhost_pid,
        port,
        port_in_use: cx.runner.port_open(port),
        process_error,
    }
}

/// [`dry_run`] in a given context.
pub fn dry_run_in(cx: &Context<'_>) -> io::Result<PathBuf> {
    let report = detect_in(cx);
    let record = load_record(cx.paths);
    let text = render_report(cx, &report, &record);
    write_report(cx.paths, &text)
}

/// [`run`] in a given context.
pub fn run_in(cx: &Context<'_>, engine: &dyn EngineControl) -> Result<String, String> {
    let prior = load_record(cx.paths);
    if prior.state == Phase::Done {
        return Ok(ALREADY_MOVED.to_string());
    }
    let report = detect_in(cx);
    if let Some(error) = &report.process_error {
        let detail = format!("Nothing was changed: {error}");
        cx.log(&detail);
        return Err(detail);
    }
    if !report.detected() {
        return Err(NOT_FOUND.to_string());
    }
    // Same settings folder, same pairing token and the same terminals host pipe (it is derived
    // from the user and this folder): without it the engine would start from scratch.
    if !cx.paths.config_file().is_file() {
        cx.log(NO_CONFIG);
        return Err(NO_CONFIG.to_string());
    }
    if in_process_terminals(&cx.paths.config_file()) {
        cx.log(IN_PROCESS);
        return Err(IN_PROCESS.to_string());
    }
    cx.log("move: start");
    let mut record = new_record(cx, &report, &prior);
    if let Err(e) = save_record(cx.paths, &record) {
        return Err(format!("Nothing was changed: {STATE_FILE}: {e}"));
    }
    if let Err(reason) = stop_legacy(cx, &report, &mut record) {
        return Err(roll_back(cx, &mut record, None, &reason));
    }
    if let Err(reason) = start_engine(cx, engine) {
        return Err(roll_back(cx, &mut record, Some(engine), &reason));
    }
    let now = cx.now();
    record.state = Phase::Done;
    record.detail = Some(MOVED.to_string());
    record.finished_at = Some(now);
    record.revert_until = Some(now.saturating_add(REVERT_WINDOW_MS));
    save_or_log(cx, &record);
    cx.log("move: done");
    Ok(MOVED.to_string())
}

/// [`revert`] in a given context.
pub fn revert_in(cx: &Context<'_>) -> Result<String, String> {
    let mut record = load_record(cx.paths);
    if !matches!(record.state, Phase::Done | Phase::Pending) {
        return Err(NOTHING_TO_REVERT.to_string());
    }
    if record.cleaned_at.is_some() {
        return Err(ALREADY_REMOVED.to_string());
    }
    let started = record.started_at.unwrap_or(0);
    let recent = cx.now().saturating_sub(started) < INTERRUPTED_MS;
    if record.state == Phase::Pending && recent {
        return Err(MOVE_RUNNING.to_string());
    }
    cx.log("revert: start");
    if !wait_port_free(cx, record.port) {
        cx.log("revert: the port is still in use");
    }
    let problems = restore_legacy(cx, &record).join("; ");
    let detail = if problems.is_empty() {
        REVERTED.to_string()
    } else {
        format!("{REVERTED} Problems: {problems}")
    };
    record.state = Phase::Declined;
    record.detail = Some(detail.clone());
    record.finished_at = Some(cx.now());
    record.revert_until = None;
    save_or_log(cx, &record);
    cx.log(&format!("revert: {detail}"));
    if !problems.is_empty() {
        return Err(detail);
    }
    Ok(detail)
}

/// [`decline`] in a given context.
pub fn decline_in(cx: &Context<'_>) {
    let mut record = load_record(cx.paths);
    if record.state == Phase::Done {
        cx.log("decline: ignored, the move is done (revert instead)");
        return;
    }
    record.state = Phase::Declined;
    record.detail = Some(DECLINED.to_string());
    cx.log("declined: the previous agent keeps running");
    save_or_log(cx, &record);
}

/// [`deferred_cleanup`] in a given context.
pub fn deferred_cleanup_in(cx: &Context<'_>) {
    let mut record = load_record(cx.paths);
    match record.state {
        Phase::Pending => recover_interrupted(cx, &mut record),
        Phase::Done => clean_up(cx, &mut record),
        _ => {}
    }
}

// ---- the move ---------------------------------------------------------------------------------

/// The record of a starting move. After an interrupted run (still `pending`), or a rollback or
/// revert that could not restore everything, a task may be disabled by us: the earlier record
/// has its original state, so a task counts as enabled if either says so. Shortcuts an earlier
/// run set aside and that are not back yet are carried over, so a rollback restores them too.
fn new_record(cx: &Context<'_>, report: &LegacyReport, prior: &MigrationRecord) -> MigrationRecord {
    let mut tasks = Vec::new();
    for found in &report.tasks {
        let mut task = TaskRecord::of(found);
        let before = prior.tasks.iter().find(|t| t.name == task.name);
        task.enabled |= before.is_some_and(|t| t.enabled);
        tasks.push(task);
    }
    let away = |s: &&ShortcutRecord| s.backup.is_file() && !s.original.exists();
    let shortcuts = prior.shortcuts.iter().filter(away).cloned().collect();
    MigrationRecord {
        state: Phase::Pending,
        detail: None,
        tasks,
        shortcuts,
        roots: report.roots.iter().map(|r| r.path.clone()).collect(),
        install_dir: report.install_dir.clone(),
        port: report.port,
        started_at: Some(cx.now()),
        finished_at: None,
        revert_until: None,
        cleaned_at: None,
    }
}

/// Disables the old autostart and stops the old agent and monitor. The terminals host stays.
fn stop_legacy(
    cx: &Context<'_>,
    report: &LegacyReport,
    record: &mut MigrationRecord,
) -> Result<(), String> {
    for task in &report.tasks {
        if task.enabled {
            cx.set_task(&task.name, false)?;
        }
    }
    for shortcut in &report.shortcuts {
        let saved = cx.set_aside(shortcut)?;
        record.shortcuts.push(saved);
        save_or_log(cx, record);
    }
    if report.stop.iter().any(|p| p.role == Role::Monitor) {
        // Lets the monitor remove its tray icon; whatever still runs is stopped below.
        let _ = cx.powershell(PS_MONITOR_EXIT);
        cx.runner.sleep(Duration::from_millis(1500));
    }
    stop_processes(cx, &report.stop);
    cx.runner.sleep(Duration::from_millis(500));
    // Once more, for anything that was starting meanwhile.
    let again = detect_in(cx);
    if !again.stop.is_empty() {
        stop_processes(cx, &again.stop);
        cx.runner.sleep(Duration::from_millis(1000));
        let left = detect_in(cx);
        if let Some(p) = left.stop.iter().find(|p| p.role == Role::Agent) {
            return Err(format!("The old agent (pid {}) did not stop.", p.pid));
        }
    }
    let port = record.port;
    if !wait_port_free(cx, port) {
        let in_terminal = report.keep.iter().find(|p| p.role == Role::InTerminal);
        let hint = match in_terminal {
            Some(p) => format!(" pid {} runs in a terminal and was left alone.", p.pid),
            None => String::new(),
        };
        return Err(format!("Port {port} is still in use.{hint}"));
    }
    Ok(())
}

/// Stops each process (never its children), only while its pid is still that process.
fn stop_processes(cx: &Context<'_>, list: &[LegacyProcess]) {
    if list.is_empty() {
        return;
    }
    for p in list {
        cx.log(&format!("stopping {}", describe(p)));
    }
    let mut script = PS_STOP.to_string();
    for p in list {
        let name = ps_quote(&p.name);
        let created = p.created_ms.and_then(|ms| i64::try_from(ms).ok());
        let created = created.unwrap_or(-1);
        script.push_str(&format!("Stop-Verified {} {name} {created}\n", p.pid));
    }
    match cx.powershell(&script) {
        Ok(out) => {
            for line in out.stdout.lines().filter(|l| !l.trim().is_empty()) {
                cx.log(line.trim());
            }
        }
        Err(e) => cx.log(&format!("could not stop the processes: {e}")),
    }
}

fn start_engine(cx: &Context<'_>, engine: &dyn EngineControl) -> Result<(), String> {
    cx.log("starting the engine");
    if let Err(e) = engine.start() {
        return Err(format!("The engine did not start: {e}"));
    }
    if let Err(e) = engine.wait_ready(READY_TIMEOUT) {
        return Err(format!("The engine did not get ready: {e}"));
    }
    cx.log("the engine is ready");
    Ok(())
}

/// Undoes a failed move: stops the engine, gives the old install its autostart back and starts
/// it. Returns the sentence for the user.
fn roll_back(
    cx: &Context<'_>,
    record: &mut MigrationRecord,
    engine: Option<&dyn EngineControl>,
    reason: &str,
) -> String {
    cx.log(&format!("move failed: {reason}"));
    if let Some(engine) = engine {
        engine.stop();
        wait_port_free(cx, record.port);
    }
    let problems = restore_legacy(cx, record).join("; ");
    let detail = if problems.is_empty() {
        format!("{reason} The previous TermPocket agent runs again.")
    } else {
        format!("{reason} Restoring the previous agent: {problems}")
    };
    record.state = Phase::Failed;
    record.detail = Some(detail.clone());
    record.finished_at = Some(cx.now());
    save_or_log(cx, record);
    detail
}

/// Re-enables the old tasks that were enabled, puts the shortcuts back and starts the old install.
fn restore_legacy(cx: &Context<'_>, record: &MigrationRecord) -> Vec<String> {
    let mut problems = Vec::new();
    for task in record.tasks.iter().filter(|t| t.enabled) {
        if let Err(e) = cx.set_task(&task.name, true) {
            problems.push(e);
        }
    }
    for shortcut in &record.shortcuts {
        if let Err(e) = restore_shortcut(shortcut) {
            problems.push(e);
        }
    }
    for entry in &ENTRIES {
        if let Err(e) = start_entry(cx, record, entry) {
            problems.push(e);
        }
    }
    problems
}

/// Starts one thing of a restored install: through its task, else through its shortcut's launcher.
fn start_entry(cx: &Context<'_>, record: &MigrationRecord, entry: &Entry) -> Result<(), String> {
    let tasks = &record.tasks;
    let has_task = tasks.iter().any(|t| t.enabled && t.name == entry.task);
    if has_task {
        return cx.run_task(entry.task);
    }
    let saved = &record.shortcuts;
    let has_shortcut = saved.iter().any(|s| s.original.ends_with(entry.shortcut));
    if !has_shortcut {
        return Ok(());
    }
    cx.start_launcher(&entry.launcher_in(cx.locs))
}

fn restore_shortcut(saved: &ShortcutRecord) -> Result<(), String> {
    if saved.original.exists() || !saved.backup.is_file() {
        return Ok(());
    }
    let moved = move_file(&saved.backup, &saved.original);
    let name = saved.original.display();
    moved.map_err(|e| format!("shortcut {name}: {e}"))
}

/// Renames a file, or copies and deletes it across volumes.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    fs::remove_file(from)
}

/// Waits until nothing listens on the port any more (at most [`PORT_FREE_MS`]).
fn wait_port_free(cx: &Context<'_>, port: u16) -> bool {
    let port = if port == 0 { DEFAULT_PORT } else { port };
    let deadline = cx.now().saturating_add(PORT_FREE_MS);
    loop {
        if !cx.runner.port_open(port) {
            return true;
        }
        if cx.now() >= deadline {
            return false;
        }
        cx.runner.sleep(Duration::from_millis(500));
    }
}

/// A move that never finished (the app was killed mid-way): gives the old agent back at once.
///
/// Only the host calls this, at its start, before its engine runs: single-instance means no
/// other host can be in the middle of that move, and the engine of the dead one died with its
/// job object. Waiting would leave the PC without phone access (tasks disabled, agent stopped).
fn recover_interrupted(cx: &Context<'_>, record: &mut MigrationRecord) {
    cx.log("cleanup: interrupted move, restoring the old agent");
    let problems = restore_legacy(cx, record).join("; ");
    let detail = if problems.is_empty() {
        INTERRUPTED.to_string()
    } else {
        format!("{INTERRUPTED} Problems: {problems}")
    };
    record.state = Phase::Failed;
    record.detail = Some(detail);
    record.finished_at = Some(cx.now());
    save_or_log(cx, record);
}

/// After the revert window, once the old terminals host has exited: deletes the old tasks, and
/// `%LOCALAPPDATA%\Programs\TermPocket` when it is the release install. Never a git checkout,
/// the registry, the launchers or the config folder. Retried on the next start when not possible.
fn clean_up(cx: &Context<'_>, record: &mut MigrationRecord) {
    let due = record.revert_until.unwrap_or(u64::MAX);
    if record.cleaned_at.is_some() || cx.now() < due {
        return;
    }
    let report = detect_in(cx);
    if let Some(error) = &report.process_error {
        cx.log(&format!("cleanup: later ({error})"));
        return;
    }
    // Until M5 the old terminals host may run from the old install's node.exe.
    let host = report.keep.iter().find(|p| p.role == Role::PtyHost);
    if let Some(host) = host {
        let pid = host.pid;
        cx.log(&format!("cleanup: waiting for terminals host pid {pid}"));
        return;
    }
    // Someone runs the old install again (e.g. install-autostart.ps1 was run again): leave it.
    if let Some(p) = report.stop.first() {
        cx.log(&format!(
            "cleanup: later, the old install runs ({})",
            describe(p)
        ));
        return;
    }
    // A move leaves the old tasks disabled: an enabled one was registered or enabled again.
    if let Some(task) = report.tasks.iter().find(|t| t.enabled) {
        cx.log(&format!(
            "cleanup: later, \"{}\" is enabled again",
            task.name
        ));
        return;
    }
    for task in &record.tasks {
        let exists = report.tasks.iter().any(|t| t.name == task.name);
        if exists && cx.delete_task(&task.name).is_err() {
            return;
        }
    }
    let install = record.install_dir.clone();
    let removable = install.filter(|dir| removable_install(cx.locs, dir));
    if let Some(dir) = removable {
        if !remove_install(cx, &dir) {
            return;
        }
    }
    let _ = fs::remove_dir_all(cx.paths.data_dir.join(BACKUP_DIR));
    record.cleaned_at = Some(cx.now());
    save_or_log(cx, record);
    cx.log("cleanup: done");
}

/// Deletes the old release install: renamed first (that fails while a file in it is in use, so a
/// busy install is never left half deleted), then deleted. False to try again on a later start.
fn remove_install(cx: &Context<'_>, dir: &Path) -> bool {
    let shown = dir.display();
    let trash = dir.with_file_name(format!("TermPocket.removing-{}", cx.now()));
    if let Err(e) = fs::rename(dir, &trash) {
        cx.log(&format!("cleanup: {shown} is in use, later ({e})"));
        return false;
    }
    match fs::remove_dir_all(&trash) {
        Ok(()) => cx.log(&format!("cleanup: deleted {shown}")),
        Err(e) => cx.log(&format!("cleanup: {} left over: {e}", trash.display())),
    }
    true
}

/// The release install's own folder: exactly `%LOCALAPPDATA%\Programs\TermPocket`, with its files,
/// and never the folder this app runs from.
fn removable_install(locs: &Locations, dir: &Path) -> bool {
    let expected = locs.local_appdata.join("Programs").join("TermPocket");
    let own = path_key(dir) == path_key(&expected) && is_release_install(dir);
    own && !holds_this_app(dir)
}

/// Whether the running executable is inside `dir` (unknown counts as inside).
fn holds_this_app(dir: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return true;
    };
    let inside = format!("{}/", path_key(dir));
    path_key(&exe).starts_with(&inside)
}

/// A folder install.ps1 wrote (marker plus the agent), and not a git checkout.
fn is_release_install(dir: &Path) -> bool {
    let marker = dir.join(INSTALL_MARKER).is_file();
    let agent = dir.join("agent").join("src").join("index.js").is_file();
    marker && agent && !dir.join(".git").exists()
}

fn root_kind(dir: &Path) -> RootKind {
    if dir.join(".git").exists() {
        return RootKind::Checkout;
    }
    if dir.join(INSTALL_MARKER).is_file() || dir.join(BUNDLE_MARKER).is_file() {
        return RootKind::Installed;
    }
    RootKind::Unknown
}

// ---- state file, log, report ------------------------------------------------------------------

fn state_of(record: &MigrationRecord) -> MigrationState {
    let revertible = record.state == Phase::Done && record.cleaned_at.is_none();
    MigrationState {
        state: record.state,
        detail: record.detail.clone(),
        revert_until: record.revert_until.filter(|_| revertible),
    }
}

fn load_record(paths: &Paths) -> MigrationRecord {
    let file = paths.data_dir.join(STATE_FILE);
    let text = fs::read_to_string(file).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// Writes through a temp file and a rename, so a crash never leaves half a file.
fn save_record(paths: &Paths, record: &MigrationRecord) -> io::Result<()> {
    fs::create_dir_all(&paths.data_dir)?;
    let mut text = serde_json::to_string_pretty(record).map_err(io::Error::other)?;
    text.push('\n');
    let tmp = paths.data_dir.join("migration.json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(tmp, paths.data_dir.join(STATE_FILE))
}

fn save_or_log(cx: &Context<'_>, record: &MigrationRecord) {
    if let Err(e) = save_record(cx.paths, record) {
        cx.log(&format!("could not save {STATE_FILE}: {e}"));
    }
}

fn write_report(paths: &Paths, text: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(&paths.logs_dir)?;
    let file = paths.logs_dir.join(REPORT_FILE);
    fs::write(&file, text)?;
    Ok(file)
}

fn render_report(cx: &Context<'_>, report: &LegacyReport, record: &MigrationRecord) -> String {
    let mut out = Vec::new();
    let stamp = utc_stamp(cx.now());
    out.push(format!("TermPocket migrate --dry-run, {stamp}"));
    out.push(DRY_RUN_NOTE.to_string());
    out.push(String::new());
    out.push(format!("Previous install: {}", report.verdict()));
    out.push(format!("Move state: {}", record.state.as_str()));
    let (port, busy) = (report.port, report.port_in_use);
    out.push(format!("Agent port: {port} (in use: {busy})"));
    let host = match report.ptyhost_pid {
        Some(pid) => format!("Terminals host: pid {pid} (kept running)"),
        None => "Terminals host: none recorded".to_string(),
    };
    out.push(host);
    let config = cx.paths.config_file();
    out.push(format!("Settings: {}", config.display()));
    if !config.is_file() {
        out.push(format!("A move would stop here. {NO_CONFIG}"));
    } else if in_process_terminals(&config) {
        out.push(format!("A move would stop here. {IN_PROCESS}"));
    }
    if let Some(error) = &report.process_error {
        out.push(format!("Processes: could not be listed ({error})"));
    }
    section(&mut out, TASKS_TITLE, task_lines(report));
    section(&mut out, SHORTCUTS_TITLE, path_lines(&report.shortcuts));
    section(&mut out, LAUNCHERS_TITLE, path_lines(&report.launchers));
    section(&mut out, ROOTS_TITLE, root_lines(report));
    section(&mut out, STOP_TITLE, process_lines(&report.stop));
    section(&mut out, KEEP_TITLE, process_lines(&report.keep));
    out.push(String::new());
    out.push(PLAN.to_string());
    out.join("\n")
}

fn section(out: &mut Vec<String>, title: &str, lines: Vec<String>) {
    out.push(String::new());
    out.push(title.to_string());
    if lines.is_empty() {
        out.push("  none".to_string());
    }
    out.extend(lines);
}

fn task_lines(report: &LegacyReport) -> Vec<String> {
    let mut lines = Vec::new();
    for task in &report.tasks {
        let (name, cmd, args) = (&task.name, &task.command, &task.arguments);
        lines.push(format!("  {name}: {}", enabled_text(task.enabled)));
        lines.push(format!("    runs {cmd} {args}"));
        lines.push(format!("    in {}", task.working_directory));
    }
    lines
}

fn enabled_text(enabled: bool) -> &'static str {
    if enabled {
        return "enabled";
    }
    "disabled"
}

fn path_lines(paths: &[PathBuf]) -> Vec<String> {
    let mut lines = Vec::new();
    for path in paths {
        lines.push(format!("  {}", path.display()));
    }
    lines
}

fn root_lines(report: &LegacyReport) -> Vec<String> {
    let install = report.install_dir.as_deref().map(path_key);
    let mut lines = Vec::new();
    for root in &report.roots {
        let key = path_key(Path::new(&root.path));
        let note = if install.as_ref() == Some(&key) {
            "release install: deleted after the revert window"
        } else if root.kind == RootKind::Checkout {
            "git checkout: never deleted"
        } else {
            "never deleted"
        };
        lines.push(format!("  {} ({note})", root.path));
    }
    lines
}

fn process_lines(list: &[LegacyProcess]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in list {
        lines.push(format!("  {}", describe(p)));
    }
    lines
}

fn describe(p: &LegacyProcess) -> String {
    let role = p.role.label();
    let (pid, name, cmd) = (p.pid, &p.name, &p.command_line);
    format!("pid {pid} {name} ({role}): {cmd}")
}

/// `2026-12-23 09:41:07Z` for a Unix time in ms.
fn utc_stamp(ms: u64) -> String {
    let secs = ms / 1000;
    let (y, m, d) = civil_from_days(secs / 86_400);
    let rest = secs % 86_400;
    let (hh, mm, ss) = (rest / 3600, rest % 3600 / 60, rest % 60);
    format!("{y:04}-{m:02}-{d:02} {hh:02}:{mm:02}:{ss:02}Z")
}

/// The date of a day count since 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    (y, m, d)
}

// ---- outside commands -------------------------------------------------------------------------

impl Context<'_> {
    fn now(&self) -> u64 {
        self.runner.now_ms()
    }

    /// Appends a line to `<logs>/migrate.log`.
    fn log(&self, text: &str) {
        let line = format!("{} {text}\n", utc_stamp(self.now()));
        let dir = &self.paths.logs_dir;
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        let file = dir.join(LOG_FILE);
        let opened = OpenOptions::new().create(true).append(true).open(file);
        if let Ok(mut file) = opened {
            let _ = file.write_all(line.as_bytes());
        }
    }

    /// Logs a finished command; `Err` unless it exited with 0.
    fn ran(&self, what: &str, out: &CmdOutput) -> Result<(), String> {
        let code = out.code;
        self.log(&format!("{what}: exit {code}"));
        if code == 0 {
            return Ok(());
        }
        let why = first_line(&out.stderr, &out.stdout);
        Err(format!("{what} failed (exit {code}): {why}"))
    }

    fn schtasks(&self, args: &[&str]) -> Result<CmdOutput, String> {
        let exe = self.locs.system32("schtasks.exe");
        let result = self.runner.run(&exe, args);
        result.map_err(|e| format!("schtasks: {e}"))
    }

    /// Runs a PowerShell script, passed encoded so that no quoting rules apply.
    fn powershell(&self, script: &str) -> Result<CmdOutput, String> {
        let path = self.locs.windir.join(POWERSHELL);
        let exe = path.to_string_lossy();
        let encoded = encode_command(script);
        let args = ["-NoProfile", "-EncodedCommand", encoded.as_str()];
        let result = self.runner.run(&exe, &args);
        result.map_err(|e| format!("powershell: {e}"))
    }

    fn processes(&self) -> Result<Vec<Proc>, String> {
        let out = self.powershell(PS_LIST)?;
        if out.code != 0 {
            let why = first_line(&out.stderr, &out.stdout);
            return Err(format!("could not list processes: {why}"));
        }
        parse_processes(&out.stdout)
    }

    /// The task, or None when there is no task by that name.
    fn query_task(&self, name: &str) -> Option<LegacyTask> {
        let out = self.schtasks(&["/Query", "/TN", name, "/XML"]).ok()?;
        if out.code != 0 {
            return None;
        }
        Some(parse_task_xml(name, &out.stdout))
    }

    fn set_task(&self, name: &str, enabled: bool) -> Result<(), String> {
        let flag = if enabled { "/ENABLE" } else { "/DISABLE" };
        let out = self.schtasks(&["/Change", "/TN", name, flag])?;
        let what = format!("schtasks /Change /TN \"{name}\" {flag}");
        self.ran(&what, &out)
    }

    fn run_task(&self, name: &str) -> Result<(), String> {
        let out = self.schtasks(&["/Run", "/TN", name])?;
        let what = format!("schtasks /Run /TN \"{name}\"");
        self.ran(&what, &out)
    }

    fn delete_task(&self, name: &str) -> Result<(), String> {
        let out = self.schtasks(&["/Delete", "/TN", name, "/F"])?;
        let what = format!("schtasks /Delete /TN \"{name}\" /F");
        self.ran(&what, &out)
    }

    /// Moves a Startup shortcut to `<data>/migration-backup`.
    fn set_aside(&self, shortcut: &Path) -> Result<ShortcutRecord, String> {
        let name = shortcut.file_name().unwrap_or_default();
        let backup = self.paths.data_dir.join(BACKUP_DIR).join(name);
        if let Err(e) = move_file(shortcut, &backup) {
            return Err(format!("shortcut {}: {e}", shortcut.display()));
        }
        let line = format!("set aside {}", shortcut.display());
        self.log(&line);
        Ok(ShortcutRecord {
            original: shortcut.to_path_buf(),
            backup,
        })
    }

    /// Starts a VBScript launcher detached, as its Startup shortcut does at logon.
    fn start_launcher(&self, launcher: &Path) -> Result<(), String> {
        if !launcher.is_file() {
            return Err(format!("{} is missing", launcher.display()));
        }
        let exe = ps_quote(&self.locs.system32("wscript.exe"));
        let arg = ps_quote(&format!("\"{}\"", launcher.display()));
        let script = format!("Start-Process -FilePath {exe} -ArgumentList {arg}");
        let out = self.powershell(&script)?;
        let what = format!("start {}", launcher.display());
        self.ran(&what, &out)
    }
}

/// A PowerShell single-quoted string.
fn ps_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// The first line of `a`, or of `b` when `a` is blank.
fn first_line(a: &str, b: &str) -> String {
    let text = if a.trim().is_empty() { b } else { a };
    text.trim().lines().next().unwrap_or("").to_string()
}

/// Text from command output or a file: UTF-16 LE (BOM, or a NUL second byte) or UTF-8.
fn decode(bytes: &[u8]) -> String {
    let utf16 = bytes.starts_with(&[0xFF, 0xFE]) || (bytes.len() >= 2 && bytes[1] == 0);
    if utf16 {
        let body = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes);
        let (pairs, _) = body.as_chunks::<2>();
        let units: Vec<u16> = pairs.iter().map(|c| u16::from_le_bytes(*c)).collect();
        return String::from_utf16_lossy(&units);
    }
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(body).into_owned()
}

fn read_text_any(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(decode(&bytes))
}

fn read_json(path: &Path) -> Option<Value> {
    let text = read_text_any(path)?;
    serde_json::from_str(text.trim()).ok()
}

fn json_u64(item: &Value, key: &str) -> Option<u64> {
    item.get(key).and_then(Value::as_u64)
}

fn json_text(item: &Value, key: &str) -> String {
    let text = item.get(key).and_then(Value::as_str);
    text.unwrap_or_default().to_string()
}

/// The agent's port from config.json (a number or a numeric string), else 8765.
fn config_port(file: &Path) -> u16 {
    let config = read_json(file).unwrap_or(Value::Null);
    let port = match config.get("port") {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    };
    let port = port.and_then(|p| u16::try_from(p).ok());
    port.filter(|p| *p != 0).unwrap_or(DEFAULT_PORT)
}

/// config.json says `"ptyHost": false` (agent/src/index.js: terminals inside the agent).
fn in_process_terminals(file: &Path) -> bool {
    let config = read_json(file).unwrap_or(Value::Null);
    config.get("ptyHost") == Some(&Value::Bool(false))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(chunk[0]) << 16) | (u32::from(second) << 8) | u32::from(third);
        for i in 0..4 {
            if i <= chunk.len() {
                let index = (n >> (18 - 6 * i)) & 63;
                out.push(char::from(BASE64[index as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A script for `powershell -EncodedCommand`: UTF-16 LE, base64.
fn encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64(&bytes)
}

// ---- parsing ----------------------------------------------------------------------------------

/// A task from `schtasks /Query /TN <name> /XML`.
fn parse_task_xml(name: &str, xml: &str) -> LegacyTask {
    let settings = element(xml, "Settings").unwrap_or("");
    // Settings/Enabled is only written when the task is disabled (the triggers have their own).
    let flag = element(settings, "Enabled").map(str::trim);
    let disabled = flag.is_some_and(|f| f.eq_ignore_ascii_case("false"));
    let exec = element(xml, "Exec").unwrap_or("");
    LegacyTask {
        name: name.to_string(),
        enabled: !disabled,
        command: text_of(exec, "Command"),
        arguments: text_of(exec, "Arguments"),
        working_directory: text_of(exec, "WorkingDirectory"),
    }
}

/// The text inside the first `<tag>...</tag>` (no attributes).
fn element<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let len = xml[start..].find(&close)?;
    Some(&xml[start..start + len])
}

const XML_ENTITIES: [(&str, &str); 5] = [
    ("&quot;", "\""),
    ("&apos;", "'"),
    ("&lt;", "<"),
    ("&gt;", ">"),
    ("&amp;", "&"),
];

fn text_of(xml: &str, tag: &str) -> String {
    let mut text = element(xml, tag).unwrap_or("").trim().to_string();
    for (entity, plain) in XML_ENTITIES {
        text = text.replace(entity, plain);
    }
    text
}

/// The first argument (`"C:\x\termpocket-agent.vbs" more` -> `C:\x\termpocket-agent.vbs`).
fn first_arg(args: &str) -> String {
    let args = args.trim();
    if let Some(rest) = args.strip_prefix('"') {
        return rest.split('"').next().unwrap_or("").to_string();
    }
    args.split(' ').next().unwrap_or("").to_string()
}

/// The string assigned to `name` in a launcher (`workDir = "D:\code\TermPocket"`).
fn vbs_string(text: &str, name: &str) -> Option<String> {
    for line in text.lines() {
        let (left, right) = match line.split_once('=') {
            Some(parts) => parts,
            None => continue,
        };
        if !left.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        let right = right.trim();
        if let Some(inner) = right.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
            return Some(inner.replace("\"\"", "\""));
        }
    }
    None
}

/// `path` without `tail` (compared as in [`norm`]), e.g. the root of `<root>\agent\src\index.js`.
fn strip_tail(path: &str, tail: &str) -> Option<String> {
    let lower = norm(path);
    let cut = lower.strip_suffix(tail)?.len();
    Some(path[..cut].to_string())
}

/// The folder in a command line that runs `<root><tail>`, when that is an absolute path.
fn root_in_command(cmd: &str, tail: &str) -> Option<String> {
    let at = norm(cmd).find(tail)?;
    let head = &cmd[..at];
    let quoted = head.matches('"').count() % 2 == 1;
    let start = if quoted {
        head.rfind('"')
    } else {
        head.rfind(' ')
    };
    let root = &head[start.map_or(0, |i| i + 1)..];
    let absolute = root.contains(':') || root.starts_with(['/', '\\']);
    absolute.then(|| root.to_string())
}

/// Lowercase ASCII and forward slashes; the same byte length as `text`, so indexes carry over.
fn norm(text: &str) -> String {
    text.to_ascii_lowercase().replace('\\', "/")
}

/// A folder or file path as [`norm`] gives it, without a trailing slash.
fn norm_dir(path: &str) -> String {
    norm(path).trim_end_matches('/').to_string()
}

fn path_key(path: &Path) -> String {
    norm_dir(&path.to_string_lossy())
}

/// A process from the process list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Proc {
    pid: u32,
    parent_pid: u32,
    name: String,
    command_line: String,
    created_ms: Option<u64>,
}

/// The processes in [`PS_LIST`]'s JSON (an array, or a single object).
fn parse_processes(json: &str) -> Result<Vec<Proc>, String> {
    let text = json.trim_start_matches('\u{feff}').trim();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let parsed = serde_json::from_str::<Value>(text);
    let value = parsed.map_err(|e| format!("process list: {e}"))?;
    let items = match value {
        Value::Array(items) => items,
        other @ Value::Object(_) => vec![other],
        _ => return Err("process list: not a JSON array".to_string()),
    };
    Ok(items.iter().filter_map(parse_process).collect())
}

fn parse_process(item: &Value) -> Option<Proc> {
    let pid = u32::try_from(json_u64(item, "ProcessId")?).ok()?;
    let parent = json_u64(item, "ParentProcessId").unwrap_or(0);
    Some(Proc {
        pid,
        parent_pid: u32::try_from(parent).unwrap_or(0),
        name: json_text(item, "Name"),
        command_line: json_text(item, "CommandLine"),
        created_ms: json_u64(item, "CreationMs"),
    })
}

// ---- which processes are the old install's ----------------------------------------------------

/// What identifies the old install's processes (all as [`norm`] gives them).
struct Matcher {
    /// Launcher paths (`...\termpocket-agent.vbs`) and the role of a script host running them.
    launchers: Vec<(String, Role)>,
    /// `<root>/agent/src/index.js` of each install folder.
    entries: Vec<String>,
    /// The launchers' agent.log files (the launcher's cmd.exe appends to one).
    logs: Vec<String>,
    /// This app's runtime folder: whatever runs from there is ours.
    ours: String,
}

impl Matcher {
    fn new(cx: &Context<'_>, launchers: Vec<(String, Role)>, roots: &[String]) -> Matcher {
        let mut logs = Vec::new();
        for folder in ["TermPocket", "VSControl"] {
            let log = cx.locs.appdata.join(folder).join("agent.log");
            logs.push(path_key(&log));
        }
        logs.push(path_key(&cx.paths.config_dir.join("agent.log")));
        let mut entries = Vec::new();
        for root in roots {
            entries.push(format!("{}{ENTRY_TAIL}", norm_dir(root)));
        }
        Matcher {
            launchers,
            entries,
            logs,
            ours: path_key(&cx.paths.runtime_dir),
        }
    }
}

/// Sorts processes into the ones a move stops (in stop order) and the ones it leaves running.
///
/// Stopped: the launchers (wscript.exe, else they restart what they run), the launcher's cmd.exe,
/// the old agent (node.exe `agent\src\index.js` from a known install folder, from a launcher, or
/// started as `node agent\src\index.js` by start-agent.cmd) and the tray monitor. Never the
/// terminals host (`ptyhost.js`), nor anything running below it or below this app's engine (see
/// [`sheltered`]), nor anything of this app, nor unrelated node processes.
fn classify(procs: &[Proc], m: &Matcher) -> (Vec<LegacyProcess>, Vec<LegacyProcess>) {
    let mut roles: Vec<Option<Role>> = procs.iter().map(|p| own_role(p, m)).collect();
    // A launcher runs cmd.exe, which runs node.exe: two steps down.
    for _ in 0..2 {
        let mut next = Vec::with_capacity(procs.len());
        for (p, role) in procs.iter().zip(&roles) {
            next.push(role.or_else(|| child_role(p, procs, &roles)));
        }
        roles = next;
    }
    let inside = sheltered(procs, &roles);
    let mut stop = Vec::new();
    let mut keep = Vec::new();
    for ((p, role), inside) in procs.iter().zip(roles).zip(inside) {
        let role = match role {
            Some(Role::Ours) => continue,
            Some(role) if inside && role.stops() => Role::InTerminal,
            Some(role) => role,
            None if is_agent(p) => Role::OtherAgent,
            None => continue,
        };
        let item = LegacyProcess {
            pid: p.pid,
            name: p.name.clone(),
            role,
            command_line: p.command_line.clone(),
            created_ms: p.created_ms,
        };
        if role.stops() {
            stop.push(item);
        } else {
            keep.push(item);
        }
    }
    stop.sort_by_key(|p| p.role);
    (stop, keep)
}

/// A process's role from its own command line; None leaves it to its parent.
fn own_role(p: &Proc, m: &Matcher) -> Option<Role> {
    let name = p.name.to_ascii_lowercase();
    let cmd = norm(&p.command_line);
    if cmd.contains(m.ours.as_str()) || cmd.contains("--managed") {
        return Some(Role::Ours);
    }
    if name == "node.exe" && cmd.contains(PTYHOST_SCRIPT) {
        return Some(Role::PtyHost);
    }
    if name == "wscript.exe" || name == "cscript.exe" {
        return launcher_role(&cmd, &m.launchers);
    }
    let agent = cmd.contains(AGENT_ENTRY);
    if name == "cmd.exe" && agent && contains_any(&cmd, &m.logs) {
        return Some(Role::AgentShell);
    }
    if name == "node.exe" && agent && (contains_any(&cmd, &m.entries) || relative_entry(&cmd)) {
        return Some(Role::Agent);
    }
    // The launcher runs `powershell.exe ... -File "<root>\scripts\monitor-tray.ps1"`; a command
    // that only mentions the script (`-Command "Get-Content ...monitor-tray.ps1"`) is not it.
    let powershell = name == "powershell.exe" || name == "pwsh.exe";
    let runs_monitor = cmd.contains("-file") && cmd.contains(MONITOR_SCRIPT);
    if powershell && runs_monitor && !is_monitor_test(&cmd) {
        return Some(Role::Monitor);
    }
    None
}

/// Whether each process runs below a terminals host or below this app's engine (any number of
/// steps down, through any program: a shell, bash.exe, claude.exe, npm). Such a process is never
/// stopped, whatever its command line says: it lives in one of the user's terminals (a test run,
/// an agent started by hand) or belongs to the engine. The old install's launchers and agent are
/// started by the task scheduler or Explorer, never there.
fn sheltered(procs: &[Proc], roles: &[Option<Role>]) -> Vec<bool> {
    let mut by_pid = HashMap::new();
    for (i, p) in procs.iter().enumerate() {
        by_pid.insert(p.pid, i);
    }
    let root = |i: usize| matches!(roles[i], Some(Role::PtyHost | Role::Ours));
    let mut out = Vec::with_capacity(procs.len());
    for p in procs {
        let mut child = p;
        let mut found = false;
        for _ in 0..MAX_DEPTH {
            let Some(&i) = by_pid.get(&child.parent_pid) else {
                break;
            };
            let parent = &procs[i];
            if parent.pid == child.pid || reused_pid(child, parent) {
                break;
            }
            if root(i) {
                found = true;
                break;
            }
            child = parent;
        }
        out.push(found);
    }
    out
}

/// `parent` is not really `child`'s parent: it started later, so it got a reused pid.
fn reused_pid(child: &Proc, parent: &Proc) -> bool {
    match (child.created_ms, parent.created_ms) {
        (Some(child), Some(parent)) => child < parent,
        _ => false,
    }
}

/// The launcher's cmd.exe, and the agent node.exe that it (or the launcher) runs.
fn child_role(p: &Proc, procs: &[Proc], roles: &[Option<Role>]) -> Option<Role> {
    if !norm(&p.command_line).contains(AGENT_ENTRY) {
        return None;
    }
    let name = p.name.to_ascii_lowercase();
    let parent = parent_role(p, procs, roles)?;
    match (name.as_str(), parent) {
        ("cmd.exe", Role::AgentLauncher) => Some(Role::AgentShell),
        ("node.exe", Role::AgentLauncher | Role::AgentShell) => Some(Role::Agent),
        _ => None,
    }
}

/// The parent's role, if `p` really is its child: it started after it (Windows reuses pids).
fn parent_role(p: &Proc, procs: &[Proc], roles: &[Option<Role>]) -> Option<Role> {
    let index = procs.iter().position(|q| q.pid == p.parent_pid)?;
    if reused_pid(p, &procs[index]) {
        return None;
    }
    roles[index]
}

fn launcher_role(cmd: &str, launchers: &[(String, Role)]) -> Option<Role> {
    let found = launchers.iter().find(|l| cmd.contains(l.0.as_str()));
    found.map(|l| l.1)
}

fn contains_any(text: &str, parts: &[String]) -> bool {
    parts.iter().any(|part| text.contains(part.as_str()))
}

fn is_agent(p: &Proc) -> bool {
    let node = p.name.eq_ignore_ascii_case("node.exe");
    node && norm(&p.command_line).contains(AGENT_ENTRY)
}

/// `node agent\src\index.js`, run from the install folder (scripts\start-agent.cmd).
fn relative_entry(cmd: &str) -> bool {
    match cmd.find(AGENT_ENTRY) {
        Some(at) => {
            let head = &cmd[..at];
            let head = head.strip_suffix("./").unwrap_or(head);
            head.is_empty() || head.ends_with(' ') || head.ends_with('"')
        }
        None => false,
    }
}

fn is_monitor_test(cmd: &str) -> bool {
    MONITOR_TEST_FLAGS.iter().any(|flag| cmd.contains(*flag))
}

/// The old install's folders seen so far, without duplicates.
#[derive(Default)]
struct Roots(Vec<String>);

impl Roots {
    fn add(&mut self, path: &str) {
        let path = path.trim().trim_matches('"').trim_end_matches(['\\', '/']);
        if path.is_empty() {
            return;
        }
        let key = norm(path);
        if !self.0.iter().any(|known| norm(known) == key) {
            self.0.push(path.to_string());
        }
    }

    /// The folders a launcher names: `workDir`, and the folder of its `entry` or `script`.
    fn add_launcher(&mut self, file: &Path) {
        let text = match read_text_any(file) {
            Some(text) => text,
            None => return,
        };
        if let Some(dir) = vbs_string(&text, "workDir") {
            self.add(&dir);
        }
        let entry = vbs_string(&text, "entry");
        if let Some(root) = entry.and_then(|e| strip_tail(&e, ENTRY_TAIL)) {
            self.add(&root);
        }
        let script = vbs_string(&text, "script");
        if let Some(root) = script.and_then(|s| strip_tail(&s, MONITOR_TAIL)) {
            self.add(&root);
        }
    }

    fn add_process(&mut self, p: &LegacyProcess) {
        let tail = match p.role {
            Role::Agent => ENTRY_TAIL,
            Role::Monitor => MONITOR_TAIL,
            _ => return,
        };
        if let Some(root) = root_in_command(&p.command_line, tail) {
            self.add(&root);
        }
    }

    fn described(&self) -> Vec<LegacyRoot> {
        let mut roots = Vec::new();
        for path in &self.0 {
            let root = LegacyRoot {
                path: path.clone(),
                kind: root_kind(Path::new(path)),
            };
            roots.push(root);
        }
        roots
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;

    const NOW: u64 = 1_797_431_470_846;
    const DAY: u64 = 24 * 60 * 60 * 1000;

    /// `schtasks /Query /XML` of an enabled task, as Windows writes it (user details changed).
    const REAL_TASK_XML: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Starts the TermPocket agent at logon.</Description>
    <URI>\TermPocket Agent</URI>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-21-1-2-3-1001</UserId>
      <LogonType>InteractiveToken</LogonType>
    </Principal>
  </Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <RestartOnFailure>
      <Count>3</Count>
      <Interval>PT1M</Interval>
    </RestartOnFailure>
    <IdleSettings>
      <StopOnIdleEnd>true</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
  </Settings>
  <Triggers>
    <LogonTrigger>
      <UserId>PC\me</UserId>
    </LogonTrigger>
  </Triggers>
  <Actions Context="Author">
    <Exec>
      <Command>C:\Windows\System32\wscript.exe</Command>
      <Arguments>"C:\Users\me\AppData\Roaming\TermPocket\termpocket-agent.vbs"</Arguments>
      <WorkingDirectory>D:\code\TermPocket</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#;

    /// The fake's task XML: ENABLED, ARGS and DIR are filled in.
    const TASK_XML: &str = r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    ENABLED
  </Settings>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Actions Context="Author">
    <Exec>
      <Command>C:\Windows\System32\wscript.exe</Command>
      <Arguments>ARGS</Arguments>
      <WorkingDirectory>DIR</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#;

    /// Get-CimInstance output on a PC running the old install from a git checkout.
    const REAL_PROCESSES: &str = r#"[
{"ProcessId":2564,"ParentProcessId":2548,"Name":"wscript.exe",
 "CommandLine":"\"C:\\Windows\\System32\\wscript.exe\" \"C:\\Users\\me\\AppData\\Roaming\\TermPocket\\termpocket-monitor.vbs\"",
 "CreationMs":1797431470846},
{"ProcessId":12092,"ParentProcessId":11932,"Name":"node.exe",
 "CommandLine":"\"C:\\Program Files\\nodejs\\node.exe\"  \"D:\\code\\TermPocket\\agent\\src\\index.js\" ",
 "CreationMs":1797431472940},
{"ProcessId":9,"ParentProcessId":0,"Name":"System Idle","CommandLine":null,"CreationMs":null}
]"#;

    // ---- the fake system ----------------------------------------------------------------------

    struct FakeTask {
        enabled: bool,
        args: String,
        dir: String,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "PascalCase")]
    struct CimProcess<'a> {
        process_id: u32,
        parent_process_id: u32,
        name: &'a str,
        command_line: &'a str,
        creation_ms: Option<u64>,
    }

    #[derive(Default)]
    struct Fake {
        now: Cell<u64>,
        tasks: RefCell<BTreeMap<String, FakeTask>>,
        procs: RefCell<Vec<Proc>>,
        /// The pids listening on the agent port.
        port_owners: RefCell<Vec<u32>>,
        calls: RefCell<Vec<String>>,
        list_fails: Cell<bool>,
        /// The monitor exits when signalled and its pid goes to a new terminal shell.
        reuse_monitor_pid: Cell<bool>,
    }

    /// The pids [`Setup::install`] gives the tray monitor and the terminals host.
    const MONITOR_PID: u32 = 11904;
    const PTYHOST_PID: u32 = 13080;

    fn output(code: i32, stdout: &str) -> CmdOutput {
        CmdOutput {
            code,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    impl Runner for Fake {
        fn run(&self, program: &str, args: &[&str]) -> io::Result<CmdOutput> {
            let exe = program.rsplit(['\\', '/']).next().unwrap_or(program);
            let out = match exe {
                "schtasks.exe" => self.schtasks(args),
                "powershell.exe" => self.powershell(args),
                _ => panic!("unexpected program {program}"),
            };
            Ok(out)
        }

        fn port_open(&self, _port: u16) -> bool {
            !self.port_owners.borrow().is_empty()
        }

        fn sleep(&self, duration: Duration) {
            let ms = u64::try_from(duration.as_millis()).unwrap();
            self.now.set(self.now.get() + ms);
        }

        fn now_ms(&self) -> u64 {
            self.now.get()
        }
    }

    impl Fake {
        fn call(&self, line: String) {
            self.calls.borrow_mut().push(line);
        }

        fn schtasks(&self, args: &[&str]) -> CmdOutput {
            let verb = args[0];
            let name = args[2];
            if verb != "/Query" {
                let rest = args[3..].join(" ");
                self.call(format!("schtasks {verb} {name} {rest}"));
            }
            let mut tasks = self.tasks.borrow_mut();
            if verb == "/Delete" {
                let gone = tasks.remove(name).is_some();
                return output(i32::from(!gone), "");
            }
            let task = match tasks.get_mut(name) {
                Some(task) => task,
                None => return output(1, ""),
            };
            match verb {
                "/Query" => output(0, &task_xml(task)),
                "/Change" => {
                    task.enabled = args[3] == "/ENABLE";
                    output(0, "SUCCESS")
                }
                "/Run" => output(0, "SUCCESS"),
                _ => panic!("unexpected schtasks {verb}"),
            }
        }

        /// PS_STOP: ends each listed pid that is still the same process (name, start time).
        fn stop(&self, lines: &str) -> CmdOutput {
            let mut out = String::new();
            for line in lines.lines() {
                let Some(rest) = line.strip_prefix("Stop-Verified ") else {
                    continue;
                };
                let parts: Vec<&str> = rest.split(' ').collect();
                let pid: u32 = parts[0].parse().unwrap();
                let name = parts[1].trim_matches('\'');
                let created: i64 = parts[2].parse().unwrap();
                let mut procs = self.procs.borrow_mut();
                let same = procs.iter().position(|p| {
                    let started = p.created_ms.and_then(|ms| i64::try_from(ms).ok());
                    let started = created < 0 || started == Some(created);
                    p.pid == pid && p.name == name && started
                });
                let Some(index) = same else {
                    out.push_str(&format!("skipped {pid}\n"));
                    continue;
                };
                procs.remove(index);
                self.call(format!("kill {pid}"));
                self.port_owners.borrow_mut().retain(|p| *p != pid);
                out.push_str(&format!("stopped {pid}\n"));
            }
            output(0, &out)
        }

        fn powershell(&self, args: &[&str]) -> CmdOutput {
            let script = script_of(args[args.len() - 1]);
            if let Some(lines) = script.strip_prefix(PS_STOP) {
                return self.stop(lines);
            }
            if script == PS_MONITOR_EXIT && self.reuse_monitor_pid.get() {
                // The monitor quits when asked, and a new shell in a terminal gets its pid.
                let mut procs = self.procs.borrow_mut();
                procs.retain(|p| p.pid != MONITOR_PID);
                let name = "powershell.exe";
                let mut shell = cim(MONITOR_PID, PTYHOST_PID, name, name);
                shell.created_ms = Some(NOW);
                procs.push(shell);
            }
            if script != PS_LIST {
                self.call(format!("powershell {script}"));
                return output(0, "");
            }
            if self.list_fails.get() {
                return output(1, "");
            }
            let procs = self.procs.borrow();
            let mut list = Vec::new();
            for p in procs.iter() {
                let item = CimProcess {
                    process_id: p.pid,
                    parent_process_id: p.parent_pid,
                    name: &p.name,
                    command_line: &p.command_line,
                    creation_ms: p.created_ms,
                };
                list.push(item);
            }
            output(0, &serde_json::to_string(&list).unwrap())
        }

        fn add_task(&self, name: &str, launcher: &Path, dir: &Path) {
            let task = FakeTask {
                enabled: true,
                args: format!("\"{}\"", launcher.display()),
                dir: dir.display().to_string(),
            };
            self.tasks.borrow_mut().insert(name.to_string(), task);
        }

        /// A running process; pids grow with the start time, like a parent and its child.
        fn add_proc(&self, pid: u32, parent_pid: u32, name: &str, command_line: &str) {
            let item = cim(pid, parent_pid, name, command_line);
            self.procs.borrow_mut().push(item);
        }

        fn task_enabled(&self, name: &str) -> Option<bool> {
            self.tasks.borrow().get(name).map(|t| t.enabled)
        }

        fn alive(&self, pid: u32) -> bool {
            self.procs.borrow().iter().any(|p| p.pid == pid)
        }

        fn calls_like(&self, prefix: &str) -> Vec<String> {
            let calls = self.calls.borrow();
            let found = calls.iter().filter(|c| c.starts_with(prefix));
            found.cloned().collect()
        }
    }

    fn task_xml(task: &FakeTask) -> String {
        let mut enabled = "";
        if !task.enabled {
            enabled = "<Enabled>false</Enabled>";
        }
        let xml = TASK_XML.replace("ENABLED", enabled);
        xml.replace("ARGS", &task.args).replace("DIR", &task.dir)
    }

    /// The script given to the fake powershell.exe (-EncodedCommand).
    fn script_of(encoded: &str) -> String {
        let mut bits = 0u32;
        let mut count = 0;
        let mut bytes = Vec::new();
        for c in encoded.bytes().filter(|c| *c != b'=') {
            let value = BASE64.iter().position(|a| *a == c).unwrap();
            bits = (bits << 6) | u32::try_from(value).unwrap();
            count += 6;
            if count >= 8 {
                count -= 8;
                bytes.push(((bits >> count) & 0xFF) as u8);
            }
        }
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(bytes);
        decode(&utf16)
    }

    struct FakeEngine {
        ready: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl FakeEngine {
        fn new(ready: bool) -> FakeEngine {
            FakeEngine {
                ready,
                calls: RefCell::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            self.calls.borrow().clone()
        }
    }

    impl EngineControl for FakeEngine {
        fn start(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("start");
            Ok(())
        }

        fn wait_ready(&self, timeout: Duration) -> Result<(), String> {
            assert_eq!(timeout, READY_TIMEOUT);
            self.calls.borrow_mut().push("wait");
            if self.ready {
                return Ok(());
            }
            Err("no ready line".to_string())
        }

        fn stop(&self) {
            self.calls.borrow_mut().push("stop");
        }
    }

    /// A PC with the old install: a git checkout, or a release install in Programs\TermPocket.
    struct Setup {
        paths: Paths,
        locs: Locations,
        fake: Fake,
        /// The old install's folder.
        root: PathBuf,
    }

    impl Setup {
        fn cx(&self) -> Context<'_> {
            Context::new(&self.paths, &self.locs, &self.fake)
        }

        fn record(&self) -> MigrationRecord {
            load_record(&self.paths)
        }

        fn agent_vbs(&self) -> PathBuf {
            ENTRIES[0].launcher_in(&self.locs)
        }

        fn shortcut(&self) -> PathBuf {
            self.locs.startup.join("TermPocket Agent.lnk")
        }
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    /// UTF-16 LE with a BOM, as install-autostart.ps1 writes the launchers.
    fn utf16(text: &str) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        bytes
    }

    fn setup(release: bool) -> Setup {
        let id = uuid::Uuid::new_v4().simple();
        let base = std::env::temp_dir().join(format!("tp-migrate-{id}"));
        let locs = Locations {
            appdata: base.join("Roaming"),
            local_appdata: base.join("Local"),
            startup: base.join("Startup"),
            windir: base.join("Windows"),
        };
        let paths = Paths::under(&base.join("app"));
        let root = if release {
            locs.local_appdata.join("Programs").join("TermPocket")
        } else {
            base.join("code").join("TermPocket")
        };
        write(&root.join("agent").join("src").join("index.js"), b"");
        if release {
            write(&root.join(INSTALL_MARKER), b"{}");
        } else {
            fs::create_dir_all(root.join(".git")).unwrap();
        }
        let fake = Fake::default();
        fake.now.set(NOW);
        let s = Setup {
            paths,
            locs,
            fake,
            root,
        };
        s.install();
        s
    }

    impl Setup {
        /// Launchers, tasks and the running chain, as install-autostart.ps1 leaves them.
        fn install(&self) {
            let root = self.root.display().to_string();
            let agent_vbs = self.agent_vbs();
            let monitor_vbs = ENTRIES[1].launcher_in(&self.locs);
            let entry = format!("{root}\\agent\\src\\index.js");
            let monitor = format!("{root}\\scripts\\monitor-tray.ps1");
            let vbs = format!("entry = \"{entry}\"\r\nworkDir = \"{root}\"\r\n");
            write(&agent_vbs, &utf16(&vbs));
            let vbs = format!("script = \"{monitor}\"\r\n");
            write(&monitor_vbs, &utf16(&vbs));
            let f = &self.fake;
            f.add_task("TermPocket Agent", &agent_vbs, &self.root);
            f.add_task("TermPocket Monitor", &monitor_vbs, &self.root);
            let host = format!("{root}\\agent\\src\\ptyhost.js");
            let log = self.locs.appdata.join("TermPocket").join("agent.log");
            let log = log.display();
            let node = "\"C:\\Program Files\\nodejs\\node.exe\"";
            let wscript = r"C:\Windows\System32\wscript.exe";
            let cmd = format!("{wscript} \"{}\"", monitor_vbs.display());
            f.add_proc(2564, 2548, "wscript.exe", &cmd);
            let cmd = format!("{wscript} \"{}\"", agent_vbs.display());
            f.add_proc(2572, 2548, "wscript.exe", &cmd);
            let cmd = format!("powershell.exe -STA -File \"{monitor}\"");
            f.add_proc(11904, 2564, "powershell.exe", &cmd);
            let cmd = format!("cmd.exe /d /c \"{node} \"{entry}\" >> \"{log}\"\"");
            f.add_proc(11932, 2572, "cmd.exe", &cmd);
            let cmd = format!("{node}  \"{entry}\" ");
            f.add_proc(12092, 11932, "node.exe", &cmd);
            let cmd = format!("{node} \"{host}\"");
            f.add_proc(13080, 5160, "node.exe", &cmd);
            f.add_proc(14000, 1, "node.exe", "node D:/mcp/dist/index.js");
            f.port_owners.borrow_mut().push(12092);
            let pid = b"{\"pid\": 13080, \"pipe\": \"x\"}";
            write(&self.paths.config_dir.join("ptyhost.json"), pid);
            let config = b"{\"port\": 8765, \"token\": \"t\"}";
            write(&self.paths.config_file(), config);
        }
    }

    // ---- parsing ------------------------------------------------------------------------------

    #[test]
    fn parses_task_xml() {
        let task = parse_task_xml("TermPocket Agent", REAL_TASK_XML);
        assert!(task.enabled);
        assert_eq!(task.command, r"C:\Windows\System32\wscript.exe");
        let vbs = r"C:\Users\me\AppData\Roaming\TermPocket\termpocket-agent.vbs";
        assert_eq!(task.arguments, format!("\"{vbs}\""));
        assert_eq!(first_arg(&task.arguments), vbs);
        assert_eq!(task.working_directory, r"D:\code\TermPocket");

        // Disabled: Settings/Enabled is false; the trigger's own Enabled does not count.
        let off = FakeTask {
            enabled: false,
            args: "x.vbs".to_string(),
            dir: r"D:\R&amp;D\TermPocket".to_string(),
        };
        let task = parse_task_xml("TermPocket Monitor", &task_xml(&off));
        assert!(!task.enabled);
        assert_eq!(task.working_directory, r"D:\R&D\TermPocket");
        let on = FakeTask {
            enabled: true,
            ..off
        };
        assert!(parse_task_xml("x", &task_xml(&on)).enabled);
        assert_eq!(first_arg(" a.vbs b "), "a.vbs");
    }

    #[test]
    fn parses_process_json() {
        let procs = parse_processes(REAL_PROCESSES).unwrap();
        assert_eq!(procs.len(), 3);
        assert_eq!(procs[1].pid, 12092);
        assert_eq!(procs[1].parent_pid, 11932);
        assert_eq!(procs[1].created_ms, Some(1_797_431_472_940));
        assert!(procs[1].command_line.contains(r"D:\code\TermPocket"));
        assert_eq!(procs[2].command_line, "");
        assert_eq!(procs[2].created_ms, None);

        // One process: older PowerShell writes an object, not an array.
        let one = r#"{"ProcessId":7,"Name":"node.exe","CommandLine":"node"}"#;
        assert_eq!(parse_processes(one).unwrap()[0].pid, 7);
        assert!(parse_processes("").unwrap().is_empty());
        assert!(parse_processes("\u{feff}[]\r\n").unwrap().is_empty());
        assert!(parse_processes("Get-CimInstance: denied").is_err());
        assert!(parse_processes("42").is_err());
    }

    fn cim(pid: u32, parent_pid: u32, name: &str, command_line: &str) -> Proc {
        Proc {
            pid,
            parent_pid,
            name: name.to_string(),
            command_line: command_line.to_string(),
            created_ms: Some(u64::from(pid)),
        }
    }

    #[test]
    fn classifies_processes() {
        let roaming = "c:/users/me/appdata/roaming/termpocket";
        let agent = format!("{roaming}/termpocket-agent.vbs");
        let monitor = format!("{roaming}/termpocket-monitor.vbs");
        let m = Matcher {
            launchers: vec![
                (agent, Role::AgentLauncher),
                (monitor, Role::MonitorLauncher),
            ],
            entries: vec![format!("d:/code/termpocket{ENTRY_TAIL}")],
            logs: vec![format!("{roaming}/agent.log")],
            ours: "c:/tp/data/runtime".to_string(),
        };
        let vbs = r"C:\Users\me\AppData\Roaming\TermPocket";
        let agent_host = format!(r#"wscript.exe "{vbs}\termpocket-agent.vbs""#);
        let monitor_host = format!(r#"wscript.exe "{vbs}\termpocket-monitor.vbs""#);
        let entry = r"D:\code\TermPocket\agent\src\index.js";
        let shell = format!(r#"cmd.exe /c ""node.exe" "{entry}" >> "x\agent.log""#);
        let node = format!(r#"node.exe "{entry}""#);
        let engine = r"C:\tp\data\runtime\engine-0.2.0\node.exe agent\src\index.js";
        let managed = r"node.exe C:\x\agent\src\index.js --managed";
        let host = r"node.exe D:\code\TermPocket\agent\src\ptyhost.js";
        let monitor = r"powershell -File D:\x\scripts\monitor-tray.ps1";
        let test_mode = r"powershell -File monitor-tray.ps1 -Once -Json";
        let other = r#"node "E:\scratch\TermPocket\agent\src\index.js""#;
        let mention = r"powershell -Command cat scripts\monitor-tray.ps1";
        let procs = vec![
            cim(30, 1, "node.exe", engine),
            cim(31, 1, "node.exe", managed),
            cim(10, 1, "wscript.exe", &agent_host),
            cim(11, 10, "cmd.exe", &shell),
            cim(12, 11, "node.exe", &node),
            cim(13, 5, "node.exe", host),
            cim(20, 1, "WScript.exe", &monitor_host),
            cim(21, 20, "powershell.exe", monitor),
            cim(22, 1, "powershell.exe", test_mode),
            cim(40, 1, "node.exe", r#""node.exe" agent\src\index.js"#),
            cim(41, 1, "node.exe", other),
            cim(42, 1, "node.exe", "node D:/mcp/dist/index.js"),
            cim(43, 1, "cmd.exe", "cmd /c npm test"),
            // In a terminal (below the terminals host 13), through a program with no command
            // line listed, or below the engine 30: never stopped, whatever they run.
            cim(50, 13, "powershell.exe", monitor),
            cim(51, 13, "bash.exe", ""),
            cim(52, 51, "node.exe", &node),
            cim(53, 52, "node.exe", r"node agent\src\index.js"),
            cim(54, 1, "powershell.exe", mention),
            cim(60, 30, "node.exe", &node),
        ];
        let (stop, keep) = classify(&procs, &m);
        let pids: Vec<u32> = stop.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [20, 21, 10, 11, 12, 40]);
        let roles: Vec<Role> = stop.iter().map(|p| p.role).collect();
        let want = [
            Role::MonitorLauncher,
            Role::Monitor,
            Role::AgentLauncher,
            Role::AgentShell,
            Role::Agent,
            Role::Agent,
        ];
        assert_eq!(roles, want);
        let kept: Vec<(u32, Role)> = keep.iter().map(|p| (p.pid, p.role)).collect();
        let want = [
            (13, Role::PtyHost),
            (41, Role::OtherAgent),
            (50, Role::InTerminal),
            (52, Role::InTerminal),
            (53, Role::InTerminal),
            (60, Role::InTerminal),
        ];
        assert_eq!(kept, want);

        // A "child" older than its parent is a reused pid: left alone.
        let mut procs = procs;
        procs[3].created_ms = Some(1);
        let (stop, _) = classify(&procs, &m);
        assert!(stop.iter().all(|p| p.pid != 11));
    }

    #[test]
    fn reads_launchers_and_command_lines() {
        let vbs = "nodeExe = \"C:\\node.exe\"\r\nworkDir = \"D:\\My \"\"Code\"\"\"\r\n";
        let text = decode(&utf16(vbs));
        assert_eq!(vbs_string(&text, "workdir").unwrap(), "D:\\My \"Code\"");
        assert_eq!(vbs_string(&text, "entry"), None);
        let entry = r"D:\Code\TermPocket\agent\src\index.js";
        let root = strip_tail(entry, ENTRY_TAIL);
        assert_eq!(root.as_deref(), Some(r"D:\Code\TermPocket"));
        assert_eq!(strip_tail(entry, MONITOR_TAIL), None);

        let quoted = r#""C:\node.exe"  "D:\My Code\agent\src\index.js" --x"#;
        let root = root_in_command(quoted, ENTRY_TAIL);
        assert_eq!(root.as_deref(), Some(r"D:\My Code"));
        let plain = "node /home/me/tp/agent/src/index.js";
        let root = root_in_command(plain, ENTRY_TAIL);
        assert_eq!(root.as_deref(), Some("/home/me/tp"));
        let relative = r"node agent\src\index.js";
        assert_eq!(root_in_command(relative, ENTRY_TAIL), None);
        assert!(relative_entry(&norm(r"node .\agent\src\index.js")));
        assert!(!relative_entry(&norm(r"node D:\x\agent\src\index.js")));

        assert_eq!(decode(b"\xEF\xBB\xBFok"), "ok");
        assert_eq!(decode(&utf16("h\u{e9}")), "h\u{e9}");
    }

    #[test]
    fn helpers() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
        assert_eq!(encode_command("a"), "YQA=");
        assert_eq!(script_of(&encode_command(PS_LIST)), PS_LIST);
        assert_eq!(utc_stamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(utc_stamp(NOW), "2026-12-16 14:31:10Z");
        assert_eq!(utc_stamp(951_782_400_000), "2000-02-29 00:00:00Z");
        assert_eq!(ps_quote("it's"), "'it''s'");
        assert_eq!(first_line(" \n", "\nsecond\nthird"), "second");

        let s = setup(false);
        let file = s.paths.config_file();
        assert_eq!(config_port(&file), 8765);
        write(&file, b"{\"port\": \"9000\", \"token\": \"t\"}");
        assert_eq!(config_port(&file), 9000);
        write(&file, b"\xEF\xBB\xBF{\"port\": 9100}");
        assert_eq!(config_port(&file), 9100);
        write(&file, b"{\"port\": 0}");
        assert_eq!(config_port(&file), 8765);
    }

    // ---- detect, dry run ----------------------------------------------------------------------

    #[test]
    fn detects_a_checkout_install() {
        let s = setup(false);
        let report = detect_in(&s.cx());
        assert!(report.installed() && report.running());
        assert!(report.detected());
        let names: Vec<&str> = report.tasks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["TermPocket Agent", "TermPocket Monitor"]);
        assert_eq!(report.roots.len(), 1);
        assert_eq!(report.roots[0].kind, RootKind::Checkout);
        let found = Path::new(&report.roots[0].path);
        assert_eq!(path_key(found), path_key(&s.root));
        assert_eq!(report.install_dir, None);
        let pids: Vec<u32> = report.stop.iter().map(|p| p.pid).collect();
        assert_eq!(pids, [2564, 11904, 2572, 11932, 12092]);
        let kept: Vec<u32> = report.keep.iter().map(|p| p.pid).collect();
        assert_eq!(kept, [13080]);
        assert_eq!(report.ptyhost_pid, Some(13080));
        assert_eq!((report.port, report.port_in_use), (8765, true));
        assert_eq!(report.launchers.len(), 2);
        assert_eq!(report.process_error, None);
    }

    #[test]
    fn detects_a_release_install_and_nothing_else() {
        let s = setup(true);
        let report = detect_in(&s.cx());
        assert_eq!(report.install_dir.as_deref(), Some(s.root.as_path()));
        assert_eq!(report.roots[0].kind, RootKind::Installed);

        let empty = setup(false);
        empty.fake.tasks.borrow_mut().clear();
        empty.fake.procs.borrow_mut().clear();
        fs::remove_file(empty.agent_vbs()).unwrap();
        let report = detect_in(&empty.cx());
        assert!(!report.detected());
        let engine = FakeEngine::new(true);
        let result = run_in(&empty.cx(), &engine);
        assert_eq!(result, Err(NOT_FOUND.to_string()));
        assert!(engine.calls().is_empty());
    }

    #[test]
    fn dry_run_writes_the_report_and_changes_nothing() {
        let s = setup(false);
        let file = dry_run_in(&s.cx()).unwrap();
        assert_eq!(file, s.paths.logs_dir.join(REPORT_FILE));
        let text = fs::read_to_string(file).unwrap();
        let wanted = ["TermPocket Agent: enabled", "pid 12092", "pid 13080"];
        for part in wanted {
            assert!(text.contains(part), "{part} in {text}");
        }
        assert!(text.contains("git checkout: never deleted"), "{text}");
        assert!(s.fake.calls.borrow().is_empty());
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert!(!s.paths.data_dir.join(STATE_FILE).exists());
    }

    // ---- run, roll back, revert ---------------------------------------------------------------

    #[test]
    fn moves_and_keeps_the_terminals_host() {
        let s = setup(false);
        write(&s.shortcut(), b"lnk");
        let engine = FakeEngine::new(true);
        assert_eq!(run_in(&s.cx(), &engine), Ok(MOVED.to_string()));
        assert_eq!(engine.calls(), ["start", "wait"]);
        let changes = s.fake.calls_like("schtasks /Change");
        let want = [
            "schtasks /Change TermPocket Agent /DISABLE",
            "schtasks /Change TermPocket Monitor /DISABLE",
        ];
        assert_eq!(changes, want);
        let kills = s.fake.calls_like("kill");
        let want = [
            "kill 2564",
            "kill 11904",
            "kill 2572",
            "kill 11932",
            "kill 12092",
        ];
        assert_eq!(kills, want);
        assert!(s.fake.alive(13080) && s.fake.alive(14000));
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(false));
        assert!(!s.shortcut().exists());
        assert_eq!(s.fake.calls_like("powershell").len(), 1);

        let record = s.record();
        assert_eq!(record.state, Phase::Done);
        assert!(record.tasks.iter().all(|t| t.enabled));
        assert_eq!(record.shortcuts.len(), 1);
        assert!(record.shortcuts[0].backup.is_file());
        let state = state_of(&record);
        let until = record.finished_at.unwrap() + REVERT_WINDOW_MS;
        assert_eq!(state.revert_until, Some(until));
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["state"], "done");
        assert_eq!(json["revertUntil"], until);

        // Idempotent: a second run changes nothing.
        let calls = s.fake.calls.borrow().len();
        let again = run_in(&s.cx(), &engine);
        assert_eq!(again, Ok(ALREADY_MOVED.to_string()));
        assert_eq!(s.fake.calls.borrow().len(), calls);
    }

    #[test]
    fn a_failed_move_is_rolled_back() {
        let s = setup(false);
        write(&s.shortcut(), b"lnk");
        let engine = FakeEngine::new(false);
        let err = run_in(&s.cx(), &engine).unwrap_err();
        assert!(err.contains("no ready line"), "{err}");
        assert_eq!(engine.calls(), ["start", "wait", "stop"]);
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert_eq!(s.fake.task_enabled("TermPocket Monitor"), Some(true));
        let runs = s.fake.calls_like("schtasks /Run");
        let want = [
            "schtasks /Run TermPocket Agent ",
            "schtasks /Run TermPocket Monitor ",
        ];
        assert_eq!(runs, want);
        assert!(s.shortcut().is_file());
        assert!(s.fake.alive(13080));
        let record = s.record();
        assert_eq!(record.state, Phase::Failed);
        assert_eq!(record.detail, Some(err));
        assert_eq!(state_of(&record).revert_until, None);
    }

    #[test]
    fn a_busy_port_rolls_back_before_the_engine_starts() {
        let s = setup(false);
        s.fake.port_owners.borrow_mut().push(777);
        let engine = FakeEngine::new(true);
        let err = run_in(&s.cx(), &engine).unwrap_err();
        assert!(err.starts_with("Port 8765 is still in use"), "{err}");
        assert!(engine.calls().is_empty());
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert_eq!(s.fake.calls_like("schtasks /Run").len(), 2);
        assert_eq!(s.record().state, Phase::Failed);
    }

    #[test]
    fn an_unreadable_process_list_changes_nothing() {
        let s = setup(false);
        s.fake.list_fails.set(true);
        let engine = FakeEngine::new(true);
        let err = run_in(&s.cx(), &engine).unwrap_err();
        assert!(err.starts_with("Nothing was changed"), "{err}");
        assert!(s.fake.calls.borrow().is_empty());
        assert_eq!(s.record(), MigrationRecord::default());
    }

    #[test]
    fn revert_restores_the_previous_agent() {
        let s = setup(false);
        write(&s.shortcut(), b"lnk");
        let engine = FakeEngine::new(true);
        run_in(&s.cx(), &engine).unwrap();
        assert_eq!(revert_in(&s.cx()), Ok(REVERTED.to_string()));
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert_eq!(s.fake.task_enabled("TermPocket Monitor"), Some(true));
        assert_eq!(s.fake.calls_like("schtasks /Run").len(), 2);
        assert!(s.shortcut().is_file());
        let state = state_of(&s.record());
        assert_eq!(state.state, Phase::Declined);
        assert_eq!(state.revert_until, None);
        let again = revert_in(&s.cx());
        assert_eq!(again, Err(NOTHING_TO_REVERT.to_string()));
        // Declined is no barrier to moving later, on request.
        s.fake.port_owners.borrow_mut().clear();
        assert_eq!(run_in(&s.cx(), &engine), Ok(MOVED.to_string()));
    }

    #[test]
    fn a_shortcut_only_install_is_restarted_through_its_launcher() {
        let s = setup(false);
        s.fake.tasks.borrow_mut().clear();
        write(&s.shortcut(), b"lnk");
        let engine = FakeEngine::new(true);
        run_in(&s.cx(), &engine).unwrap();
        assert!(!s.shortcut().exists());
        revert_in(&s.cx()).unwrap();
        assert!(s.shortcut().is_file());
        let started = s.fake.calls_like("powershell Start-Process");
        assert_eq!(started.len(), 1);
        let line = &started[0];
        assert!(line.contains("termpocket-agent.vbs"), "{line}");
    }

    #[test]
    fn decline_is_remembered() {
        let s = setup(false);
        assert_eq!(state_of(&s.record()).state, Phase::None);
        decline_in(&s.cx());
        let state = state_of(&s.record());
        assert_eq!(state.state, Phase::Declined);
        assert_eq!(state.detail.as_deref(), Some(DECLINED));
        assert!(s.fake.calls.borrow().is_empty());

        let moved = setup(false);
        run_in(&moved.cx(), &FakeEngine::new(true)).unwrap();
        decline_in(&moved.cx());
        assert_eq!(moved.record().state, Phase::Done);
    }

    // ---- interrupted moves, cleanup -----------------------------------------------------------

    /// The record an earlier run left when the app died after disabling the tasks.
    fn interrupted(s: &Setup, started_at: u64) {
        let report = detect_in(&s.cx());
        let fresh = MigrationRecord::default();
        let mut record = new_record(&s.cx(), &report, &fresh);
        record.started_at = Some(started_at);
        save_record(&s.paths, &record).unwrap();
        for task in s.fake.tasks.borrow_mut().values_mut() {
            task.enabled = false;
        }
    }

    #[test]
    fn an_interrupted_move_is_rolled_back_at_the_next_start() {
        // At once, however recent: no other host can be in the middle of it, and waiting would
        // leave the PC without phone access.
        let s = setup(false);
        interrupted(&s, NOW - 60_000);
        deferred_cleanup_in(&s.cx());
        let record = s.record();
        assert_eq!(record.state, Phase::Failed);
        assert_eq!(record.detail.as_deref(), Some(INTERRUPTED));
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert_eq!(s.fake.task_enabled("TermPocket Monitor"), Some(true));
        assert_eq!(s.fake.calls_like("schtasks /Run").len(), 2);
        assert!(s.fake.calls_like("kill").is_empty());
    }

    #[test]
    fn the_command_line_revert_leaves_a_running_move_alone() {
        let s = setup(false);
        interrupted(&s, NOW - 60_000);
        assert_eq!(revert_in(&s.cx()), Err(MOVE_RUNNING.to_string()));
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(false));
        assert_eq!(s.record().state, Phase::Pending);

        s.fake.now.set(NOW + 10 * 60_000);
        assert_eq!(revert_in(&s.cx()), Ok(REVERTED.to_string()));
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
    }

    #[test]
    fn a_later_move_remembers_tasks_an_earlier_rollback_could_not_enable() {
        let s = setup(false);
        let engine = FakeEngine::new(false);
        run_in(&s.cx(), &engine).unwrap_err();
        // Say the rollback could not re-enable the agent task (or a revert failed half way).
        {
            let mut tasks = s.fake.tasks.borrow_mut();
            tasks.get_mut("TermPocket Agent").unwrap().enabled = false;
        }
        run_in(&s.cx(), &engine).unwrap_err();
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert!(s.record().tasks.iter().all(|t| t.enabled));
    }

    #[test]
    fn a_move_without_the_settings_or_with_in_process_terminals_changes_nothing() {
        let s = setup(false);
        fs::remove_file(s.paths.config_file()).unwrap();
        let engine = FakeEngine::new(true);
        assert_eq!(run_in(&s.cx(), &engine), Err(NO_CONFIG.to_string()));
        let file = dry_run_in(&s.cx()).unwrap();
        let text = fs::read_to_string(file).unwrap();
        assert!(text.contains(NO_CONFIG), "{text}");

        let config = b"{\"port\": 8765, \"ptyHost\": false}";
        write(&s.paths.config_file(), config);
        assert_eq!(run_in(&s.cx(), &engine), Err(IN_PROCESS.to_string()));
        assert!(s.fake.calls.borrow().is_empty());
        assert!(engine.calls().is_empty());
        assert_eq!(s.record(), MigrationRecord::default());
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
    }

    #[test]
    fn a_pid_taken_over_by_a_terminal_shell_is_not_stopped() {
        // The monitor quits when asked; before the stop, a new shell in a terminal gets its pid.
        let s = setup(false);
        s.fake.reuse_monitor_pid.set(true);
        run_in(&s.cx(), &FakeEngine::new(true)).unwrap();
        let kills = s.fake.calls_like("kill");
        let want = ["kill 2564", "kill 2572", "kill 11932", "kill 12092"];
        assert_eq!(kills, want);
        assert!(s.fake.alive(MONITOR_PID) && s.fake.alive(PTYHOST_PID));
    }

    #[test]
    fn an_agent_started_in_a_terminal_is_left_alone() {
        let s = setup(false);
        let root = s.root.display().to_string();
        let entry = format!("node \"{root}\\agent\\src\\index.js\"");
        s.fake.procs.borrow_mut().clear();
        s.fake
            .add_proc(PTYHOST_PID, 5160, "node.exe", "node ptyhost.js");
        s.fake.add_proc(20_000, PTYHOST_PID, "pwsh.exe", "pwsh.exe");
        s.fake.add_proc(20_100, 20_000, "node.exe", &entry);
        *s.fake.port_owners.borrow_mut() = vec![20_100];
        let engine = FakeEngine::new(true);
        let err = run_in(&s.cx(), &engine).unwrap_err();
        assert!(err.contains("pid 20100 runs in a terminal"), "{err}");
        assert!(s.fake.calls_like("kill").is_empty());
        assert!(s.fake.alive(20_000) && s.fake.alive(20_100));
        assert!(engine.calls().is_empty());
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
    }

    #[test]
    fn a_resumed_move_keeps_the_original_task_states() {
        let s = setup(false);
        interrupted(&s, NOW - 60_000);
        let engine = FakeEngine::new(false);
        run_in(&s.cx(), &engine).unwrap_err();
        // The tasks were disabled by the interrupted run, but enabled before it.
        assert_eq!(s.fake.task_enabled("TermPocket Agent"), Some(true));
        assert!(s.record().tasks.iter().all(|t| t.enabled));
    }

    #[test]
    fn cleanup_waits_for_the_window_and_the_terminals_host() {
        let s = setup(true);
        run_in(&s.cx(), &FakeEngine::new(true)).unwrap();
        s.fake.now.set(NOW + 13 * DAY);
        deferred_cleanup_in(&s.cx());
        assert!(s.fake.calls_like("schtasks /Delete").is_empty());

        s.fake.now.set(NOW + 15 * DAY);
        deferred_cleanup_in(&s.cx());
        assert!(s.fake.calls_like("schtasks /Delete").is_empty());
        assert!(s.root.exists());

        s.fake.procs.borrow_mut().retain(|p| p.pid != 13080);
        deferred_cleanup_in(&s.cx());
        let deleted = s.fake.calls_like("schtasks /Delete");
        let want = [
            "schtasks /Delete TermPocket Agent /F",
            "schtasks /Delete TermPocket Monitor /F",
        ];
        assert_eq!(deleted, want);
        assert!(!s.root.exists());
        let record = s.record();
        assert!(record.cleaned_at.is_some());
        assert_eq!(state_of(&record).revert_until, None);
        let again = revert_in(&s.cx());
        assert_eq!(again, Err(ALREADY_REMOVED.to_string()));

        let calls = s.fake.calls.borrow().len();
        deferred_cleanup_in(&s.cx());
        assert_eq!(s.fake.calls.borrow().len(), calls);
    }

    #[test]
    fn cleanup_never_deletes_a_checkout() {
        let s = setup(false);
        run_in(&s.cx(), &FakeEngine::new(true)).unwrap();
        s.fake.procs.borrow_mut().clear();
        s.fake.now.set(NOW + 15 * DAY);
        deferred_cleanup_in(&s.cx());
        assert_eq!(s.fake.calls_like("schtasks /Delete").len(), 2);
        assert!(s.root.join(".git").exists());
        let src = s.root.join("agent").join("src");
        assert!(src.join("index.js").exists());
        assert!(s.record().cleaned_at.is_some());
    }

    #[cfg(not(windows))]
    #[test]
    fn other_systems_have_nothing_to_move() {
        let s = setup(false);
        assert_eq!(detect(&s.paths), LegacyReport::default());
        assert_eq!(state(&s.paths), MigrationState::default());
        let engine = FakeEngine::new(true);
        let result = run(&s.paths, &engine);
        assert_eq!(result, Err(NOTHING_HERE.to_string()));
        assert!(revert(&s.paths).is_err());
        let file = dry_run(&s.paths).unwrap();
        assert_eq!(fs::read_to_string(file).unwrap(), NOTHING_HERE_REPORT);
        decline(&s.paths);
        deferred_cleanup(&s.paths);
        assert!(!s.paths.data_dir.join(STATE_FILE).exists());
        assert!(engine.calls().is_empty());
    }
}
