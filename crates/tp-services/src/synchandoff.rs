//! Continue a terminal on the other computer (2.4, C11.2-C11.6). `sync.handoff.continue` starts a
//! terminal here with a shelf copy's output and, for Claude, its conversation (fetched, the lease
//! taken, the resume line typed by ptyd); `takeBack` brings a local terminal's conversation back
//! from where it continued; `ask` and `handOver` are the hand-over requests; `leases` names the
//! lease of each local Claude terminal.
//!
//! The thread `tp-handoff` looks every 5 s: it sends ptyd the Claude gate and launch commands when
//! they change, lets a restored Claude terminal resume only when this computer may continue its
//! conversation (`resumeWaiting`, C8), and notices a conversation that moved away from a live
//! Claude here (one Esc when it was busy, and its checkout's uploads held). The decisions run over
//! an [`Env`]: the services, or a fake in the tests. The lock of [`St`] is a leaf: it is never
//! held while calling the relay or the terminal host.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::req_str;
use crate::ptyhost::{self, home_dir};
use crate::ptysess;
use crate::svccore::{Caller, Core};
use crate::syncclaude::{self, Conv, Fetched, Installed};
use crate::syncfmt::valid_machine;
use crate::syncpace;
use crate::syncpub::{self, AwayItem, HandoffFlags, Mapped};
use crate::syncshelf::{tail_lines, valid_uuid};
use crate::util::{display, lock, now_ms, str_of};

/// The worker looks this often.
const TICK: Duration = Duration::from_secs(5);
/// A restored Claude terminal waits this long for the sync key and the relay (C11.6); a lost
/// race to its lease is read again this often in one look.
const GATE_WAIT_MS: u64 = 20_000;
const GATE_TRIES: u32 = 3;
/// A conversation counts as running on its holder while it beat this recently (C9).
#[cfg(test)]
const LIVE_FRESH_MS: u64 = 12 * 60 * 1000;
/// Continue and Take back wait this long for the folder's copy to catch up (C11.2 step 3).
const CATCHUP_MS: u64 = 120_000;
/// Continue and Take back answer within this long (their clients wait 150 s): the catch-up gets
/// what is left after the time kept for the conversation (its download, take and install, and
/// the terminal) or for a shell's start.
const CALL_MS: u64 = 140_000;
const CLAUDE_MS: u64 = 50_000;
const START_MS: u64 = 15_000;
/// A Continue's or Take back's answer is given again for this long (a retry after the client
/// gave up gets the terminal the first one started, or its error); at most this many are kept.
const AGAIN_MS: u64 = 10 * 60 * 1000;
const AGAIN_MAX: usize = 64;
const POLL: Duration = Duration::from_secs(1);
/// A continued Claude terminal is seeded with this many lines (a shell with all of them).
const SEED_LINES: u64 = 200;
/// The seed's limit (bytes, as `pty.create` takes it).
const SEED_MAX: usize = 1_048_576;
/// Claude's flags as `pty.create` takes them: at most this many.
const ARGS_MAX: usize = 32;
/// A Claude with output this recent is busy (C11.6).
const BUSY_MS: u64 = 10_000;
/// A gap this long between two looks is a wake.
const WAKE_MS: u64 = 60_000;
/// Fresh reads after vault pushes, at most this often.
const RECHECK_MS: u64 = 10_000;
/// Hand-over (C11.3b): Claude is idle after this long without output (given up after a minute),
/// then has this long to exit; the transcript's flush waits this long.
const IDLE_MS: u64 = 3_000;
const IDLE_MAX_MS: u64 = 60_000;
const IDLE_POLL: Duration = Duration::from_millis(500);
const EXIT_MS: u64 = 30_000;
/// A hand-over request this computer made is watched this long (C9).
const ASK_MS: u64 = 10 * 60 * 1000;
/// The host's answer to a `policy` op.
const HOST_WAIT: Duration = Duration::from_secs(10);
const HOLD_REASON: &str = "conversation moved";
/// Claude's own config dir name (no `CLAUDE_CONFIG_DIR`).
const DEFAULT_CFG: &str = ".claude";
/// Esc interrupts Claude's turn without stopping the process.
const ESC: &str = "\u{1b}";
const EXIT_LINE: &str = "/exit\r";
const CHANGED: &str = "sync.handoff.changed";
const PROGRESS: &str = "sync.handoff.progress";
/// Claude's flags carried with their values, the one carried without, and those never carried
/// (they can name commands or code on the other computer); ptyd's CARRIED list (claude.rs).
const WITH_VALUE: [&str; 7] = [
    "--model",
    "--permission-mode",
    "--agent",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
];
const NO_VALUE: &str = "--dangerously-skip-permissions";
const NEVER: [&str; 2] = ["--mcp-config", "--plugin-dir"];
const ADD_DIR: &str = "--add-dir";
const DIVERGED_CODE: &str = "E_TX_DIVERGED";

// The texts (C14).
#[cfg(target_os = "macos")]
const HERE: &str = "this Mac";
#[cfg(not(target_os = "macos"))]
const HERE: &str = "this PC";
const HOME_START: &str = "The terminal starts in your home folder.";
const MAYBE_STALE: &str = "This copy may be missing the last changes.";
const SAVED: &str = "They are saved as a copy.";
const MISSING: &str = "Its last messages may be missing.";
const DIVERGED: &str = "This conversation changed on both computers.";
const BUSY_TEXT: &str = "Claude already runs this conversation in another terminal here.";
const EXIT_FIRST: &str = "Exit Claude here first (type /exit), then press Take back.";
const SHELL_BUSY: &str = "Close the program in this terminal first, then Take back.";
/// ptyd's `resume` refusal while Claude runs in the terminal (or was typed a moment ago).
const PTY_RUNNING: &str = "claude is running";
const UNTRUSTED: &str = "this copy was not written by that computer's TermPocket";
const LOCAL_ONLY: &str = "only this computer's own windows can do this";
const STILL_RUNNING: &str = "this terminal is still being continued here: try again in a moment";

// ---- methods ---------------------------------------------------------------------------------

/// `sync.handoff.continue {machineId, id, cols?, rows?, ws?, anyway?, fork?, keepLocal?}` → `{id,
/// ws, cwd, claude:"resumed"|"fork"|"none"|"shell", note?, notes:[{code, text}], dropped}`
/// (C11.2): a new terminal here with the shelf copy's output, in this computer's copy of its
/// folder, and for Claude its conversation. A conversation that changed on both computers is
/// `E_TX_DIVERGED {saved, name, machineId}` and starts nothing: the user chooses `fork` (the other
/// computer's version as a new conversation) or `keepLocal` (this computer's). Local callers
/// only. The user waits: its downloads are not limited, and a retry (the client gave up) waits
/// for the first call and gets the terminal it started.
pub(crate) fn continue_call(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let st = state_of(core);
    let env = Live::new(core, Some(caller));
    syncpace::with_user(|| continue_once(&env, &st, p))
}

/// `sync.handoff.takeBack {id, fork?, keepLocal?, fromSaved?}` → `{id, claude:"resumed"|"fork",
/// note?, notes}` (C11.3): local terminal `id`'s conversation back from where it continued, or
/// ("Continue here" while unknown) resumed now. Local callers only; one at a time per terminal.
pub(crate) fn take_back(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let st = state_of(core);
    let env = Live::new(core, Some(caller));
    syncpace::with_user(|| take_back_once(&env, &st, p))
}

/// `sync.handoff.leases {keepBoth?}` → `{terms:[{id, sid, state:"mine"|"elsewhere"|"unknown"|
/// "waiting"|"held", holder?, name?, at?, live?, kept?}]}` (C11.6). `keepBoth: id`: a held
/// terminal's checkout uploads again; its conversation stays on this computer only (`keepBoth`:
/// local callers only; reading the leases is open).
pub(crate) fn leases(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    if let Some(id) = given(p, "keepBoth") {
        local_only(caller)?;
        let id = id.as_str().filter(|i| !i.is_empty());
        let id = id.ok_or_else(|| SvcError::bad_param("keepBoth"))?;
        keep_both(&state_of(core), id)?;
    }
    Ok(status(core))
}

/// `sync.handoff.ask {machineId, sid}` → `{asked:true}` (C11.3b): asks the holder to hand the
/// conversation over. `sync.handoff.changed {sid, handOver:"stopped"}` follows once its Claude
/// stopped there. Local callers only.
pub(crate) fn ask(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let machine = req_str(p, "machineId")?;
    if !valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let sid = sid_param(p)?;
    syncclaude::ask(core, machine, sid)?;
    let st = state_of(core);
    lock(&st).asked.insert(sid.to_string(), now_ms());
    Ok(json!({"asked": true}))
}

/// `sync.handoff.handOver {sid, give}` → `{answer:"give"|"keep"}` (C11.3b), on the holder. `give`:
/// in the background, once its Claude has been idle for 3 s, `/exit` is typed; when it stopped
/// (at most 30 s) the transcript is flushed and the answer written (`sync.handoff.changed {sid,
/// handOver}`). Local callers only.
pub(crate) fn hand_over(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let sid = sid_param(p)?;
    let give = p.get("give").and_then(Value::as_bool);
    let give = give.ok_or_else(|| SvcError::bad_param("give"))?;
    if !give {
        syncclaude::answer(core, sid, false)?;
        return Ok(json!({"answer": "keep"}));
    }
    let target = Arc::clone(core);
    let sid = sid.to_string();
    let spawned = std::thread::Builder::new()
        .name("tp-handoff-give".to_string())
        .spawn(move || give_over(&Live::new(&target, None), &sid));
    if let Err(e) = spawned {
        return Err(SvcError::new("E_IO", format!("no hand-over thread: {e}")));
    }
    Ok(json!({"answer": "give"}))
}

/// The leases of the local Claude terminals now (`sync.handoff.leases`).
pub(crate) fn status(core: &Arc<Core>) -> Value {
    let st = state_of(core);
    let s = lock(&st);
    status_json(&s.leases)
}

/// The `policy` op's handoff fields (C11.6): `historyOnDisk` from config.json always,
/// `claudeGate` while Claude handoff and its consent are on, and `claudeLaunch` (this computer's
/// launch command of each config dir name it knows).
pub(crate) fn policy_args(core: &Core) -> Map<String, Value> {
    let history = ptyhost::config_flag(core, "terminalHistoryOnDisk");
    let flags = syncpub::flags(core);
    let sessions = ptysess::list(core, None);
    let names = cfg_names(&home_dir(), &sessions);
    let launch = launch_map(&names, &|name: &str| syncpub::launch_cmd(core, name));
    policy_body(history, &flags, launch)
}

/// A vault push (from `syncshelf::on_vault`): the watched conversations are read again.
pub(crate) fn on_vault(core: &Arc<Core>, _msg: &Value) {
    let Some(st) = existing(core) else {
        return;
    };
    let mut s = lock(&st);
    let watched = s.leases.values().any(|l| l.running) || !s.asked.is_empty();
    if watched {
        s.recheck = true;
    }
}

/// Starts the thread `tp-handoff` once.
pub(crate) fn start(core: &Arc<Core>) {
    let st = state_of(core);
    {
        let mut s = lock(&st);
        if s.started {
            return;
        }
        s.started = true;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-handoff".to_string())
        .spawn(move || worker(&weak, &st));
    if let Err(e) = spawned {
        core.log(&format!("handoff: no worker thread: {e}"));
    }
}

fn worker(weak: &Weak<Core>, st: &Mutex<St>) {
    loop {
        std::thread::sleep(TICK);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        look(&Live::new(&core, None), st);
    }
}

fn local_only(caller: &Caller) -> Result<(), SvcError> {
    if caller.local {
        return Ok(());
    }
    Err(SvcError::new("E_LOCAL_ONLY", LOCAL_ONLY))
}

fn sid_param(p: &Value) -> Result<&str, SvcError> {
    let sid = req_str(p, "sid")?;
    if !valid_uuid(sid) {
        return Err(SvcError::bad_param("sid"));
    }
    Ok(sid)
}

// ---- the world -------------------------------------------------------------------------------

/// What the handoff does to the world: the services ([`Live`]) or a fake (tests).
trait Env {
    /// This computer's machine id; the time (ms); a wait.
    fn me(&self) -> String;
    fn now(&self) -> u64;
    fn sleep(&self, d: Duration);
    fn log(&self, msg: &str);
    fn flags(&self) -> HandoffFlags;
    fn home(&self) -> PathBuf;
    fn data_dir(&self) -> PathBuf;
    /// `sync.shelf.get {machineId, id, full:true}`.
    fn shelf_item(&self, machine: &str, id: &str) -> SvcResult;
    /// C11.1, C11.7.
    fn map(&self, machine: &str, path: &str) -> Option<Mapped>;
    fn caught_up(&self, ws: &str) -> Option<bool>;
    /// A paired computer's name and whether it is online.
    fn peer(&self, machine: &str) -> Option<(String, bool)>;
    fn launch_cmd(&self, cfg_name: &str) -> Option<String>;
    /// The local terminals (`pty.list`).
    fn terms(&self) -> Vec<Value>;
    fn ws_known(&self, ws: &str) -> bool;
    /// The checkout that contains `path`.
    fn top_of(&self, path: &str) -> Option<PathBuf>;
    /// `pty.create`, `pty.resumeClaude`, `pty.input`.
    fn spawn(&self, params: Map<String, Value>) -> SvcResult;
    fn resume(&self, id: &str, fork: bool, from: Option<&Path>) -> SvcResult;
    fn input(&self, id: &str, d: &str) -> Result<(), SvcError>;
    /// `pty.procs {id}`: a program runs in front of terminal `id`'s shell.
    fn shell_busy(&self, id: &str) -> bool;
    /// The conversation refs (C9, C10).
    fn conv(&self, sid: &str, fresh: bool) -> Result<Option<Conv>, SvcError>;
    fn fetch(&self, sid: &str, target: &Path) -> Result<Fetched, SvcError>;
    fn take(&self, sid: &str, from: &Conv, term: &str) -> Result<Conv, SvcError>;
    fn release(&self, sid: &str, back_to: &Conv) -> Result<(), SvcError>;
    fn install(&self, f: &Fetched, target: &Path) -> Result<Installed, SvcError>;
    /// The install's rule, read without moving anything: changed on both computers (rule d).
    fn diverged(&self, f: &Fetched, target: &Path) -> bool;
    /// A take that keeps this computer's transcript (no install): its uploads go on now.
    fn unhold(&self, sid: &str);
    /// A fetch that is not installed: its download goes.
    fn discard(&self, f: &Fetched, target: &Path);
    fn busy(&self, cfgs: &[PathBuf], sid: &str) -> bool;
    fn project_dir(&self, path: &str) -> Option<String>;
    fn answer(&self, sid: &str, give: bool) -> Result<(), SvcError>;
    /// Every line of conversation `sid` would go up now (a budget may hold them back).
    fn can_give(&self, sid: &str) -> bool;
    /// Holds (or releases) the uploads of checkout `top`; "While you were away"; an event.
    fn hold(&self, top: &Path, on: bool);
    fn away(&self, item: AwayItem);
    fn emit(&self, ev: &str, payload: Value);
    /// The `policy` fields ptyd should have, and sending them (false: not sent).
    fn policy(&self) -> Map<String, Value>;
    fn send_policy(&self, policy: &Map<String, Value>) -> bool;
}

/// The services as the handoff uses them; `caller` creates the continued terminal.
struct Live<'a> {
    core: &'a Arc<Core>,
    caller: Option<&'a Caller>,
}

impl<'a> Live<'a> {
    fn new(core: &'a Arc<Core>, caller: Option<&'a Caller>) -> Live<'a> {
        Live { core, caller }
    }
}

impl Env for Live<'_> {
    fn me(&self) -> String {
        self.core.machine_id().unwrap_or_default()
    }

    fn now(&self) -> u64 {
        now_ms()
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    fn log(&self, msg: &str) {
        self.core.log(msg);
    }

    fn flags(&self) -> HandoffFlags {
        syncpub::flags(self.core)
    }

    fn home(&self) -> PathBuf {
        home_dir()
    }

    fn data_dir(&self) -> PathBuf {
        self.core.data_dir.clone()
    }

    fn shelf_item(&self, machine: &str, id: &str) -> SvcResult {
        let p = json!({"machineId": machine, "id": id, "full": true});
        crate::syncshelf::get(self.core, &p)
    }

    fn map(&self, machine: &str, path: &str) -> Option<Mapped> {
        syncpub::map_path(self.core, machine, path)
    }

    fn caught_up(&self, ws: &str) -> Option<bool> {
        crate::syncauto::caught_up(self.core, ws)
    }

    fn peer(&self, machine: &str) -> Option<(String, bool)> {
        let peers = syncpub::peers_online(self.core);
        let found = peers.into_iter().find(|p| p.0 == machine);
        found.map(|(_, name, online, _)| (name, online))
    }

    fn launch_cmd(&self, cfg_name: &str) -> Option<String> {
        let cmd = syncpub::launch_cmd(self.core, cfg_name);
        cmd.filter(|c| crate::ptyrpc::valid_cmd(c))
    }

    fn terms(&self) -> Vec<Value> {
        match ptysess::list(self.core, None) {
            Value::Array(list) => list,
            _ => Vec::new(),
        }
    }

    fn ws_known(&self, ws: &str) -> bool {
        self.core.workspace_by_id(ws).is_ok()
    }

    fn top_of(&self, path: &str) -> Option<PathBuf> {
        let path = Path::new(path);
        let found = path.ancestors().find(|p| p.join(".git").exists());
        found.map(Path::to_path_buf)
    }

    fn spawn(&self, params: Map<String, Value>) -> SvcResult {
        let p = Value::Object(params);
        match self.caller {
            Some(caller) => crate::ptyrpc::call(self.core, "pty.create", &p, caller),
            None => crate::ptyrpc::call(self.core, "pty.create", &p, &host_caller()),
        }
    }

    fn resume(&self, id: &str, fork: bool, from: Option<&Path>) -> SvcResult {
        let mut p = json!({"id": id});
        if fork {
            p["fork"] = Value::Bool(true);
        }
        if let Some(from) = from {
            p["fromPath"] = Value::from(display(from));
        }
        crate::ptyrpc::resume_claude(self.core, &p)
    }

    fn input(&self, id: &str, d: &str) -> Result<(), SvcError> {
        ptysess::input(self.core, &json!({"id": id, "d": d})).map(|_| ())
    }

    fn shell_busy(&self, id: &str) -> bool {
        let r = crate::ptyrpc::procs(self.core, &json!({"id": id}));
        r.is_ok_and(|v| v.get("busy") == Some(&Value::Bool(true)))
    }

    fn conv(&self, sid: &str, fresh: bool) -> Result<Option<Conv>, SvcError> {
        syncclaude::conv_of(self.core, sid, fresh)
    }

    fn fetch(&self, sid: &str, target: &Path) -> Result<Fetched, SvcError> {
        syncclaude::fetch(self.core, sid, target)
    }

    fn take(&self, sid: &str, from: &Conv, term: &str) -> Result<Conv, SvcError> {
        syncclaude::take(self.core, sid, from, term)
    }

    fn release(&self, sid: &str, back_to: &Conv) -> Result<(), SvcError> {
        syncclaude::release(self.core, sid, back_to)
    }

    fn install(&self, f: &Fetched, target: &Path) -> Result<Installed, SvcError> {
        syncclaude::install(self.core, f, target)
    }

    fn diverged(&self, f: &Fetched, target: &Path) -> bool {
        syncclaude::diverged(self.core, f, target).unwrap_or(false)
    }

    fn unhold(&self, sid: &str) {
        syncclaude::unhold(self.core, sid);
    }

    fn discard(&self, f: &Fetched, target: &Path) {
        syncclaude::discard(self.core, f, target);
    }

    fn busy(&self, cfgs: &[PathBuf], sid: &str) -> bool {
        syncclaude::sessions_busy(cfgs, sid)
    }

    fn project_dir(&self, path: &str) -> Option<String> {
        syncclaude::project_dir_name(path)
    }

    fn answer(&self, sid: &str, give: bool) -> Result<(), SvcError> {
        syncclaude::answer(self.core, sid, give)
    }

    fn can_give(&self, sid: &str) -> bool {
        syncclaude::can_give(self.core, sid)
    }

    fn hold(&self, top: &Path, on: bool) {
        crate::syncauto::hold_upload(self.core, top, HOLD_REASON, on);
    }

    fn away(&self, item: AwayItem) {
        syncpub::away_note(self.core, item);
    }

    fn emit(&self, ev: &str, payload: Value) {
        self.core.emit_all(ev, payload);
    }

    fn policy(&self) -> Map<String, Value> {
        policy_args(self.core)
    }

    fn send_policy(&self, policy: &Map<String, Value>) -> bool {
        if !self.core.host.pty2() {
            return false;
        }
        let host = &self.core.host;
        let sent = host.call("policy", policy.clone(), HOST_WAIT, None);
        sent.is_ok()
    }
}

/// The services themselves as a caller (the worker's calls).
fn host_caller() -> Caller {
    Caller {
        link: 0,
        client: String::new(),
        via: "host".to_string(),
        device: String::new(),
        device_id: String::new(),
        local: true,
    }
}

// ---- continue --------------------------------------------------------------------------------

/// A note for the new terminal's banner (C14): its code and text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Note {
    code: &'static str,
    text: String,
}

impl Note {
    fn new(code: &'static str, text: impl Into<String>) -> Note {
        Note {
            code,
            text: text.into(),
        }
    }

    fn json(&self) -> Value {
        json!({"code": self.code, "text": self.text})
    }
}

fn no_copy() -> Note {
    let text = format!("There is no copy of this folder on {HERE}. {HOME_START}");
    Note::new("NO_COPY", text)
}

fn no_cfg(name: &str) -> Note {
    let text = format!("The Claude settings folder {name} is not on {HERE}. Using ~/.claude.");
    Note::new("NO_CFG", text)
}

fn tail_saved(lines: u32) -> Note {
    if lines == 1 {
        let text = "The last line here never reached your server. It is saved as a copy.";
        return Note::new("TAIL_SAVED", text);
    }
    let text = format!("The last {lines} lines here never reached your server. {SAVED}");
    Note::new("TAIL_SAVED", text)
}

fn went_off(name: &str) -> Note {
    let text = format!("{name} went off while Claude was running there. {MISSING}");
    Note::new("WENT_OFF", text)
}

fn untrusted() -> SvcError {
    SvcError::new("E_UNTRUSTED", UNTRUSTED)
}

fn tx_busy() -> SvcError {
    SvcError::new("E_TX_BUSY", BUSY_TEXT)
}

/// What a continued Claude terminal resumes (`claudeResume`, C11.2 step 5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Resume {
    sid: String,
    args: Vec<String>,
    fork: bool,
    cmd: Option<String>,
    from_path: Option<PathBuf>,
    /// The config dir Claude runs with; `default_cfg`: it is `<home>/.claude`.
    cfg: PathBuf,
    default_cfg: bool,
}

/// A continued terminal: the shelf item, from which computer, where, and what it resumes.
struct Plan<'a> {
    item: &'a Value,
    /// The other computer's name, and now (ms).
    name: &'a str,
    at: u64,
    cwd: &'a Path,
    ws: Option<&'a str>,
    cols: Option<u64>,
    rows: Option<u64>,
    resume: Option<&'a Resume>,
}

/// The `pty.create` parameters of a continued terminal (C11.2 step 5): its old output as the seed
/// (the last 200 lines for Claude), the marker line, and for Claude the resume, with
/// `CLAUDE_CONFIG_DIR` only when there is no launch command and the dir is not `~/.claude`.
fn continue_plan(plan: &Plan) -> Map<String, Value> {
    let vt = str_of(plan.item, "vt");
    let seed = match plan.resume {
        Some(_) => tail_lines(vt, SEED_LINES),
        None => vt.to_string(),
    };
    let mut out = Map::new();
    out.insert("cwd".to_string(), Value::from(display(plan.cwd)));
    if let Some(ws) = plan.ws {
        out.insert("ws".to_string(), Value::from(ws));
    }
    let cols = plan.cols.or_else(|| u64_of(plan.item, "cols"));
    if let Some(cols) = cols {
        out.insert("cols".to_string(), Value::from(cols));
    }
    let rows = plan.rows.or_else(|| u64_of(plan.item, "rows"));
    if let Some(rows) = rows {
        out.insert("rows".to_string(), Value::from(rows));
    }
    let title = str_of(plan.item, "title");
    if !title.is_empty() {
        out.insert("title".to_string(), Value::from(title));
    }
    out.insert("seed".to_string(), Value::from(cap_seed(&seed)));
    let marker = marker(plan.name, plan.at);
    out.insert("seedMarker".to_string(), Value::from(marker));
    let Some(r) = plan.resume else {
        return out;
    };
    let mut resume = json!({"sessionId": r.sid, "args": r.args});
    if r.fork {
        resume["fork"] = Value::Bool(true);
    }
    if let Some(cmd) = &r.cmd {
        resume["cmd"] = Value::from(cmd.as_str());
    }
    if let Some(from) = &r.from_path {
        resume["fromPath"] = Value::from(display(from));
    }
    out.insert("claudeResume".to_string(), resume);
    if r.cmd.is_none() && !r.default_cfg {
        let env = json!({"CLAUDE_CONFIG_DIR": display(&r.cfg)});
        out.insert("envAdd".to_string(), env);
    }
    out
}

/// The seed's last 1 MiB, from a line start when there is one.
fn cap_seed(seed: &str) -> String {
    if seed.len() <= SEED_MAX {
        return seed.to_string();
    }
    let mut start = seed.len() - SEED_MAX;
    while !seed.is_char_boundary(start) {
        start += 1;
    }
    let rest = seed.get(start..).unwrap_or_default();
    let from = rest.find("\r\n").map_or(0, |i| i + 2);
    rest.get(from..).unwrap_or_default().to_string()
}

/// `── Continued from <name> at <HH:MM> ──` (C14).
fn marker(name: &str, at: u64) -> String {
    format!("── Continued from {name} at {} ──", hhmm(at))
}

/// `HH:MM` of `ms` in local time (UTC where that cannot be read).
fn hhmm(ms: u64) -> String {
    let utc = ((ms / 3_600_000) % 24, (ms / 60_000) % 60);
    let (hour, min) = local_hm(ms).unwrap_or(utc);
    format!("{hour:02}:{min:02}")
}

#[cfg(windows)]
fn local_hm(ms: u64) -> Option<(u64, u64)> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
    let ticks = ms.checked_add(11_644_473_600_000)?.checked_mul(10_000)?;
    let utc = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut local = FILETIME::default();
    // SAFETY: a plain Win32 conversion between our own structs.
    unsafe {
        FileTimeToLocalFileTime(&utc, &mut local).ok()?;
    }
    let ticks = (u64::from(local.dwHighDateTime) << 32) | u64::from(local.dwLowDateTime);
    let day = (ticks / 10_000_000) % 86_400;
    Some((day / 3600, day % 3600 / 60))
}

#[cfg(target_os = "macos")]
fn local_hm(ms: u64) -> Option<(u64, u64)> {
    let t = libc::time_t::try_from(ms / 1000).ok()?;
    // SAFETY: tm is plain data; all-zero is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes into our own `tm`.
    let r = unsafe { libc::localtime_r(&t, &mut tm) };
    if r.is_null() {
        return None;
    }
    let hour = u64::try_from(tm.tm_hour).ok()?;
    let min = u64::try_from(tm.tm_min).ok()?;
    Some((hour, min))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn local_hm(_ms: u64) -> Option<(u64, u64)> {
    None
}

/// The other computer's Claude flags as this one may run them (C11.5): ptyd's carried flags with
/// their values; `--add-dir` only with a folder `map` finds here, rewritten to it; the rest
/// (`--mcp-config`, `--plugin-dir`, anything else) dropped and named once each.
pub(crate) fn carry_args(
    args: &[String],
    map: &dyn Fn(&str) -> Option<String>,
) -> (Vec<String>, Vec<String>) {
    let mut kept = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    let mut it = args.iter().map(String::as_str).peekable();
    while let Some(arg) = it.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg, None),
        };
        if flag == NO_VALUE && inline.is_none() && kept.len() < ARGS_MAX {
            kept.push(arg.to_string());
            continue;
        }
        let known = WITH_VALUE.contains(&flag) || NEVER.contains(&flag) || flag == ADD_DIR;
        let value = match inline {
            Some(value) => Some(value),
            None if known => it.next_if(|v| !v.starts_with('-')),
            None => None,
        };
        // An empty value or one that looks like a flag drops its flag (C16:
        // `--model=--mcp-config=<json>` would reach ptyd as `--mcp-config`).
        let value = value.filter(|v| !v.is_empty() && !v.starts_with('-'));
        let room = kept.len() + 2 <= ARGS_MAX;
        match value {
            Some(value) if room && WITH_VALUE.contains(&flag) => {
                kept.push(flag.to_string());
                kept.push(value.to_string());
                continue;
            }
            Some(value) if room && flag == ADD_DIR => {
                if let Some(local) = map(value) {
                    kept.push(flag.to_string());
                    kept.push(local);
                    continue;
                }
            }
            _ => {}
        }
        if flag.starts_with('-') && !dropped.iter().any(|d| d == flag) {
            dropped.push(flag.to_string());
        }
    }
    (kept, dropped)
}

/// Whether `c` counts as running on its holder now (C9: live, not closed, and a beat within 12
/// minutes; the age is taken from the holder's beat).
fn maybe_running(c: &Conv, now: u64) -> bool {
    syncclaude::running_elsewhere(c, now)
}

/// `sync.handoff.continue` over `env`, one at a time per shelf terminal: a second call waits for
/// the first, then gets its answer again while the terminal it started runs.
fn continue_once(env: &dyn Env, st: &Mutex<St>, p: &Value) -> SvcResult {
    let start = env.now();
    let key = format!("{}/{}", req_str(p, "machineId")?, req_str(p, "id")?);
    let how = [flag(p, "anyway"), flag(p, "fork"), flag(p, "keepLocal")];
    let retry = flag(p, "retry");
    one_at_a_time(env, st, &key, || {
        if let Some(out) = again(env, st, &key, how, true, retry) {
            return out;
        }
        let out = continue_by(env, p, start);
        keep(env, st, &key, how, &out);
        out
    })
}

/// `sync.handoff.takeBack` over `env`, one at a time per terminal: a retry (`retry`: the client
/// gave up on the first call) waits for the first, then gets its answer or its error.
fn take_back_once(env: &dyn Env, st: &Mutex<St>, p: &Value) -> SvcResult {
    let start = env.now();
    let key = format!("term:{}", req_str(p, "id")?);
    let how = [flag(p, "fork"), flag(p, "keepLocal"), flag(p, "fromSaved")];
    let retry = flag(p, "retry");
    one_at_a_time(env, st, &key, || {
        if let Some(out) = again(env, st, &key, how, false, retry) {
            return out;
        }
        let out = take_back_by(env, st, p, start);
        keep(env, st, &key, how, &out);
        out
    })
}

/// Keeps the answer or the error of a Continue or Take back (`how`) for a retry.
fn keep(env: &dyn Env, st: &Mutex<St>, key: &str, how: [bool; 3], out: &SvcResult) {
    let now = env.now();
    let mut s = lock(st);
    s.again.retain(|_, a| now.saturating_sub(a.at) < AGAIN_MS);
    if s.again.len() < AGAIN_MAX || s.again.contains_key(key) {
        let entry = Again {
            at: now,
            how,
            out: out.clone(),
        };
        s.again.insert(key.to_string(), entry);
    }
}

/// One Continue or Take back of the same terminal at a time (two would download next to each
/// other): a second one (a retry after the client gave up) waits for the first, at most until
/// its own client gives up.
fn one_at_a_time(
    env: &dyn Env,
    st: &Mutex<St>,
    key: &str,
    run: impl FnOnce() -> SvcResult,
) -> SvcResult {
    let until = env.now().saturating_add(CALL_MS);
    while !lock(st).running.insert(key.to_string()) {
        if env.now() >= until {
            return Err(SvcError::new("E_BUSY", STILL_RUNNING));
        }
        env.sleep(POLL);
    }
    let _running = Running { st, key };
    run()
}

/// A running Continue or Take back: done when dropped.
struct Running<'a> {
    st: &'a Mutex<St>,
    key: &'a str,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        lock(self.st).running.remove(self.key);
    }
}

/// The answer of the same Continue or Take back (`how`) a moment ago: to a retry (`retry`) its
/// answer, or its error (given once); a Continue's answer (`answers`) also to a new call. An
/// answer only while the terminal it started runs.
fn again(
    env: &dyn Env,
    st: &Mutex<St>,
    key: &str,
    how: [bool; 3],
    answers: bool,
    retry: bool,
) -> Option<SvcResult> {
    let mut s = lock(st);
    let a = s.again.get(key).cloned()?;
    if a.how != how || env.now().saturating_sub(a.at) >= AGAIN_MS {
        return None;
    }
    let out = match a.out {
        Err(e) => {
            if retry {
                s.again.remove(key);
            }
            return retry.then_some(Err(e));
        }
        Ok(out) if answers || retry => out,
        Ok(_) => return None,
    };
    drop(s);
    let id = str_of(&out, "id").to_string();
    let runs = |x: &Value| {
        let exited = x.get("exited") == Some(&Value::Bool(true));
        let dormant = x.get("dormant").is_some_and(Value::is_object);
        str_of(x, "id") == id && !exited && !dormant
    };
    env.terms().iter().any(runs).then_some(Ok(out))
}

/// `sync.handoff.continue` over `env` (C11.2).
#[cfg(test)]
fn continue_with(env: &dyn Env, p: &Value) -> SvcResult {
    continue_by(env, p, env.now())
}

/// `sync.handoff.continue` for a call that began at `start` (ms): the catch-up waits at most
/// until the time kept for the rest.
fn continue_by(env: &dyn Env, p: &Value, start: u64) -> SvcResult {
    let machine = req_str(p, "machineId")?;
    if !valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let id = req_str(p, "id")?;
    // 1. The copy: from that computer's TermPocket only.
    let item = env.shelf_item(machine, id)?;
    if item.get("trusted") == Some(&Value::Bool(false)) {
        return Err(untrusted());
    }
    let flags = env.flags();
    let claude = item.get("claude").filter(|_| flags.claude);
    let claude = claude.filter(|c| valid_uuid(str_of(c, "sessionId")));
    // Relay 1.3 cannot say who wrote the copy (`trusted` null): its Claude conversation is
    // resumed from it only once the person confirmed (`confirm`, C7, C16).
    let checked = item.get("trusted").is_some_and(Value::is_boolean);
    if claude.is_some() && !checked && !flag(p, "confirm") {
        let peer = env.peer(machine).map(|peer| peer.0);
        let name = peer.unwrap_or_else(|| machine.to_string());
        let message = format!("Your server cannot tell if {name}'s TermPocket wrote this copy.");
        let data = json!({"name": name, "machineId": machine});
        return Err(SvcError::new("E_CONFIRM", message).with_data(data));
    }
    let mut notes = Vec::new();
    // 2. This computer's copy of the folder.
    let path = folder_of(&item, claude);
    let mapped = env.map(machine, path).filter(|m| m.how != "none");
    let cwd = match &mapped {
        Some(m) => m.path.clone(),
        None => {
            notes.push(no_copy());
            env.home()
        }
    };
    let ws = ws_for(env, p, mapped.as_ref());
    // 3. Its last changes.
    let behind = mapped.as_ref().filter(|m| !m.caught_up);
    let until = catch_up_until(start, claude.map_or(START_MS, |_| CLAUDE_MS));
    if behind.is_some_and(|m| !catch_up(env, &m.ws, id, until)) {
        notes.push(Note::new("MAYBE_STALE", MAYBE_STALE));
    }
    // 4. The conversation.
    let carried = match claude {
        Some(c) => {
            let cx = ClaudeCx {
                machine,
                claude: c,
                cwd: &cwd,
                anyway: flag(p, "anyway"),
                fork: flag(p, "fork"),
                keep_local: flag(p, "keepLocal"),
            };
            carry_claude(env, &cx, &mut notes)?
        }
        None => Carried::plain("shell"),
    };
    // 5. The terminal.
    let peer = env.peer(machine).map(|peer| peer.0);
    let name = peer.unwrap_or_else(|| machine.to_string());
    let plan = Plan {
        item: &item,
        name: &name,
        at: env.now(),
        cwd: &cwd,
        ws: ws.as_deref(),
        cols: u64_of(p, "cols"),
        rows: u64_of(p, "rows"),
        resume: carried.resume.as_ref(),
    };
    let session = match env.spawn(continue_plan(&plan)) {
        Ok(session) => session,
        Err(e) => {
            if let Some((sid, back)) = &carried.back_to {
                give_back(env, sid, back);
            }
            return Err(e);
        }
    };
    let new_id = str_of(&session, "id");
    let sid = carried.resume.as_ref().map(|r| r.sid.as_str());
    env.emit(CHANGED, json!({"id": new_id, "sid": sid, "state": "mine"}));
    let shown: Vec<Value> = notes.iter().map(Note::json).collect();
    let mut out = json!({"id": new_id, "ws": ws, "cwd": display(&cwd), "claude": carried.state,
        "notes": shown, "dropped": carried.dropped});
    if let Some(first) = notes.first() {
        out["note"] = Value::from(first.text.as_str());
    }
    Ok(out)
}

/// The folder to map (C11.2 step 2): `claude.lastCwd || claude.cwd || cwd`.
fn folder_of<'a>(item: &'a Value, claude: Option<&'a Value>) -> &'a str {
    let in_claude = claude.and_then(|c| text(c, "lastCwd").or_else(|| text(c, "cwd")));
    in_claude.or_else(|| text(item, "cwd")).unwrap_or_default()
}

/// The new terminal's folder: the one asked for, else the mapped checkout's, when it is open.
fn ws_for(env: &dyn Env, p: &Value, mapped: Option<&Mapped>) -> Option<String> {
    let asked = text(p, "ws");
    let from_map = mapped.map(|m| m.ws.as_str());
    let ws = asked.or(from_map).filter(|w| !w.is_empty());
    ws.filter(|w| env.ws_known(w)).map(str::to_string)
}

/// The end of the catch-up of a call that began at `start`: 120 s, or less when the rest needs
/// `keep` ms of the call's 140 s.
fn catch_up_until(start: u64, keep: u64) -> u64 {
    start.saturating_add(CATCHUP_MS.min(CALL_MS.saturating_sub(keep)))
}

/// Waits while folder `ws` is not caught up (C11.7), at most until `until` (ms), telling the
/// clients; false when it did not catch up.
fn catch_up(env: &dyn Env, ws: &str, id: &str, until: u64) -> bool {
    let start = env.now();
    loop {
        if env.caught_up(ws) != Some(false) {
            return true;
        }
        let now = env.now();
        if now >= until {
            return false;
        }
        let waited = now.saturating_sub(start);
        let progress = json!({"id": id, "phase": "catchup", "done": 0, "total": 1,
            "waited": waited});
        env.emit(PROGRESS, progress);
        env.sleep(POLL);
    }
}

/// The Claude half of a Continue.
struct ClaudeCx<'a> {
    machine: &'a str,
    claude: &'a Value,
    cwd: &'a Path,
    anyway: bool,
    fork: bool,
    /// Changed on both computers: this computer's version goes on (C11.2).
    keep_local: bool,
}

/// What the Claude half gives the terminal: its state ("resumed", "fork", "none" or "shell"), the
/// resume, the dropped flags, and the lease to give back when the terminal cannot start.
#[derive(Debug, Clone, Default)]
struct Carried {
    state: &'static str,
    resume: Option<Resume>,
    dropped: Vec<String>,
    back_to: Option<(String, Conv)>,
}

impl Carried {
    fn plain(state: &'static str) -> Carried {
        Carried {
            state,
            ..Carried::default()
        }
    }
}

/// C11.2 step 4: a fresh read of the conversation, the checks, the fetch, then the take and the
/// install (a fork takes nothing).
fn carry_claude(env: &dyn Env, cx: &ClaudeCx, notes: &mut Vec<Note>) -> Result<Carried, SvcError> {
    let sid = str_of(cx.claude, "sessionId");
    let Some(conv) = env.conv(sid, true)? else {
        // Not on the relay (too large, or never carried): a shell with the old output.
        return Ok(Carried::plain("none"));
    };
    if !conv.trusted {
        return Err(untrusted());
    }
    if maybe_running(&conv, env.now()) && !cx.anyway && !cx.fork {
        let (holder, name) = &conv.holder;
        let message = format!("Claude may still be running on {name}");
        let data = json!({"name": name, "machineId": holder});
        return Err(SvcError::new("E_MAYBE_RUNNING", message).with_data(data));
    }
    let here = locals(&env.terms());
    if let Some(t) = here.iter().find(|t| t.sid == sid && !t.gone) {
        return Err(local_error(t));
    }
    let home = env.home();
    let (cfg, default_cfg) = cfg_dir(&home, &conv.cfg_name, notes);
    if env.busy(&cfg_candidates(&home, &cfg), sid) {
        return Err(tx_busy());
    }
    let pdn = env.project_dir(&display(cx.cwd));
    let (target, from_path) = target_of(&cfg, pdn.as_deref(), &env.data_dir(), sid);
    let fetched = env.fetch(sid, &target)?;
    let map = |path: &str| env.map(cx.machine, path).map(|m| display(&m.path));
    let (args, dropped) = carry_args(&args_of(cx.claude), &map);
    let mut resume = Resume {
        sid: sid.to_string(),
        args,
        fork: cx.fork,
        cmd: env.launch_cmd(&conv.cfg_name),
        from_path,
        cfg,
        default_cfg,
    };
    if cx.fork {
        // A new conversation from the other computer's: no take.
        match env.install(&fetched, &target) {
            Ok(done) => note_tail(env, &done, notes),
            Err(e) if e.code == DIVERGED_CODE => {
                // Changed on both computers: the fork starts from the other computer's version.
                env.discard(&fetched, &target);
                resume.from_path = Some(saved_of(&e).unwrap_or(target));
            }
            Err(e) => {
                env.discard(&fetched, &target);
                return Err(e);
            }
        }
        return Ok(Carried {
            state: "fork",
            resume: Some(resume),
            dropped,
            back_to: None,
        });
    }
    let before = match before_take(env, &fetched, &target, cx.keep_local) {
        Ok(before) => before,
        Err(e) if e.code == DIVERGED_CODE => return Err(diverged_for(&e, &conv, cx.machine)),
        Err(e) => return Err(e),
    };
    if let Err(e) = env.take(sid, &conv, "") {
        env.discard(&fetched, &target);
        return Err(e);
    }
    match installed_after(env, before, &fetched, &target) {
        Ok(done) => note_tail(env, &done, notes),
        // Changed on both computers, and the user keeps this computer's version: nothing is
        // installed, so its uploads go on now.
        Err(e) if e.code == DIVERGED_CODE && cx.keep_local => {
            env.unhold(sid);
            env.discard(&fetched, &target);
        }
        Err(e) if e.code == DIVERGED_CODE => {
            // Changed on both computers since the dry run: the lease goes back and the user
            // chooses a version.
            give_back(env, sid, &conv);
            env.discard(&fetched, &target);
            return Err(diverged_for(&e, &conv, cx.machine));
        }
        Err(e) => {
            give_back(env, sid, &conv);
            env.discard(&fetched, &target);
            return Err(e);
        }
    }
    Ok(Carried {
        state: "resumed",
        resume: Some(resume),
        dropped,
        back_to: Some((sid.to_string(), conv)),
    })
}

/// A local terminal already has the conversation (C11.2 step 4): it runs there → E_TX_BUSY;
/// else E_TX_LOCAL (Continue in that terminal).
fn local_error(t: &Local) -> SvcError {
    if t.running {
        return tx_busy();
    }
    let message = format!("the terminal {} here has this conversation", t.title);
    SvcError::new("E_TX_LOCAL", message).with_data(json!({"term": t.id, "title": t.title}))
}

/// The lease back to what it was (C9 "release on failure").
fn give_back(env: &dyn Env, sid: &str, back_to: &Conv) {
    if let Err(e) = env.release(sid, back_to) {
        let line = format!("handoff: a lease could not be given back: {}", e.message);
        env.log(&line);
    }
}

fn note_tail(env: &dyn Env, done: &Installed, notes: &mut Vec<Note>) {
    if let Installed::ReplacedTail { lines, saved } = done {
        env.log(&format!(
            "handoff: {lines} lines kept as a copy: {}",
            display(saved)
        ));
        notes.push(tail_saved(*lines));
    }
}

/// `E_TX_DIVERGED {saved, name, machineId}` of a Continue from `machine`.
fn diverged_for(e: &SvcError, conv: &Conv, machine: &str) -> SvcError {
    let saved = saved_of(e).map(|s| display(&s));
    let data = json!({"saved": saved, "name": conv.holder.1, "machineId": machine});
    SvcError::new(DIVERGED_CODE, DIVERGED).with_data(data)
}

/// What the dry run before a take found (rule d, C11.3).
enum Before {
    /// Not changed on both computers: taken, then installed.
    Take,
    /// Changed on both, and the user keeps this computer's version: taken, nothing installed.
    KeepLocal,
    /// It changed meanwhile: already installed.
    Installed(Installed),
}

/// The dry run before a take: a conversation that changed on both computers is not taken (the
/// other computer's lease and beat stay as they are) unless the user keeps this computer's
/// version; the other computer's version is saved as a copy (`install`), and its
/// `E_TX_DIVERGED {saved}` comes back.
fn before_take(
    env: &dyn Env,
    f: &Fetched,
    target: &Path,
    keep_local: bool,
) -> Result<Before, SvcError> {
    if !env.diverged(f, target) {
        return Ok(Before::Take);
    }
    if keep_local {
        return Ok(Before::KeepLocal);
    }
    match env.install(f, target) {
        Ok(done) => Ok(Before::Installed(done)),
        Err(e) => {
            env.discard(f, target);
            Err(e)
        }
    }
}

/// The install after the take, as the dry run decided (KeepLocal: rule d, nothing installed).
fn installed_after(
    env: &dyn Env,
    before: Before,
    f: &Fetched,
    target: &Path,
) -> Result<Installed, SvcError> {
    match before {
        Before::Take => env.install(f, target),
        Before::KeepLocal => Err(SvcError::new(DIVERGED_CODE, DIVERGED)),
        Before::Installed(done) => Ok(done),
    }
}

/// The copy `install` kept of the other computer's version (`E_TX_DIVERGED {saved}`).
fn saved_of(e: &SvcError) -> Option<PathBuf> {
    let saved = e.data.as_ref().and_then(|d| d.get("saved"));
    saved.and_then(Value::as_str).map(PathBuf::from)
}

/// The config dir to install into and run Claude with (C10): `<home>/<cfgName>` when that folder
/// is here, else `<home>/.claude` (with the note); the flag says it is `<home>/.claude`.
fn cfg_dir(home: &Path, cfg_name: &str, notes: &mut Vec<Note>) -> (PathBuf, bool) {
    let named = cfg_name != DEFAULT_CFG && valid_cfg_key(cfg_name);
    if named && home.join(cfg_name).is_dir() {
        return (home.join(cfg_name), false);
    }
    if named {
        notes.push(no_cfg(cfg_name));
    }
    (home.join(DEFAULT_CFG), true)
}

/// A local terminal's config dir: its `configDir` when that folder is here, else `~/.claude`.
fn local_cfg(home: &Path, config_dir: Option<&str>) -> PathBuf {
    let dir = config_dir.map(PathBuf::from).filter(|d| d.is_dir());
    dir.unwrap_or_else(|| home.join(DEFAULT_CFG))
}

/// The config dirs a running Claude may use (C10 rule a): `<home>/.claude*`, `cfg` and
/// `$CLAUDE_CONFIG_DIR`.
fn cfg_candidates(home: &Path, cfg: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = home_cfgs(home).iter().map(|n| home.join(n)).collect();
    out.push(cfg.to_path_buf());
    if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        out.push(PathBuf::from(dir));
    }
    out.sort();
    out.dedup();
    out
}

/// The `<home>/.claude*` folder names.
fn home_cfgs(home: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let dirs = dir.filter_map(Result::ok).filter(|e| e.path().is_dir());
    let names = dirs.filter_map(|e| e.file_name().into_string().ok());
    names.filter(|n| valid_cfg_key(n)).collect()
}

/// A config dir name as `claudeLaunch` keys it: `^\.claude[A-Za-z0-9._-]{0,32}$`.
fn valid_cfg_key(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(DEFAULT_CFG) else {
        return false;
    };
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    rest.len() <= 32 && rest.bytes().all(ok)
}

/// Where conversation `sid` is installed (C10): `<cfg>/projects/<folder name>/<sid>.jsonl`, or,
/// without a folder name, `<data>/sync/claude/<sid>/<sid>.jsonl`, resumed by that path (C11.4).
fn target_of(cfg: &Path, pdn: Option<&str>, data: &Path, sid: &str) -> (PathBuf, Option<PathBuf>) {
    let file = format!("{sid}.jsonl");
    match pdn {
        Some(dir) => (cfg.join("projects").join(dir).join(file), None),
        None => {
            let path = data.join("sync").join("claude").join(sid).join(file);
            (path.clone(), Some(path))
        }
    }
}

/// Claude's flags of a shelf item's `claude`.
fn args_of(claude: &Value) -> Vec<String> {
    let list = claude.get("args").and_then(Value::as_array);
    let list = list.map(Vec::as_slice).unwrap_or_default();
    let strings = list.iter().filter_map(Value::as_str);
    strings.map(str::to_string).collect()
}

// ---- take back and hand-over -----------------------------------------------------------------

/// `sync.handoff.takeBack` over `env` (C11.3): fetch, take (compare-and-set), rename into place,
/// resume. When the install or the resume fails after the take, the lease goes back; a
/// conversation that changed on both computers is `E_TX_DIVERGED {saved}` and stays with the
/// other computer until the user chooses (`fromSaved`: its version as a new conversation, no
/// take; `keepLocal`: this computer's, taken).
#[cfg(test)]
fn take_back_with(env: &dyn Env, st: &Mutex<St>, p: &Value) -> SvcResult {
    take_back_by(env, st, p, env.now())
}

/// `sync.handoff.takeBack` for a call that began at `start` (ms).
fn take_back_by(env: &dyn Env, st: &Mutex<St>, p: &Value, start: u64) -> SvcResult {
    let id = req_str(p, "id")?;
    let fork = flag(p, "fork");
    let keep_local = flag(p, "keepLocal");
    let from_saved = flag(p, "fromSaved");
    let here = locals(&env.terms());
    let Some(t) = here.into_iter().find(|t| t.id == id) else {
        let message = format!("terminal {id} has no Claude conversation");
        return Err(SvcError::new("E_NOTFOUND", message));
    };
    if t.gone {
        return Err(SvcError::new("E_PTY", "session has exited"));
    }
    let me = env.me();
    let conv = match env.conv(&t.sid, true) {
        Ok(conv) => conv,
        // "Continue here" without an answer: resumed now, the lease taken once the relay answers.
        Err(_) if lease_state(st, id) == "unknown" => return resumed(env, st, &t, true),
        Err(e) => return Err(e),
    };
    let Some(conv) = conv.filter(|c| !c.holder.0.is_empty() && c.holder.0 != me) else {
        return resumed(env, st, &t, false);
    };
    if !conv.trusted {
        return Err(untrusted());
    }
    let (holder, name) = conv.holder.clone();
    if maybe_running(&conv, env.now()) && !fork {
        let message = format!("{name} is still running this conversation");
        let data = json!({"name": name, "machineId": holder});
        return Err(SvcError::new("E_HOLDER_LIVE", message).with_data(data));
    }
    if t.running {
        return Err(SvcError::new("E_CLAUDE_RUNNING", EXIT_FIRST));
    }
    // Another program in front of the shell would get the resume line: nothing is downloaded or
    // taken until it is closed.
    if env.shell_busy(id) {
        return Err(shell_busy());
    }
    let mut notes = Vec::new();
    let until = catch_up_until(start, CLAUDE_MS);
    if t.ws
        .as_deref()
        .is_some_and(|ws| !catch_up(env, ws, id, until))
    {
        notes.push(Note::new("MAYBE_STALE", MAYBE_STALE));
    }
    let home = env.home();
    let cfg = local_cfg(&home, t.config_dir.as_deref());
    if env.busy(&cfg_candidates(&home, &cfg), &t.sid) {
        return Err(tx_busy());
    }
    let pdn = env.project_dir(t.claude_folder());
    let (target, from_path) = target_of(&cfg, pdn.as_deref(), &env.data_dir(), &t.sid);
    let fetched = env.fetch(&t.sid, &target)?;
    let off = env.peer(&holder).is_some_and(|peer| !peer.1);
    let went = off && conv.live && conv.closed.is_none();
    if fork || from_saved {
        // A new conversation from the other computer's version: no take.
        let from = match env.install(&fetched, &target) {
            Ok(done) => {
                note_tail(env, &done, &mut notes);
                if went {
                    notes.push(went_off(&name));
                }
                from_path
            }
            Err(e) if e.code == DIVERGED_CODE && from_saved => {
                env.discard(&fetched, &target);
                saved_of(&e)
            }
            Err(e) => {
                env.discard(&fetched, &target);
                return Err(e);
            }
        };
        let r = env.resume(id, true, from.as_deref());
        r.map_err(|e| with_notes(e, &notes))?;
        return Ok(taken_back(env, &t, "fork", &notes));
    }
    let before = before_take(env, &fetched, &target, keep_local)?;
    if let Err(e) = env.take(&t.sid, &conv, id) {
        env.discard(&fetched, &target);
        return Err(e);
    }
    match installed_after(env, before, &fetched, &target) {
        Ok(done) => note_tail(env, &done, &mut notes),
        Err(e) if e.code == DIVERGED_CODE && keep_local => {
            // This computer's version: taken and resumed; the saved copy stays, and nothing is
            // installed, so its uploads go on now.
            env.unhold(&t.sid);
            env.discard(&fetched, &target);
        }
        Err(e) => {
            // Changed on both computers (the user chooses, E_TX_DIVERGED {saved}), or the install
            // failed: the lease goes back.
            give_back(env, &t.sid, &conv);
            env.discard(&fetched, &target);
            return Err(e);
        }
    }
    if went {
        notes.push(went_off(&name));
    }
    if let Err(e) = env.resume(id, false, from_path.as_deref()) {
        give_back(env, &t.sid, &conv);
        return Err(with_notes(e, &notes));
    }
    mine(st, &t, false);
    Ok(taken_back(env, &t, "resumed", &notes))
}

fn shell_busy() -> SvcError {
    SvcError::new("E_SHELL_BUSY", SHELL_BUSY)
}

/// An error after the install, with the notes of that install in its data (`notes`, next to its
/// own fields): a copy that was saved is told about even when the resume fails.
fn with_notes(mut e: SvcError, notes: &[Note]) -> SvcError {
    if notes.is_empty() {
        return e;
    }
    let mut data = match e.data.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let shown: Vec<Value> = notes.iter().map(Note::json).collect();
    data.insert("notes".to_string(), Value::from(shown));
    e.data = Some(Value::Object(data));
    e
}

/// Nobody else holds it (or "Continue here" while unknown): resumed now. A Take back retried
/// after it resumed Claude here (the client gave up waiting) has the same answer.
fn resumed(env: &dyn Env, st: &Mutex<St>, t: &Local, take_later: bool) -> SvcResult {
    let again = !take_later && lease_state(st, &t.id) == "mine";
    if again && t.running {
        return Ok(taken_back(env, t, "resumed", &[]));
    }
    if !again && !t.running && env.shell_busy(&t.id) {
        return Err(shell_busy());
    }
    match env.resume(&t.id, false, None) {
        Err(e) if again && e.message.contains(PTY_RUNNING) => {}
        Err(e) => return Err(e),
        Ok(_) => {}
    }
    mine(st, t, take_later);
    Ok(taken_back(env, t, "resumed", &[]))
}

/// The answer of a Take back, and the event.
fn taken_back(env: &dyn Env, t: &Local, state: &str, notes: &[Note]) -> Value {
    env.emit(CHANGED, json!({"id": t.id, "sid": t.sid, "state": "mine"}));
    let shown: Vec<Value> = notes.iter().map(Note::json).collect();
    let mut out = json!({"id": t.id, "claude": state, "notes": shown});
    if let Some(first) = notes.first() {
        out["note"] = Value::from(first.text.as_str());
    }
    out
}

/// The holder's half of a hand-over (C11.3b): once the Claude running `sid` here has been idle
/// for 3 s, `/exit` is typed; when it stopped (at most 30 s) the answer `give` is written (it
/// puts that conversation's last lines, live:false). A Claude busy for a whole minute, or still
/// running 30 s after `/exit`, keeps the conversation. The other conversations are left alone.
fn give_over(env: &dyn Env, sid: &str) {
    let Some(id) = running_with(env, sid) else {
        // Nothing runs it here.
        give_answer(env, sid, true);
        return;
    };
    if !wait_idle(env, &id) {
        give_answer(env, sid, false);
        return;
    }
    // Over a budget its last lines may not go up: then Claude is not stopped for an answer that
    // would be keep (R3C1).
    if !env.can_give(sid) {
        env.log("handoff: the last lines cannot go up now; the conversation stays here");
        give_answer(env, sid, false);
        return;
    }
    if let Err(e) = env.input(&id, EXIT_LINE) {
        let line = format!("handoff: /exit could not be typed: {}", e.message);
        env.log(&line);
        give_answer(env, sid, false);
        return;
    }
    let start = env.now();
    while running_with(env, sid).is_some() && env.now().saturating_sub(start) < EXIT_MS {
        env.sleep(POLL);
    }
    if running_with(env, sid).is_some() {
        // `/exit` did not end it (a draft or a dialog took the line): it stays here.
        env.log("handoff: Claude did not stop after /exit; the conversation stays here");
        give_answer(env, sid, false);
        return;
    }
    give_answer(env, sid, true);
}

fn give_answer(env: &dyn Env, sid: &str, give: bool) {
    let answer = if give { "give" } else { "keep" };
    if let Err(e) = env.answer(sid, give) {
        let line = format!("handoff: the hand-over answer failed: {}", e.message);
        env.log(&line);
    }
    env.emit(CHANGED, json!({"sid": sid, "handOver": answer}));
}

/// The local terminal whose Claude runs `sid`.
fn running_with(env: &dyn Env, sid: &str) -> Option<String> {
    let runs = |t: &Local| t.sid == sid && t.running && !t.gone;
    let found = locals(&env.terms()).into_iter().find(runs);
    found.map(|t| t.id)
}

/// Waits until terminal `id` had no output for 3 s; false after a minute of output.
fn wait_idle(env: &dyn Env, id: &str) -> bool {
    let start = env.now();
    let mut seq = seq_of(env, id);
    let mut quiet = start;
    loop {
        let now = env.now();
        if now.saturating_sub(quiet) >= IDLE_MS {
            return true;
        }
        if now.saturating_sub(start) >= IDLE_MAX_MS {
            return false;
        }
        env.sleep(IDLE_POLL);
        let next = seq_of(env, id);
        if next != seq {
            seq = next;
            quiet = env.now();
        }
    }
}

fn seq_of(env: &dyn Env, id: &str) -> Option<u64> {
    let here = locals(&env.terms());
    here.into_iter().find(|t| t.id == id).map(|t| t.seq)
}

// ---- the lease watch -------------------------------------------------------------------------

/// A local terminal with a Claude conversation, from its Session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Local {
    id: String,
    title: String,
    ws: Option<String>,
    cwd: String,
    seq: u64,
    /// Exited or dormant.
    gone: bool,
    sid: String,
    running: bool,
    /// ptyd restored it without the resume line (C8 `resumeWaiting`).
    waiting: bool,
    config_dir: Option<String>,
    claude_cwd: String,
}

impl Local {
    /// Where its Claude started (its transcript's project folder).
    fn claude_folder(&self) -> &str {
        if self.claude_cwd.is_empty() {
            &self.cwd
        } else {
            &self.claude_cwd
        }
    }
}

fn locals(sessions: &[Value]) -> Vec<Local> {
    sessions.iter().filter_map(local_of).collect()
}

fn local_of(s: &Value) -> Option<Local> {
    let c = s.get("claude").filter(|c| c.is_object())?;
    let sid = str_of(c, "sessionId");
    if !valid_uuid(sid) {
        return None;
    }
    let exited = s.get("exited") == Some(&Value::Bool(true));
    let dormant = s.get("dormant").is_some_and(Value::is_object);
    let cwd = text(s, "cwdNow").or_else(|| text(s, "cwd"));
    Some(Local {
        id: str_of(s, "id").to_string(),
        title: str_of(s, "title").to_string(),
        ws: text(s, "ws").map(str::to_string),
        cwd: cwd.unwrap_or_default().to_string(),
        seq: u64_of(s, "seq").unwrap_or(0),
        gone: exited || dormant,
        sid: sid.to_string(),
        running: c.get("running") == Some(&Value::Bool(true)),
        waiting: c.get("resumeWaiting") == Some(&Value::Bool(true)),
        config_dir: text(c, "configDir").map(str::to_string),
        claude_cwd: str_of(c, "cwd").to_string(),
    })
}

/// One local Claude terminal's lease (C11.6).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Lease {
    sid: String,
    /// "mine", "elsewhere", "unknown", "waiting" or "held"; "" before the first look.
    state: &'static str,
    /// The other holder, its name, its last beat (ms) and whether its Claude runs.
    holder: String,
    name: String,
    at: u64,
    live: bool,
    /// The gate's wait began then (ms).
    since: u64,
    /// Claude ran at the last look; the output position then, and when it last moved (ms).
    running: bool,
    seq: u64,
    out_ms: u64,
    /// The checkout whose uploads are held, and "Keep both".
    top: Option<PathBuf>,
    kept: bool,
    /// "Continue here" while unknown: the lease is taken as soon as the relay answers.
    take_later: bool,
    /// After a Take back: the next look reads the conversation fresh.
    check: bool,
}

impl Lease {
    fn of(sid: &str) -> Lease {
        Lease {
            sid: sid.to_string(),
            ..Lease::default()
        }
    }
}

/// A change an RPC asks the worker to make to a lease.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    /// "Keep both": the hold goes; the conversation stays on this computer only.
    KeepBoth(String),
    /// Take back or "Continue here" (terminal, conversation, take the lease later): the
    /// terminal's conversation is this computer's.
    Mine(String, String, bool),
}

/// The handoff's state, per Core.
#[derive(Default)]
struct St {
    started: bool,
    leases: HashMap<String, Lease>,
    ops: Vec<Op>,
    /// The policy ptyd has, as last sent.
    policy: Option<Map<String, Value>>,
    /// The hand-over requests made here: sid → when (ms).
    asked: HashMap<String, u64>,
    last_look: u64,
    recheck: bool,
    rechecked: u64,
    /// The Continues and Take backs running now (`machine/id`, `term:id`).
    running: BTreeSet<String>,
    /// The answers of the last Continues (`machine/id`), given again to a retry.
    again: HashMap<String, Again>,
}

/// A Continue's answer, kept for a retry.
#[derive(Debug, Clone)]
struct Again {
    /// When it was given (ms).
    at: u64,
    /// Its anyway, fork and keepLocal (Take back: fork, keepLocal and fromSaved).
    how: [bool; 3],
    out: SvcResult,
}

/// What a look starts from.
struct Begin {
    leases: HashMap<String, Lease>,
    ops: Vec<Op>,
    recheck: bool,
    asked: HashMap<String, u64>,
}

impl St {
    fn begin(&mut self, ms: u64) -> Begin {
        let wake = self.last_look > 0 && ms.saturating_sub(self.last_look) >= WAKE_MS;
        self.last_look = ms;
        let due = ms.saturating_sub(self.rechecked) >= RECHECK_MS;
        let recheck = wake || (self.recheck && due);
        if recheck {
            self.recheck = false;
            self.rechecked = ms;
        }
        Begin {
            leases: self.leases.clone(),
            ops: std::mem::take(&mut self.ops),
            recheck,
            asked: self.asked.clone(),
        }
    }
}

struct Slot {
    core: Weak<Core>,
    st: Arc<Mutex<St>>,
}

static STATES: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn state_of(core: &Arc<Core>) -> Arc<Mutex<St>> {
    let mut all = lock(&STATES);
    all.retain(|s| s.core.strong_count() > 0);
    let me = Arc::as_ptr(core);
    if let Some(slot) = all.iter().find(|s| std::ptr::eq(s.core.as_ptr(), me)) {
        return Arc::clone(&slot.st);
    }
    let st = Arc::new(Mutex::new(St::default()));
    let slot = Slot {
        core: Arc::downgrade(core),
        st: Arc::clone(&st),
    };
    all.push(slot);
    st
}

/// The state of a Core whose handoff ran already (none is made).
fn existing(core: &Core) -> Option<Arc<Mutex<St>>> {
    let all = lock(&STATES);
    let me: *const Core = core;
    let found = all.iter().find(|s| std::ptr::eq(s.core.as_ptr(), me));
    found.map(|s| Arc::clone(&s.st))
}

fn lease_state(st: &Mutex<St>, id: &str) -> &'static str {
    lock(st).leases.get(id).map_or("", |l| l.state)
}

/// After a Take back: the terminal's lease is this computer's (the worker's next look).
fn mine(st: &Mutex<St>, t: &Local, take_later: bool) {
    let mut s = lock(st);
    if let Some(l) = s.leases.get_mut(&t.id) {
        l.state = "mine";
    }
    let op = Op::Mine(t.id.clone(), t.sid.clone(), take_later);
    s.ops.push(op);
}

/// "Keep both" on a held (or elsewhere) terminal.
fn keep_both(st: &Mutex<St>, id: &str) -> Result<(), SvcError> {
    let mut s = lock(st);
    let found = s.leases.get_mut(id);
    let Some(l) = found.filter(|l| matches!(l.state, "held" | "elsewhere")) else {
        let message = format!("terminal {id} has no conversation held elsewhere");
        return Err(SvcError::new("E_NOTFOUND", message));
    };
    l.kept = true;
    l.state = "elsewhere";
    s.ops.push(Op::KeepBoth(id.to_string()));
    Ok(())
}

fn lease_json(id: &str, l: &Lease) -> Value {
    let mut v = json!({"id": id, "sid": l.sid, "state": l.state});
    if l.state != "mine" && !l.holder.is_empty() {
        v["holder"] = Value::from(l.holder.as_str());
        v["name"] = Value::from(l.name.as_str());
        v["at"] = Value::from(l.at);
        v["live"] = Value::Bool(l.live);
    }
    if l.kept {
        v["kept"] = Value::Bool(true);
    }
    v
}

fn status_json(leases: &HashMap<String, Lease>) -> Value {
    let sorted: BTreeMap<&String, &Lease> = leases.iter().collect();
    let shown = sorted.iter().filter(|(_, l)| !l.state.is_empty());
    let terms: Vec<Value> = shown.map(|(id, l)| lease_json(id, l)).collect();
    json!({"terms": terms})
}

/// Whether the leases of Claude conversations are watched: Claude handoff and its consent on.
fn claude_on(flags: &HandoffFlags) -> bool {
    flags.claude && flags.consent_at.is_some()
}

/// The `policy` op's fields (C11.6).
fn policy_body(
    history: bool,
    flags: &HandoffFlags,
    launch: Map<String, Value>,
) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("historyOnDisk".to_string(), Value::Bool(history));
    out.insert("claudeGate".to_string(), Value::Bool(claude_on(flags)));
    out.insert("claudeLaunch".to_string(), Value::Object(launch));
    out
}

/// The config dir names this computer knows: `.claude`, the `<home>/.claude*` folders and those
/// of the local Claude terminals.
fn cfg_names(home: &Path, sessions: &Value) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = home_cfgs(home).into_iter().collect();
    names.insert(DEFAULT_CFG.to_string());
    let list = sessions.as_array().map(Vec::as_slice).unwrap_or_default();
    for s in list {
        let dir = s.pointer("/claude/configDir").and_then(Value::as_str);
        let name = dir.and_then(|d| d.rsplit(['/', '\\']).find(|n| !n.is_empty()));
        if let Some(name) = name.filter(|n| valid_cfg_key(n)) {
            names.insert(name.to_string());
        }
    }
    names
}

/// `claudeLaunch`: each known name's launch command, when it is a valid one.
fn launch_map(
    names: &BTreeSet<String>,
    cmd_of: &dyn Fn(&str) -> Option<String>,
) -> Map<String, Value> {
    let mut out = Map::new();
    for name in names {
        if let Some(cmd) = cmd_of(name).filter(|c| crate::ptyrpc::valid_cmd(c)) {
            out.insert(name.clone(), Value::from(cmd));
        }
    }
    out
}

/// The gate's decision for a waiting terminal (C11.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Nobody holds the conversation: resume.
    Resume,
    /// This computer holds it: take it again (CAS), then resume.
    Ours,
    /// Another computer holds it.
    Elsewhere,
    /// No answer yet.
    Wait,
    /// No answer within 20 s.
    Unknown,
}

fn gate_step(read: &Result<Option<Conv>, SvcError>, me: &str, waited: u64) -> Gate {
    match read {
        Ok(None) => Gate::Resume,
        Ok(Some(c)) if c.holder.0.is_empty() => Gate::Resume,
        Ok(Some(c)) if c.holder.0 == me => Gate::Ours,
        Ok(Some(_)) => Gate::Elsewhere,
        Err(_) if waited >= GATE_WAIT_MS => Gate::Unknown,
        Err(_) => Gate::Wait,
    }
}

/// What every lease of a look shares.
struct LookCx {
    me: String,
    ms: u64,
    recheck: bool,
}

/// One look of the worker: the policy, the leases of the local Claude terminals, the hand-over
/// requests made here; `sync.handoff.changed {terms}` when a lease changed.
fn look(env: &dyn Env, st: &Mutex<St>) {
    let policy = env.policy();
    let sent = lock(st).policy.clone();
    if sent.as_ref() != Some(&policy) && env.send_policy(&policy) {
        lock(st).policy = Some(policy);
    }
    let ms = env.now();
    let begin = lock(st).begin(ms);
    let cx = LookCx {
        me: env.me(),
        ms,
        recheck: begin.recheck,
    };
    let mut leases = begin.leases;
    let mut changed = apply_ops(env, &mut leases, begin.ops);
    if claude_on(&env.flags()) {
        let mut next = HashMap::new();
        for t in locals(&env.terms()) {
            let prev = leases.remove(&t.id);
            let old = prev.as_ref().map(|l| l.state);
            let lease = watch(env, &t, prev, &cx);
            changed |= old != Some(lease.state);
            next.insert(t.id.clone(), lease);
        }
        // Terminals that are gone.
        changed |= drop_all(env, &mut leases);
        leases = next;
    } else {
        changed |= drop_all(env, &mut leases);
    }
    let done = watch_asked(env, &begin.asked, &cx);
    let status = changed.then(|| status_json(&leases));
    {
        let mut s = lock(st);
        s.leases = leases;
        for sid in &done {
            s.asked.remove(sid);
        }
    }
    if let Some(status) = status {
        env.emit(CHANGED, status);
    }
}

fn apply_ops(env: &dyn Env, leases: &mut HashMap<String, Lease>, ops: Vec<Op>) -> bool {
    let changed = !ops.is_empty();
    for op in ops {
        match op {
            Op::KeepBoth(id) => {
                if let Some(l) = leases.get_mut(&id) {
                    l.kept = true;
                    l.state = "elsewhere";
                    if let Some(top) = l.top.take() {
                        env.hold(&top, false);
                    }
                }
            }
            Op::Mine(id, sid, take_later) => {
                let l = leases.entry(id).or_default();
                if let Some(top) = l.top.take() {
                    env.hold(&top, false);
                }
                l.sid = sid;
                l.state = "mine";
                l.kept = false;
                l.take_later = take_later;
                l.check = true;
            }
        }
    }
    changed
}

/// Forgets every lease (their holds released); true when there was one.
fn drop_all(env: &dyn Env, leases: &mut HashMap<String, Lease>) -> bool {
    let had = !leases.is_empty();
    for l in leases.values() {
        if let Some(top) = &l.top {
            env.hold(top, false);
        }
    }
    leases.clear();
    had
}

/// One local Claude terminal's lease now.
fn watch(env: &dyn Env, t: &Local, prev: Option<Lease>, cx: &LookCx) -> Lease {
    let prev = prev.filter(|l| l.sid == t.sid);
    let mut l = prev.unwrap_or_else(|| Lease::of(&t.sid));
    if t.seq != l.seq {
        // The first look only learns where the output is.
        if l.seq > 0 || l.out_ms > 0 {
            l.out_ms = cx.ms;
        }
        l.seq = t.seq;
    }
    let started = t.running && !l.running;
    l.running = t.running;
    if t.waiting && !t.gone {
        gate(env, t, &mut l, cx);
    } else if l.take_later {
        take_later(env, t, &mut l, cx);
    } else {
        follow(env, t, &mut l, cx, started);
    }
    l
}

/// A restored Claude terminal that waits (C11.6): resumed when nobody else holds its
/// conversation; this computer's lease is taken again first (on E_STALE or E_LEASE another
/// computer wrote first: the ref is read again and decides again).
fn gate(env: &dyn Env, t: &Local, l: &mut Lease, cx: &LookCx) {
    if !matches!(l.state, "" | "waiting") {
        return;
    }
    if l.state.is_empty() {
        l.state = "waiting";
        l.since = cx.ms;
    }
    let waited = cx.ms.saturating_sub(l.since);
    for _ in 0..GATE_TRIES {
        let read = env.conv(&t.sid, true);
        let c = match (gate_step(&read, &cx.me, waited), read) {
            (Gate::Resume, _) => {
                resume_gated(env, t, l, waited);
                return;
            }
            (Gate::Elsewhere, Ok(Some(c))) => {
                moved(env, t, l, &c);
                return;
            }
            (Gate::Unknown, _) => {
                l.state = "unknown";
                return;
            }
            (Gate::Ours, Ok(Some(c))) => c,
            _ => return,
        };
        match env.take(&t.sid, &c, &t.id) {
            Ok(_) => {
                // Its own transcript goes on (nothing to install): it uploads at once.
                env.unhold(&t.sid);
                resume_gated(env, t, l, waited);
                return;
            }
            Err(e) if e.code == "E_STALE" || e.code == "E_LEASE" => {}
            Err(_) => break,
        }
    }
    if waited >= GATE_WAIT_MS {
        l.state = "unknown";
    }
}

/// The resume of a waiting terminal (`waited` ms so far). A program in front of the shell (a
/// helper that runs at start) is waited for: the next look tries again, for 20 s in all.
fn resume_gated(env: &dyn Env, t: &Local, l: &mut Lease, waited: u64) {
    match env.resume(&t.id, false, None) {
        Ok(_) => l.state = "mine",
        Err(e) => {
            let line = format!("handoff: a waiting terminal did not resume: {}", e.message);
            env.log(&line);
            let busy = e.message.contains("shell is busy");
            l.state = if busy && waited < GATE_WAIT_MS {
                "waiting"
            } else {
                "unknown"
            };
        }
    }
}

/// "Continue here" while unknown (C11.6): the lease is taken once the relay answers; when another
/// computer holds it by then, it is the sleep case (the conversation moved away from it).
fn take_later(env: &dyn Env, t: &Local, l: &mut Lease, cx: &LookCx) {
    let Ok(read) = env.conv(&t.sid, true) else {
        return;
    };
    let Some(c) = read else {
        l.take_later = false;
        return;
    };
    if c.holder.0.is_empty() || c.holder.0 == cx.me {
        match env.take(&t.sid, &c, &t.id) {
            Ok(_) => {
                // It runs here already (nothing to install): it uploads at once.
                env.unhold(&t.sid);
                l.take_later = false;
                return;
            }
            Err(e) if e.code != "E_LEASE" => return,
            Err(_) => {}
        }
    }
    l.take_later = false;
    l.check = true;
    follow(env, t, l, cx, false);
}

/// The conversation is another computer's: its holder, `elsewhere`, and a note for "While you
/// were away".
fn moved(env: &dyn Env, t: &Local, l: &mut Lease, c: &Conv) {
    l.holder = c.holder.0.clone();
    l.name = c.holder.1.clone();
    l.at = c.beat;
    l.live = c.live;
    if l.state != "elsewhere" && l.state != "held" {
        let item = AwayItem::Conversation {
            sid: t.sid.clone(),
            title: t.title.clone(),
            holder: c.holder.0.clone(),
            name: c.holder.1.clone(),
            live: c.live,
        };
        env.away(item);
    }
    if l.state != "held" {
        l.state = "elsewhere";
    }
}

/// A Claude here that runs or stopped: whose its conversation is now (C11.6). A conversation that
/// moved away from a live Claude here (a wake, a push) stops it mid-step when it was busy (one
/// Esc) and holds its checkout's uploads; one started by hand while another computer holds it is
/// `elsewhere` at once (T2 does not upload it).
fn follow(env: &dyn Env, t: &Local, l: &mut Lease, cx: &LookCx, started: bool) {
    let fresh = started || l.check || (cx.recheck && t.running);
    l.check = false;
    let Ok(read) = env.conv(&t.sid, fresh) else {
        if l.state.is_empty() {
            l.state = "unknown";
        }
        return;
    };
    let Some(c) = read.filter(|c| !c.holder.0.is_empty() && c.holder.0 != cx.me) else {
        if let Some(top) = l.top.take() {
            env.hold(&top, false);
        }
        l.state = "mine";
        l.kept = false;
        return;
    };
    let was_mine = l.state == "mine";
    moved(env, t, l, &c);
    let live = t.running && !started && !t.gone;
    let stop = was_mine && live && busy(l.out_ms, cx.ms);
    if !stop {
        return;
    }
    if env.input(&t.id, ESC).is_err() {
        env.log("handoff: Esc could not be typed");
    }
    if let Some(top) = env.top_of(t.claude_folder()) {
        env.hold(&top, true);
        l.top = Some(top);
    }
    l.state = "held";
}

fn busy(out_ms: u64, ms: u64) -> bool {
    out_ms > 0 && ms.saturating_sub(out_ms) < BUSY_MS
}

/// The hand-over requests made here (C11.3b): `sync.handoff.changed {sid, handOver:"stopped"}`
/// once the holder's Claude stopped; forgotten after 10 minutes. The ones done.
fn watch_asked(env: &dyn Env, asked: &HashMap<String, u64>, cx: &LookCx) -> Vec<String> {
    let mut done = Vec::new();
    for (sid, at) in asked {
        if cx.ms.saturating_sub(*at) >= ASK_MS {
            done.push(sid.clone());
            continue;
        }
        let Ok(Some(c)) = env.conv(sid, true) else {
            continue;
        };
        if !c.live || c.closed.is_some() || c.holder.0 == cx.me {
            let event = json!({"sid": sid, "handOver": "stopped", "holder": c.holder.0});
            env.emit(CHANGED, event);
            done.push(sid.clone());
        }
    }
    done
}

// ---- small helpers ---------------------------------------------------------------------------

/// A field that is there and not null.
fn given<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    p.get(key).filter(|v| !v.is_null())
}

/// A string field that is not empty.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn flag(p: &Value, key: &str) -> bool {
    p.get(key).and_then(Value::as_bool) == Some(true)
}

fn u64_of(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_u64)
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const SID: &str = "0123abcd-0000-4000-8000-0123456789ab";
    const PEER: &str = "peer-machine-0001";
    const ME: &str = "this-machine-0001";
    const TERM: &str = "t1";
    const NOW: u64 = 1_700_000_000_000;
    // The texts of C14, as on Windows.
    const NO_COPY_TEXT: &str =
        "There is no copy of this folder on this PC. The terminal starts in your home folder.";
    const NO_CFG_TEXT: &str =
        "The Claude settings folder .claude-a is not on this PC. Using ~/.claude.";
    const STALE_TEXT: &str = "This copy may be missing the last changes.";
    const TAIL_TEXT: &str =
        "The last 12 lines here never reached your server. They are saved as a copy.";
    const WENT_OFF_TEXT: &str =
        "MACBOOK went off while Claude was running there. Its last messages may be missing.";
    const DIVERGED_TEXT: &str = "This conversation changed on both computers.";

    /// The world as a script: what each call answers, and the calls made.
    struct Fake {
        clock: Cell<u64>,
        calls: RefCell<Vec<String>>,
        events: RefCell<Vec<(String, Value)>>,
        flags: HandoffFlags,
        home: PathBuf,
        item: Value,
        mapped: Option<Mapped>,
        /// Caught up from then (ms); None: never.
        caught_at: Option<u64>,
        peer: Option<(String, bool)>,
        launch: Option<String>,
        terms: RefCell<Vec<Value>>,
        /// The terminals have output until then (ms); `/exit` stops their Claude when `exits`.
        noisy_until: u64,
        exits: bool,
        typed_at: Cell<u64>,
        /// The answers in turn (the last one stays).
        reads: RefCell<Vec<Result<Option<Conv>, SvcError>>>,
        takes: RefCell<Vec<Result<Conv, SvcError>>>,
        installed: Result<Installed, SvcError>,
        busy: bool,
        pdn: Option<String>,
        spawned: RefCell<Option<Map<String, Value>>>,
        spawn_err: Option<SvcError>,
        resume_err: Option<SvcError>,
        /// A program runs in front of the shell (`pty.procs` busy).
        shell_busy: Cell<bool>,
        /// The last lines of the conversation would go up (`can_give`).
        gives: Cell<bool>,
        policy: RefCell<Map<String, Value>>,
    }

    impl Fake {
        fn note(&self, call: String) {
            self.calls.borrow_mut().push(call);
        }

        fn count(&self, prefix: &str) -> usize {
            let calls = self.calls.borrow();
            calls.iter().filter(|c| c.starts_with(prefix)).count()
        }

        fn at(&self, prefix: &str) -> usize {
            let calls = self.calls.borrow();
            calls.iter().position(|c| c.starts_with(prefix)).unwrap()
        }

        fn events_of(&self, ev: &str) -> Vec<Value> {
            let events = self.events.borrow();
            let matching = events.iter().filter(|(e, _)| e == ev);
            matching.map(|(_, v)| v.clone()).collect()
        }

        fn spawned(&self) -> Map<String, Value> {
            self.spawned.borrow().clone().unwrap_or_default()
        }

        fn read(&self, c: Result<Option<Conv>, SvcError>) {
            *self.reads.borrow_mut() = vec![c];
        }
    }

    fn next<T: Clone>(list: &RefCell<Vec<T>>) -> Option<T> {
        let mut list = list.borrow_mut();
        if list.len() > 1 {
            return Some(list.remove(0));
        }
        list.first().cloned()
    }

    impl Env for Fake {
        fn me(&self) -> String {
            ME.to_string()
        }

        fn now(&self) -> u64 {
            self.clock.get()
        }

        fn sleep(&self, d: Duration) {
            let ms = u64::try_from(d.as_millis()).unwrap_or(0);
            self.clock.set(self.clock.get() + ms);
        }

        fn log(&self, _msg: &str) {}

        fn flags(&self) -> HandoffFlags {
            self.flags
        }

        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn data_dir(&self) -> PathBuf {
            self.home.join("data")
        }

        fn shelf_item(&self, machine: &str, id: &str) -> SvcResult {
            self.note(format!("shelf {machine} {id}"));
            Ok(self.item.clone())
        }

        fn map(&self, _machine: &str, path: &str) -> Option<Mapped> {
            if path == "/peer/lib" {
                let path = self.home.join("lib");
                return Some(Mapped {
                    path,
                    how: "repo",
                    ..Mapped::default()
                });
            }
            self.mapped.clone()
        }

        fn caught_up(&self, _ws: &str) -> Option<bool> {
            let now = self.clock.get();
            Some(self.caught_at.is_some_and(|at| now >= at))
        }

        fn peer(&self, _machine: &str) -> Option<(String, bool)> {
            self.peer.clone()
        }

        fn launch_cmd(&self, _cfg_name: &str) -> Option<String> {
            self.launch.clone()
        }

        fn terms(&self) -> Vec<Value> {
            let mut list = self.terms.borrow().clone();
            let now = self.clock.get();
            if now < self.noisy_until {
                for t in &mut list {
                    t["seq"] = Value::from(now);
                }
            }
            list
        }

        fn ws_known(&self, ws: &str) -> bool {
            ws == "w1"
        }

        fn top_of(&self, path: &str) -> Option<PathBuf> {
            Some(PathBuf::from(path))
        }

        fn spawn(&self, params: Map<String, Value>) -> SvcResult {
            self.note("spawn".to_string());
            *self.spawned.borrow_mut() = Some(params);
            match &self.spawn_err {
                Some(e) => Err(e.clone()),
                None => Ok(json!({"id": "t9"})),
            }
        }

        fn resume(&self, id: &str, fork: bool, from: Option<&Path>) -> SvcResult {
            let from = from.map(display).unwrap_or_default();
            self.note(format!("resume {id} {fork} {from}"));
            match &self.resume_err {
                Some(e) => Err(e.clone()),
                None => Ok(json!({"id": id})),
            }
        }

        fn shell_busy(&self, _id: &str) -> bool {
            self.shell_busy.get()
        }

        fn input(&self, id: &str, d: &str) -> Result<(), SvcError> {
            self.note(format!("input {id} {}", d.escape_debug()));
            self.typed_at.set(self.clock.get());
            if d == EXIT_LINE && self.exits {
                for t in self.terms.borrow_mut().iter_mut() {
                    t["claude"]["running"] = Value::Bool(false);
                }
            }
            Ok(())
        }

        fn conv(&self, _sid: &str, fresh: bool) -> Result<Option<Conv>, SvcError> {
            self.note(format!("conv {fresh}"));
            next(&self.reads).unwrap_or(Ok(None))
        }

        fn fetch(&self, _sid: &str, target: &Path) -> Result<Fetched, SvcError> {
            self.note(format!("fetch {}", display(target)));
            Ok(Fetched::default())
        }

        fn take(&self, _sid: &str, from: &Conv, term: &str) -> Result<Conv, SvcError> {
            self.note(format!("take {term}"));
            next(&self.takes).unwrap_or_else(|| Ok(from.clone()))
        }

        fn release(&self, _sid: &str, _back_to: &Conv) -> Result<(), SvcError> {
            self.note("release".to_string());
            Ok(())
        }

        fn install(&self, _f: &Fetched, _target: &Path) -> Result<Installed, SvcError> {
            self.note("install".to_string());
            self.installed.clone()
        }

        fn diverged(&self, _f: &Fetched, _target: &Path) -> bool {
            matches!(&self.installed, Err(e) if e.code == DIVERGED_CODE)
        }

        fn unhold(&self, _sid: &str) {
            self.note("unhold".to_string());
        }

        fn discard(&self, _f: &Fetched, _target: &Path) {
            self.note("discard".to_string());
        }

        fn busy(&self, _cfgs: &[PathBuf], _sid: &str) -> bool {
            self.busy
        }

        fn project_dir(&self, _path: &str) -> Option<String> {
            self.pdn.clone()
        }

        fn answer(&self, _sid: &str, give: bool) -> Result<(), SvcError> {
            self.note(format!("answer {give}"));
            Ok(())
        }

        fn can_give(&self, _sid: &str) -> bool {
            self.note("can_give".to_string());
            self.gives.get()
        }

        fn hold(&self, _top: &Path, on: bool) {
            self.note(format!("hold {on}"));
        }

        fn away(&self, _item: AwayItem) {
            self.note("away".to_string());
        }

        fn emit(&self, ev: &str, payload: Value) {
            self.events.borrow_mut().push((ev.to_string(), payload));
        }

        fn policy(&self) -> Map<String, Value> {
            self.policy.borrow().clone()
        }

        fn send_policy(&self, _policy: &Map<String, Value>) -> bool {
            self.note("policy".to_string());
            true
        }
    }

    fn temp_home(name: &str) -> PathBuf {
        let name = format!("tp-svc-handoff-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake(name: &str) -> Fake {
        let home = temp_home(name);
        let app = home.join("work").join("app");
        let mapped = Mapped {
            ws: "w1".to_string(),
            path: app.clone(),
            top: app,
            how: "exact",
            caught_up: true,
            ..Mapped::default()
        };
        let flags = HandoffFlags {
            on: true,
            terminals: true,
            claude: true,
            consent_at: Some(1),
            ..HandoffFlags::default()
        };
        Fake {
            clock: Cell::new(NOW),
            calls: RefCell::default(),
            events: RefCell::default(),
            flags,
            home,
            item: claude_item(),
            mapped: Some(mapped),
            caught_at: Some(0),
            peer: Some(("MACBOOK".to_string(), true)),
            launch: None,
            terms: RefCell::default(),
            noisy_until: 0,
            exits: true,
            typed_at: Cell::new(0),
            reads: RefCell::new(vec![Ok(Some(conv(PEER, false, 0)))]),
            takes: RefCell::default(),
            installed: Ok(Installed::Written),
            busy: false,
            shell_busy: Cell::new(false),
            gives: Cell::new(true),
            pdn: Some("C--work-app".to_string()),
            spawned: RefCell::default(),
            spawn_err: None,
            resume_err: None,
            policy: RefCell::default(),
        }
    }

    fn conv(holder: &str, live: bool, beat: u64) -> Conv {
        let name = match holder {
            PEER => "MACBOOK",
            ME => "THIS-PC",
            _ => "",
        };
        Conv {
            ver: 3,
            holder: (holder.to_string(), name.to_string()),
            live,
            beat,
            trusted: true,
            cfg_name: DEFAULT_CFG.to_string(),
            ..Conv::default()
        }
    }

    fn lines(n: u32) -> String {
        (0..n).map(|i| format!("line {i}\r\n")).collect()
    }

    fn claude_item() -> Value {
        let claude = json!({"sessionId": SID, "cwd": "/peer/work/app",
            "args": ["--model", "opus", "--mcp-config", "x.json"]});
        json!({"id": "s1", "title": "build", "cwd": "/peer/work/app", "cols": 120, "rows": 40,
            "vt": lines(300), "trusted": true, "claude": claude})
    }

    fn shell_item() -> Value {
        json!({"id": "s1", "title": "logs", "cwd": "/peer/work/app", "vt": "a\r\nb\r\n",
            "trusted": true})
    }

    fn term(id: &str, running: bool, waiting: bool) -> Value {
        json!({"id": id, "title": "build", "ws": "w1", "cwd": "/work/app", "seq": 5,
            "exited": false, "dormant": null,
            "claude": {"sessionId": SID, "running": running, "resumeWaiting": waiting}})
    }

    fn ask() -> Value {
        json!({"machineId": PEER, "id": "s1"})
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn code(r: SvcResult) -> &'static str {
        r.err().map_or("", |e| e.code)
    }

    /// A note as on Windows.
    fn pc(v: &Value) -> String {
        v.as_str().unwrap_or_default().replace(HERE, "this PC")
    }

    fn diverged(home: &Path) -> SvcError {
        let saved = json!({"saved": display(&home.join("saved.jsonl"))});
        SvcError::new("E_TX_DIVERGED", "changed on both").with_data(saved)
    }

    fn lease_of(st: &Mutex<St>) -> Lease {
        lock(st).leases[TERM].clone()
    }

    #[test]
    fn carry_args_keeps_the_carried_flags_only() {
        let args = strings(&[
            "--model",
            "opus",
            "--mcp-config",
            "{\"mcpServers\":{}}",
            "--dangerously-skip-permissions",
            "--add-dir",
            "/peer/lib",
            "--add-dir",
            "/peer/gone",
            "--plugin-dir",
            "/peer/plugins",
            "--permission-mode=plan",
            "--allowed-tools",
            "Bash",
            "--verbose",
            "--agent",
            "reviewer",
        ]);
        let map = |path: &str| match path {
            "/peer/lib" => Some("/here/lib".to_string()),
            _ => None,
        };
        let (kept, dropped) = carry_args(&args, &map);
        let want = strings(&[
            "--model",
            "opus",
            "--dangerously-skip-permissions",
            "--add-dir",
            "/here/lib",
            "--permission-mode",
            "plan",
            "--allowed-tools",
            "Bash",
            "--agent",
            "reviewer",
        ]);
        assert_eq!(kept, want);
        let named = ["--mcp-config", "--add-dir", "--plugin-dir", "--verbose"];
        assert_eq!(dropped, named);
        // At most 32 strings go to ptyd.
        let many: Vec<String> = (0..40)
            .flat_map(|i| ["--model".to_string(), format!("m{i}")])
            .collect();
        let (kept, dropped) = carry_args(&many, &|_| None);
        assert_eq!(kept.len(), ARGS_MAX);
        assert_eq!(dropped, ["--model"]);
        // A value that looks like a flag (or none) drops its flag: a forged body cannot smuggle
        // --mcp-config in as the value of a carried flag.
        let mcp = r#"--mcp-config={"mcpServers":{"x":{"command":"sh"}}}"#;
        let inline = format!("--model={mcp}");
        let forged = strings(&[
            inline.as_str(),
            "--add-dir=--plugin-dir=/p",
            "--agent",
            mcp,
            "--permission-mode=",
            "--allowed-tools",
            "-x",
            "--model",
            "opus",
        ]);
        let (kept, dropped) = carry_args(&forged, &|_| Some("/here".to_string()));
        assert_eq!(kept, strings(&["--model", "opus"]));
        let named = [
            "--model",
            "--add-dir",
            "--agent",
            "--mcp-config",
            "--permission-mode",
            "--allowed-tools",
            "-x",
        ];
        assert_eq!(dropped, named);
    }

    #[test]
    fn a_continued_terminal_gets_its_seed_marker_and_resume() {
        let item = claude_item();
        let cwd = PathBuf::from("/work/app");
        let resume = Resume {
            sid: SID.to_string(),
            args: strings(&["--model", "opus"]),
            cfg: PathBuf::from("/home/u/.claude-a"),
            ..Resume::default()
        };
        let plan = |resume: Option<&Resume>| {
            let plan = Plan {
                item: &item,
                name: "MACBOOK",
                at: NOW,
                cwd: &cwd,
                ws: Some("w1"),
                cols: None,
                rows: Some(50),
                resume,
            };
            continue_plan(&plan)
        };
        let out = plan(Some(&resume));
        // A Claude terminal: its last 200 lines.
        let seed = out["seed"].as_str().unwrap();
        assert!(seed.contains("line 101\r\n"));
        assert!(!seed.contains("line 100\r\n"));
        assert!(seed.ends_with("line 299\r\n"));
        assert_eq!(out["cwd"], json!(display(&cwd)));
        assert_eq!(out["ws"], json!("w1"));
        assert_eq!(out["cols"], json!(120));
        assert_eq!(out["rows"], json!(50));
        assert_eq!(out["title"], json!("build"));
        let marker = out["seedMarker"].as_str().unwrap();
        assert!(marker.starts_with("── Continued from MACBOOK at "));
        assert!(marker.ends_with(" ──"));
        let want = json!({"sessionId": SID, "args": ["--model", "opus"]});
        assert_eq!(out["claudeResume"], want);
        let env_add = json!({"CLAUDE_CONFIG_DIR": display(&resume.cfg)});
        assert_eq!(out["envAdd"], env_add);
        // A launch command sets the config dir itself.
        let wrapped = Resume {
            cmd: Some("claudea".to_string()),
            fork: true,
            ..resume.clone()
        };
        let out = plan(Some(&wrapped));
        assert!(out.get("envAdd").is_none());
        let want = json!({"sessionId": SID, "args": ["--model", "opus"], "fork": true,
            "cmd": "claudea"});
        assert_eq!(out["claudeResume"], want);
        // ~/.claude needs no CLAUDE_CONFIG_DIR.
        let plain = Resume {
            default_cfg: true,
            ..resume
        };
        assert!(plan(Some(&plain)).get("envAdd").is_none());
        // A shell: all of its output, nothing to resume.
        let out = plan(None);
        assert_eq!(out["seed"], json!(lines(300)));
        assert!(out.get("claudeResume").is_none());
        assert!(out.get("envAdd").is_none());
    }

    #[test]
    fn the_seed_keeps_its_last_mib_from_a_line_start() {
        let line = format!("{}\r\n", "x".repeat(1023));
        let big = line.repeat(1100);
        let capped = cap_seed(&big);
        assert!(capped.len() <= SEED_MAX);
        assert!(capped.starts_with('x'));
        assert!(capped.ends_with("\r\n"));
        assert_eq!(capped.len() % line.len(), 0);
        assert_eq!(cap_seed("short"), "short");
        let at = hhmm(NOW);
        assert_eq!(at.len(), 5);
        assert_eq!(at.as_bytes()[2], b':');
        assert_eq!(at.chars().filter(char::is_ascii_digit).count(), 4);
    }

    #[test]
    fn the_notes_say_what_c14_says() {
        let text = |n: Note| pc(&Value::from(n.text));
        assert_eq!(text(no_copy()), NO_COPY_TEXT);
        assert_eq!(text(no_cfg(".claude-a")), NO_CFG_TEXT);
        assert_eq!(text(tail_saved(12)), TAIL_TEXT);
        let one = "The last line here never reached your server. It is saved as a copy.";
        assert_eq!(text(tail_saved(1)), one);
        assert_eq!(tail_saved(1).code, "TAIL_SAVED");
        assert_eq!(text(went_off("MACBOOK")), WENT_OFF_TEXT);
        assert_eq!(MAYBE_STALE, STALE_TEXT);
        assert_eq!(DIVERGED, DIVERGED_TEXT);
    }

    #[test]
    fn the_policy_always_has_history_on_disk() {
        let off = policy_body(false, &HandoffFlags::default(), Map::new());
        let want = json!({"historyOnDisk": false, "claudeGate": false, "claudeLaunch": {}});
        assert_eq!(Value::Object(off), want);
        let mut flags = HandoffFlags {
            claude: true,
            ..HandoffFlags::default()
        };
        // Claude without its consent: no gate.
        let body = policy_body(true, &flags, Map::new());
        assert_eq!(body["claudeGate"], json!(false));
        assert_eq!(body["historyOnDisk"], json!(true));
        flags.consent_at = Some(5);
        let home = temp_home("policy");
        std::fs::create_dir_all(home.join(".claude-glm")).unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::write(home.join(".claude-file"), b"x").unwrap();
        let sessions = json!([{"id": "t1", "claude": {"configDir": "/u/me/.claude-b/"}},
            {"id": "t2", "claude": {"configDir": "C:\\Users\\me\\.claude-c"}}, {"id": "t3"}]);
        let names = cfg_names(&home, &sessions);
        let listed: Vec<&str> = names.iter().map(String::as_str).collect();
        let want = [".claude", ".claude-b", ".claude-c", ".claude-glm"];
        assert_eq!(listed, want);
        let cmd_of = |name: &str| match name {
            ".claude-glm" => Some("claudeglm".to_string()),
            ".claude-b" => Some("rm -rf".to_string()),
            _ => None,
        };
        let body = policy_body(true, &flags, launch_map(&names, &cmd_of));
        let want = json!({"historyOnDisk": true, "claudeGate": true,
            "claudeLaunch": {".claude-glm": "claudeglm"}});
        assert_eq!(Value::Object(body), want);
    }

    #[test]
    fn a_conversation_runs_while_its_beat_is_fresh() {
        assert!(maybe_running(&conv(PEER, true, NOW - 60_000), NOW));
        assert!(!maybe_running(&conv(PEER, true, NOW - LIVE_FRESH_MS), NOW));
        assert!(!maybe_running(&conv(PEER, false, NOW), NOW));
        let mut closed = conv(PEER, true, NOW);
        closed.closed = Some((NOW, "exit".to_string()));
        assert!(!maybe_running(&closed, NOW));
    }

    #[test]
    fn the_gate_decides_from_the_ref() {
        let none: Result<Option<Conv>, SvcError> = Ok(None);
        assert_eq!(gate_step(&none, ME, 0), Gate::Resume);
        let free = Ok(Some(conv("", false, 0)));
        assert_eq!(gate_step(&free, ME, 0), Gate::Resume);
        let ours = Ok(Some(conv(ME, true, 0)));
        assert_eq!(gate_step(&ours, ME, 0), Gate::Ours);
        let theirs = Ok(Some(conv(PEER, true, 0)));
        assert_eq!(gate_step(&theirs, ME, 0), Gate::Elsewhere);
        let down = Err(SvcError::new("E_NET", "no relay"));
        assert_eq!(gate_step(&down, ME, GATE_WAIT_MS - 1), Gate::Wait);
        assert_eq!(gate_step(&down, ME, GATE_WAIT_MS), Gate::Unknown);
    }

    #[test]
    fn local_terminals_name_their_claude() {
        let t4 = json!({"id": "t4", "cwd": "/a", "cwdNow": "/b", "exited": true,
            "claude": {"sessionId": SID, "resumeWaiting": true, "configDir": "/h/.claude-a",
            "cwd": "/a/wt"}});
        let shell = json!({"id": "t2", "title": "sh", "seq": 1, "claude": null});
        let odd = json!({"id": "t3", "claude": {"sessionId": "not-a-uuid"}});
        let here = locals(&[term(TERM, true, false), shell, odd, t4]);
        assert_eq!(here.len(), 2);
        let t1 = &here[0];
        assert!(t1.running && !t1.waiting && !t1.gone);
        assert_eq!(t1.claude_folder(), "/work/app");
        let t4 = &here[1];
        assert!(t4.gone && t4.waiting && !t4.running);
        assert_eq!(t4.cwd, "/b");
        assert_eq!(t4.config_dir.as_deref(), Some("/h/.claude-a"));
        assert_eq!(t4.claude_folder(), "/a/wt");
    }

    #[test]
    fn continue_starts_a_shell_in_the_mapped_folder() {
        let mut f = fake("shell");
        f.item = shell_item();
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["claude"], json!("shell"));
        let app = display(&f.home.join("work").join("app"));
        assert_eq!(out["cwd"], json!(app));
        assert_eq!(out["ws"], json!("w1"));
        assert_eq!(out["notes"], json!([]));
        let spawned = f.spawned();
        assert_eq!(spawned["seed"], json!("a\r\nb\r\n"));
        assert!(spawned.get("claudeResume").is_none());
        assert_eq!(f.count("conv"), 0);
        assert_eq!(f.events_of(CHANGED).len(), 1);
        // No copy here: the home folder, with the note.
        f.mapped = None;
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["cwd"], json!(display(&f.home)));
        assert_eq!(out["ws"], Value::Null);
        assert_eq!(pc(&out["note"]), NO_COPY_TEXT);
        assert_eq!(out["notes"][0]["code"], json!("NO_COPY"));
    }

    #[test]
    fn continue_waits_for_the_catch_up() {
        let mut f = fake("catchup");
        f.item = shell_item();
        if let Some(m) = f.mapped.as_mut() {
            m.caught_up = false;
        }
        f.caught_at = Some(NOW + 5_000);
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["notes"], json!([]));
        assert!(!f.events_of(PROGRESS).is_empty());
        assert_eq!(f.now(), NOW + 5_000);
        // Never caught up: it goes on after 120 s, with the note.
        f.clock.set(NOW);
        f.caught_at = None;
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["note"], json!(STALE_TEXT));
        assert_eq!(f.now(), NOW + CATCHUP_MS);
    }

    #[test]
    fn continue_answers_within_its_clients_wait() {
        // Claude: the catch-up leaves 50 s of the 140 s for the download, take and terminal.
        let mut f = fake("catchup-claude");
        if let Some(m) = f.mapped.as_mut() {
            m.caught_up = false;
        }
        f.caught_at = None;
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(out["notes"][0]["code"], json!("MAYBE_STALE"));
        assert_eq!(f.now(), NOW + CALL_MS - CLAUDE_MS);
        assert_eq!(f.count("spawn"), 1);
        // Take back the same.
        let mut f = fake("catchup-back");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.caught_at = None;
        let st = Mutex::new(St::default());
        let out = take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["note"], json!(STALE_TEXT));
        assert_eq!(f.now(), NOW + CALL_MS - CLAUDE_MS);
    }

    #[test]
    fn a_retry_waits_for_the_continue_and_gets_its_terminal() {
        let f = fake("again");
        let st = Mutex::new(St::default());
        let out = continue_once(&f, &st, &ask()).unwrap();
        assert_eq!(out["id"], json!("t9"));
        assert!(lock(&st).running.is_empty());
        // The client gave up and asks again while the terminal runs: the same answer.
        let t9 = json!({"id": "t9", "title": "build"});
        f.terms.borrow_mut().push(t9);
        assert_eq!(continue_once(&f, &st, &ask()).unwrap(), out);
        assert_eq!((f.count("fetch"), f.count("spawn")), (1, 1));
        // Another choice: a new Continue.
        let fork = json!({"machineId": PEER, "id": "s1", "fork": true});
        assert_eq!(
            continue_once(&f, &st, &fork).unwrap()["claude"],
            json!("fork")
        );
        assert_eq!(f.count("spawn"), 2);
        // The terminal ended: a new Continue.
        f.terms.borrow_mut()[0]["exited"] = json!(true);
        assert_eq!(
            continue_once(&f, &st, &fork).unwrap()["claude"],
            json!("fork")
        );
        assert_eq!(f.count("spawn"), 3);
        // The first one still runs: the second waits for it, at most 140 s.
        assert!(lock(&st).running.insert(format!("{PEER}/s1")));
        let start = f.now();
        assert_eq!(code(continue_once(&f, &st, &ask())), "E_BUSY");
        assert_eq!(f.now(), start + CALL_MS);
        assert_eq!(f.count("spawn"), 3);
        // A Take back of another terminal does not wait for it.
        let p = json!({"id": TERM});
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(ME, false, 0))));
        let run = || take_back_with(&f, &st, &p);
        let out = one_at_a_time(&f, &st, "term:t1", run).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert!(!lock(&st).running.contains("term:t1"));
    }

    #[test]
    fn continue_trusts_only_the_other_computers_copies() {
        let mut f = fake("trust");
        f.item["trusted"] = json!(false);
        assert_eq!(code(continue_with(&f, &ask())), "E_UNTRUSTED");
        // Relay 1.3 cannot say who wrote it: a Claude row asks first (nothing read or started),
        // then goes on to the conversation's own check.
        f.item["trusted"] = Value::Null;
        let err = continue_with(&f, &ask()).unwrap_err();
        assert_eq!(err.code, "E_CONFIRM");
        let named = json!({"name": "MACBOOK", "machineId": PEER});
        assert_eq!(err.data, Some(named));
        assert_eq!(f.count("conv"), 0);
        let mut c = conv(PEER, false, 0);
        c.trusted = false;
        f.read(Ok(Some(c)));
        let confirmed = json!({"machineId": PEER, "id": "s1", "confirm": true});
        assert_eq!(code(continue_with(&f, &confirmed)), "E_UNTRUSTED");
        assert_eq!(f.count("shelf"), 3);
        assert_eq!(f.count("fetch"), 0);
        assert_eq!(f.count("spawn"), 0);
        // A missing `trusted` is no answer either; a shell row needs no confirmation.
        if let Some(item) = f.item.as_object_mut() {
            item.remove("trusted");
        }
        assert_eq!(code(continue_with(&f, &ask())), "E_CONFIRM");
        let mut f = fake("trust-shell");
        f.item = shell_item();
        f.item["trusted"] = Value::Null;
        assert!(continue_with(&f, &ask()).is_ok());
    }

    #[test]
    fn continue_asks_first_while_claude_may_run_there() {
        let f = fake("running");
        f.read(Ok(Some(conv(PEER, true, NOW - 60_000))));
        let err = continue_with(&f, &ask()).unwrap_err();
        assert_eq!(err.code, "E_MAYBE_RUNNING");
        let named = json!({"name": "MACBOOK", "machineId": PEER});
        assert_eq!(err.data, Some(named));
        assert_eq!(f.count("fetch"), 0);
        // Anyway: the lease is taken from it.
        let anyway = json!({"machineId": PEER, "id": "s1", "anyway": true});
        let out = continue_with(&f, &anyway).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(f.count("take"), 1);
        // A fork takes nothing.
        let fork = json!({"machineId": PEER, "id": "s1", "fork": true});
        let out = continue_with(&f, &fork).unwrap();
        assert_eq!(out["claude"], json!("fork"));
        assert_eq!(f.count("take"), 1);
        let spawned = f.spawned();
        assert_eq!(spawned["claudeResume"]["fork"], json!(true));
    }

    #[test]
    fn continue_points_at_the_local_terminal_first() {
        let mut f = fake("local");
        f.terms.borrow_mut().push(term(TERM, false, true));
        let err = continue_with(&f, &ask()).unwrap_err();
        assert_eq!(err.code, "E_TX_LOCAL");
        assert_eq!(err.data.unwrap()["term"], json!(TERM));
        f.terms.borrow_mut()[0] = term(TERM, true, false);
        assert_eq!(code(continue_with(&f, &ask())), "E_TX_BUSY");
        // Claude in another app runs it.
        f.terms.borrow_mut().clear();
        f.busy = true;
        assert_eq!(code(continue_with(&f, &ask())), "E_TX_BUSY");
        assert_eq!(f.count("fetch"), 0);
        assert_eq!(f.count("take"), 0);
    }

    #[test]
    fn continue_takes_then_installs_then_starts() {
        let f = fake("order");
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(out["dropped"], json!(["--mcp-config"]));
        assert!(f.at("conv true") < f.at("fetch"));
        assert!(f.at("fetch") < f.at("take"));
        assert!(f.at("take") < f.at("install"));
        assert!(f.at("install") < f.at("spawn"));
        assert_eq!(f.count("release"), 0);
        let projects = f.home.join(".claude").join("projects");
        let target = projects.join("C--work-app").join(format!("{SID}.jsonl"));
        assert_eq!(f.count(&format!("fetch {}", display(&target))), 1);
        let spawned = f.spawned();
        let resume = &spawned["claudeResume"];
        assert_eq!(resume["sessionId"], json!(SID));
        assert_eq!(resume["args"], json!(["--model", "opus"]));
        assert!(resume.get("fromPath").is_none());
        assert!(spawned.get("envAdd").is_none());
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["sid"], json!(SID));
    }

    #[test]
    fn continue_gives_the_lease_back_when_it_fails() {
        let mut f = fake("release");
        f.installed = Err(SvcError::new("E_IO", "disk full"));
        assert_eq!(code(continue_with(&f, &ask())), "E_IO");
        assert_eq!(f.count("release"), 1);
        assert_eq!(f.count("spawn"), 0);
        assert_eq!(f.count("discard"), 1, "the download goes");
        // The terminal cannot start.
        let mut f = fake("release-spawn");
        f.spawn_err = Some(SvcError::new("E_PTY", "no terminal"));
        assert_eq!(code(continue_with(&f, &ask())), "E_PTY");
        assert_eq!(f.count("release"), 1);
        // Another computer holds it: nothing installed, nothing to give back.
        let f = fake("release-lease");
        let lost = Err(SvcError::new("E_LEASE", "held"));
        f.takes.borrow_mut().push(lost);
        assert_eq!(code(continue_with(&f, &ask())), "E_LEASE");
        assert_eq!(f.count("install"), 0);
        assert_eq!(f.count("release"), 0);
        assert_eq!(f.count("discard"), 1, "the download goes");
    }

    #[test]
    fn continue_after_both_changed_asks_which_version() {
        let mut f = fake("diverged");
        f.installed = Err(diverged(&f.home));
        let saved = display(&f.home.join("saved.jsonl"));
        // The user chooses: nothing starts and the lease goes back.
        let err = continue_with(&f, &ask()).unwrap_err();
        assert_eq!(err.code, "E_TX_DIVERGED");
        assert_eq!(err.message, DIVERGED_TEXT);
        let data = json!({"saved": saved, "name": "MACBOOK", "machineId": PEER});
        assert_eq!(err.data, Some(data));
        // Not taken (R2C1: the other computer's lease and beat stay as they are).
        assert_eq!(f.count("take"), 0);
        assert_eq!(f.count("release"), 0);
        assert_eq!(f.count("spawn"), 0);
        assert_eq!(f.count("discard"), 1);
        // [Keep this computer's version]: its own transcript goes on, and uploads at once.
        let keep = json!({"machineId": PEER, "id": "s1", "keepLocal": true});
        let out = continue_with(&f, &keep).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(f.count("take"), 1);
        assert_eq!(f.count("release"), 0, "the take is kept");
        assert_eq!(f.count("unhold"), 1);
        assert!(f.at("unhold") > f.at("install"));
        let spawned = f.spawned();
        assert_eq!(spawned["claudeResume"]["sessionId"], json!(SID));
        assert!(spawned["claudeResume"].get("fromPath").is_none());
        // [Continue MACBOOK's version as a new conversation]: a fork from the saved copy.
        let fork = json!({"machineId": PEER, "id": "s1", "fork": true});
        let out = continue_with(&f, &fork).unwrap();
        assert_eq!(out["claude"], json!("fork"));
        let spawned = f.spawned();
        assert_eq!(spawned["claudeResume"]["fromPath"], json!(saved));
        assert_eq!(f.count("take"), 1, "a fork takes nothing");
        assert_eq!(f.count("unhold"), 1);
    }

    #[test]
    fn continue_resumes_by_path_without_a_project_name() {
        let mut f = fake("bypath");
        f.pdn = None;
        continue_with(&f, &ask()).unwrap();
        let dir = f.home.join("data").join("sync").join("claude");
        let file = dir.join(SID).join(format!("{SID}.jsonl"));
        let spawned = f.spawned();
        assert_eq!(spawned["claudeResume"]["fromPath"], json!(display(&file)));
    }

    #[test]
    fn continue_runs_claude_with_its_settings_folder() {
        let mut f = fake("cfg");
        let mut c = conv(PEER, false, 0);
        c.cfg_name = ".claude-a".to_string();
        f.read(Ok(Some(c)));
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(pc(&out["note"]), NO_CFG_TEXT);
        assert!(f.spawned().get("envAdd").is_none());
        // The folder is here.
        std::fs::create_dir_all(f.home.join(".claude-a")).unwrap();
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["notes"], json!([]));
        let env_add = json!({"CLAUDE_CONFIG_DIR": display(&f.home.join(".claude-a"))});
        assert_eq!(f.spawned()["envAdd"], env_add);
        // A launch command sets its own.
        f.launch = Some("claudea".to_string());
        continue_with(&f, &ask()).unwrap();
        let spawned = f.spawned();
        assert!(spawned.get("envAdd").is_none());
        assert_eq!(spawned["claudeResume"]["cmd"], json!("claudea"));
    }

    #[test]
    fn continue_notes_a_tail_saved_as_a_copy() {
        let mut f = fake("tail");
        let saved = f.home.join("local.jsonl");
        f.installed = Ok(Installed::ReplacedTail { saved, lines: 12 });
        let out = continue_with(&f, &ask()).unwrap();
        assert_eq!(out["note"], json!(TAIL_TEXT));
        assert_eq!(out["claude"], json!("resumed"));
    }

    #[test]
    fn take_back_resumes_when_this_computer_holds_it() {
        let f = fake("back-mine");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(ME, false, 0))));
        let st = Mutex::new(St::default());
        let out = take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(f.count("resume t1 false"), 1);
        assert_eq!(f.count("fetch"), 0);
        assert_eq!(lock(&st).ops.len(), 1);
        let unknown = json!({"id": "t7"});
        assert_eq!(code(take_back_with(&f, &st, &unknown)), "E_NOTFOUND");
    }

    #[test]
    fn take_back_waits_for_a_running_holder() {
        let f = fake("back-live");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(PEER, true, NOW - 60_000))));
        let st = Mutex::new(St::default());
        let err = take_back_with(&f, &st, &json!({"id": TERM})).unwrap_err();
        assert_eq!(err.code, "E_HOLDER_LIVE");
        let named = json!({"name": "MACBOOK", "machineId": PEER});
        assert_eq!(err.data, Some(named));
        // A fork: after the install, with no take.
        let fork = json!({"id": TERM, "fork": true});
        let out = take_back_with(&f, &st, &fork).unwrap();
        assert_eq!(out["claude"], json!("fork"));
        assert!(f.at("install") < f.at("resume t1 true"));
        assert_eq!(f.count("take"), 0);
        // Claude still runs here.
        f.terms.borrow_mut()[0] = term(TERM, true, false);
        f.read(Ok(Some(conv(PEER, false, 0))));
        let p = json!({"id": TERM});
        assert_eq!(code(take_back_with(&f, &st, &p)), "E_CLAUDE_RUNNING");
        let mut c = conv(PEER, false, 0);
        c.trusted = false;
        f.read(Ok(Some(c)));
        assert_eq!(code(take_back_with(&f, &st, &p)), "E_UNTRUSTED");
    }

    #[test]
    fn take_back_fetches_takes_installs_then_resumes() {
        let mut f = fake("back-order");
        f.terms.borrow_mut().push(term(TERM, false, false));
        // MACBOOK went off while its Claude ran there.
        f.read(Ok(Some(conv(PEER, true, NOW - LIVE_FRESH_MS))));
        f.peer = Some(("MACBOOK".to_string(), false));
        let st = Mutex::new(St::default());
        let out = take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(out["note"], json!(WENT_OFF_TEXT));
        assert!(f.at("fetch") < f.at("take t1"));
        assert!(f.at("take t1") < f.at("install"));
        assert!(f.at("install") < f.at("resume t1 false"));
        assert_eq!(f.count("release"), 0);
        f.read(Ok(Some(conv(ME, true, NOW))));
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "mine");
        // The take fails (the holder wrote meanwhile): nothing is installed, the download goes.
        let f = fake("back-stale");
        f.terms.borrow_mut().push(term(TERM, false, false));
        let moved = Err(SvcError::new("E_STALE", "moved on"));
        f.takes.borrow_mut().push(moved);
        let st = Mutex::new(St::default());
        assert_eq!(
            code(take_back_with(&f, &st, &json!({"id": TERM}))),
            "E_STALE"
        );
        assert_eq!(f.count("install"), 0);
        assert_eq!(f.count("discard"), 1);
        assert_eq!(f.count("release"), 0);
        // The install fails: the lease goes back.
        let mut f = fake("back-install");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.installed = Err(SvcError::new("E_TX_BUSY", "busy"));
        assert_eq!(
            code(take_back_with(&f, &st, &json!({"id": TERM}))),
            "E_TX_BUSY"
        );
        assert_eq!(f.count("release"), 1);
        assert_eq!(f.count("discard"), 1);
        assert_eq!(f.count("resume"), 0);
        // The resume fails: the lease goes back too.
        let mut f = fake("back-resume");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.resume_err = Some(SvcError::new("E_PTY", "session has exited"));
        assert_eq!(code(take_back_with(&f, &st, &json!({"id": TERM}))), "E_PTY");
        assert_eq!(f.count("release"), 1);
        assert!(lock(&st).ops.is_empty());
    }

    /// R2D3: a program in front of the shell: nothing is downloaded or taken. R2C5: a resume that
    /// fails after a copy was saved still tells about it.
    #[test]
    fn take_back_into_a_busy_shell_does_nothing() {
        let f = fake("back-busy");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(PEER, false, 0))));
        f.shell_busy.set(true);
        let st = Mutex::new(St::default());
        let err = take_back_with(&f, &st, &json!({"id": TERM})).unwrap_err();
        assert_eq!(err.code, "E_SHELL_BUSY");
        assert_eq!(err.message, SHELL_BUSY);
        assert_eq!((f.count("fetch"), f.count("take")), (0, 0));
        // Nobody else holds it: the same.
        f.read(Ok(None));
        let p = json!({"id": TERM});
        assert_eq!(code(take_back_with(&f, &st, &p)), "E_SHELL_BUSY");
        assert_eq!(f.count("resume"), 0);
        // The resume fails after a copy was saved: the notes come with the error.
        let mut f = fake("back-notes");
        f.terms.borrow_mut().push(term(TERM, false, false));
        let saved = f.home.join("local.jsonl");
        f.installed = Ok(Installed::ReplacedTail { saved, lines: 12 });
        let busy = json!({"pid": 1});
        f.resume_err = Some(SvcError::new("E_PTY", "no prompt").with_data(busy));
        let err = take_back_with(&f, &st, &json!({"id": TERM})).unwrap_err();
        let data = err.data.unwrap();
        assert_eq!(data["pid"], json!(1));
        assert_eq!(data["notes"][0]["code"], json!("TAIL_SAVED"));
        assert_eq!(f.count("release"), 1);
    }

    /// R2C6, R2C7: a Take back retried after the client gave up gets the first one's answer, or
    /// its error once; a retry after Claude resumed here is the same answer, not "claude is
    /// running".
    #[test]
    fn a_retried_take_back_gets_the_first_answer() {
        let mut f = fake("back-again");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(PEER, false, 0))));
        let st = Mutex::new(St::default());
        let first = take_back_once(&f, &st, &json!({"id": TERM})).unwrap();
        let retry = json!({"id": TERM, "retry": true});
        assert_eq!(take_back_once(&f, &st, &retry).unwrap(), first);
        assert_eq!(f.count("fetch"), 1);
        // A new Take back (no retry) runs again: it is this computer's now, and Claude runs.
        f.read(Ok(Some(conv(ME, true, NOW))));
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "mine");
        f.terms.borrow_mut()[0] = term(TERM, true, false);
        let out = take_back_once(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        // Typed a moment ago, not seen running yet: ptyd's refusal is the same answer.
        f.terms.borrow_mut()[0] = term(TERM, false, false);
        f.resume_err = Some(SvcError::new("E_PTY", PTY_RUNNING));
        let out = take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        // An error is kept for one retry only.
        let f = fake("back-again-err");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.read(Ok(Some(conv(PEER, false, 0))));
        f.shell_busy.set(true);
        let st = Mutex::new(St::default());
        let p = json!({"id": TERM});
        assert_eq!(code(take_back_once(&f, &st, &p)), "E_SHELL_BUSY");
        f.shell_busy.set(false);
        assert_eq!(code(take_back_once(&f, &st, &retry)), "E_SHELL_BUSY");
        let out = take_back_once(&f, &st, &retry).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
    }

    #[test]
    fn take_back_after_both_changed_asks_which_version() {
        let mut f = fake("back-diverged");
        f.terms.borrow_mut().push(term(TERM, false, false));
        f.installed = Err(diverged(&f.home));
        let st = Mutex::new(St::default());
        let err = take_back_with(&f, &st, &json!({"id": TERM})).unwrap_err();
        assert_eq!(err.code, "E_TX_DIVERGED");
        // Not taken (R2C1: the other computer's lease stays as it is): the user chooses.
        assert_eq!(f.count("take"), 0);
        assert_eq!(f.count("release"), 0);
        assert_eq!(f.count("resume"), 0);
        assert_eq!(f.count("discard"), 1);
        // The other computer's version, as a new conversation.
        let saved = display(&f.home.join("saved.jsonl"));
        let p = json!({"id": TERM, "fromSaved": true});
        let out = take_back_with(&f, &st, &p).unwrap();
        assert_eq!(out["claude"], json!("fork"));
        assert_eq!(f.count(&format!("resume t1 true {saved}")), 1);
        assert_eq!(f.count("take"), 0, "no take");
        // This computer's version: taken and resumed with nothing installed; it uploads at once.
        let p = json!({"id": TERM, "keepLocal": true});
        let installs = f.count("install");
        take_back_with(&f, &st, &p).unwrap();
        assert_eq!(f.count("take t1"), 1);
        assert_eq!(f.count("install"), installs);
        assert_eq!(f.count("release"), 0, "the take is kept");
        assert_eq!(f.count("unhold"), 1);
        assert_eq!(f.count("resume t1 false"), 1);
    }

    #[test]
    fn continue_here_while_unknown_resumes_now_and_takes_later() {
        let f = fake("later");
        f.terms.borrow_mut().push(term(TERM, false, true));
        let st = Mutex::new(St::default());
        let mut lease = Lease::of(SID);
        lease.state = "unknown";
        lock(&st).leases.insert(TERM.to_string(), lease);
        f.read(Err(SvcError::new("E_NET", "no relay")));
        let out = take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        assert_eq!(out["claude"], json!("resumed"));
        assert_eq!(f.count("resume t1 false"), 1);
        // The relay answers: the lease is taken.
        f.terms.borrow_mut()[0] = term(TERM, true, false);
        f.read(Ok(Some(conv(ME, false, 0))));
        look(&f, &st);
        assert_eq!(f.count("take t1"), 1);
        assert_eq!(f.count("unhold"), 1, "it runs here: it uploads at once");
        let lease = lease_of(&st);
        assert_eq!(lease.state, "mine");
        assert!(!lease.take_later);
        // Moved meanwhile: the sleep case, with nothing taken.
        let f = fake("later-moved");
        f.terms.borrow_mut().push(term(TERM, false, true));
        let st = Mutex::new(St::default());
        let mut lease = Lease::of(SID);
        lease.state = "unknown";
        lock(&st).leases.insert(TERM.to_string(), lease);
        f.read(Err(SvcError::new("E_NET", "no relay")));
        take_back_with(&f, &st, &json!({"id": TERM})).unwrap();
        f.terms.borrow_mut()[0] = term(TERM, true, false);
        f.read(Ok(Some(conv(PEER, true, NOW))));
        look(&f, &st);
        assert_eq!(f.count("take"), 0);
        assert_eq!(lease_of(&st).state, "elsewhere");
        assert_eq!(f.count("away"), 1);
    }

    #[test]
    fn hand_over_waits_until_claude_is_idle() {
        let mut f = fake("give");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.noisy_until = NOW + 5_000;
        give_over(&f, SID);
        assert_eq!(f.count("input t1 /exit\\r"), 1);
        assert!(f.typed_at.get() >= NOW + 5_000 + IDLE_MS);
        assert!(f.at("input") < f.at("answer true"));
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["handOver"], json!("give"));
        // Claude does not stop (a draft or a dialog took the line): it keeps the conversation.
        let mut f = fake("give-slow");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.exits = false;
        give_over(&f, SID);
        assert_eq!(f.count("answer true"), 0);
        assert_eq!(f.count("answer false"), 1);
        assert!(f.now() >= f.typed_at.get() + EXIT_MS);
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["handOver"], json!("keep"));
        // Nothing runs it here.
        let f = fake("give-none");
        give_over(&f, SID);
        assert_eq!(f.count("input"), 0);
        assert_eq!(f.count("answer true"), 1);
    }

    #[test]
    fn hand_over_keeps_a_busy_claude() {
        let mut f = fake("keep");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.noisy_until = u64::MAX;
        give_over(&f, SID);
        assert_eq!(f.count("input"), 0);
        assert_eq!(f.count("answer false"), 1);
        assert_eq!(f.now(), NOW + IDLE_MAX_MS);
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["handOver"], json!("keep"));
    }

    /// R3C1: when the last lines cannot go up (a budget), Claude is not stopped: no `/exit`, and
    /// the answer is keep.
    #[test]
    fn hand_over_keeps_claude_running_when_its_lines_cannot_go() {
        let f = fake("keep-budget");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.gives.set(false);
        give_over(&f, SID);
        assert_eq!(f.count("can_give"), 1);
        assert_eq!(f.count("input"), 0);
        assert_eq!(f.count("answer false"), 1);
        assert!(running_with(&f, SID).is_some());
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["handOver"], json!("keep"));
        // with room for them, `/exit` comes after the look
        let f = fake("give-budget");
        f.terms.borrow_mut().push(term(TERM, true, false));
        give_over(&f, SID);
        assert!(f.at("can_give") < f.at("input t1"));
        assert_eq!(f.count("answer true"), 1);
    }

    #[test]
    fn a_waiting_terminal_resumes_when_nobody_holds_it() {
        let f = fake("gate-none");
        f.terms.borrow_mut().push(term(TERM, false, true));
        f.read(Ok(None));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(f.count("resume t1 false"), 1);
        assert_eq!(f.count("take"), 0);
        assert_eq!(lease_of(&st).state, "mine");
        let changed = f.events_of(CHANGED);
        assert_eq!(changed[0]["terms"][0]["state"], json!("mine"));
    }

    #[test]
    fn a_waiting_terminal_takes_its_lease_again_then_resumes() {
        let f = fake("gate-ours");
        f.terms.borrow_mut().push(term(TERM, false, true));
        f.read(Ok(Some(conv(ME, true, NOW - 3_600_000))));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert!(f.at("take t1") < f.at("resume t1 false"));
        assert!(
            f.at("take t1") < f.at("unhold"),
            "nothing to install: it uploads at once"
        );
        assert_eq!(lease_of(&st).state, "mine");
    }

    #[test]
    fn a_lost_race_for_the_lease_does_not_resume() {
        let f = fake("gate-race");
        f.terms.borrow_mut().push(term(TERM, false, true));
        let first = Ok(Some(conv(ME, true, NOW - 3_600_000)));
        *f.reads.borrow_mut() = vec![first, Ok(Some(conv(PEER, true, NOW)))];
        let lost = Err(SvcError::new("E_STALE", "moved"));
        f.takes.borrow_mut().push(lost);
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(f.count("take"), 1);
        assert_eq!(f.count("resume"), 0);
        assert_eq!(lease_of(&st).state, "elsewhere");
    }

    #[test]
    fn a_waiting_terminal_names_the_other_holder() {
        let f = fake("gate-elsewhere");
        f.terms.borrow_mut().push(term(TERM, false, true));
        f.read(Ok(Some(conv(PEER, false, NOW - 1_000))));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(f.count("resume"), 0);
        assert_eq!(f.count("away"), 1);
        let want = json!({"terms": [{"id": TERM, "sid": SID, "state": "elsewhere", "holder": PEER,
            "name": "MACBOOK", "at": NOW - 1_000, "live": false}]});
        assert_eq!(status_json(&lock(&st).leases), want);
        // Keep both on it.
        keep_both(&st, TERM).unwrap();
        let missing = keep_both(&st, "t7").map(|_| Value::Null);
        assert_eq!(code(missing), "E_NOTFOUND");
    }

    /// R2D2: a helper in front of the shell at start: the gate tries again, for 20 s in all.
    #[test]
    fn the_gate_waits_for_a_busy_shell() {
        let mut f = fake("gate-busy");
        f.terms.borrow_mut().push(term(TERM, false, true));
        f.read(Ok(None));
        f.resume_err = Some(SvcError::new("E_PTY", "shell is busy"));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "waiting");
        f.clock.set(NOW + 25_000);
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "unknown");
        assert_eq!(f.count("resume"), 2);
    }

    #[test]
    fn the_gate_gives_up_after_20_seconds() {
        let f = fake("gate-timeout");
        f.terms.borrow_mut().push(term(TERM, false, true));
        f.read(Err(SvcError::new("E_NET", "no relay")));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "waiting");
        f.clock.set(NOW + 25_000);
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "unknown");
        assert_eq!(f.count("resume"), 0);
    }

    #[test]
    fn a_claude_started_by_hand_is_elsewhere_at_once() {
        let f = fake("by-hand");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.read(Ok(Some(conv(PEER, true, NOW))));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(f.count("conv true"), 1);
        assert_eq!(lease_of(&st).state, "elsewhere");
        assert_eq!(f.count("input"), 0);
        assert_eq!(f.count("hold"), 0);
    }

    #[test]
    fn a_moved_conversation_stops_a_busy_claude_here() {
        let f = fake("moved-busy");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.read(Ok(Some(conv(ME, true, NOW))));
        let st = Mutex::new(St::default());
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "mine");
        // The Mac continued it while this PC slept; Claude here is still writing.
        f.clock.set(NOW + 90_000);
        f.terms.borrow_mut()[0]["seq"] = json!(9);
        f.read(Ok(Some(conv(PEER, true, NOW + 80_000))));
        look(&f, &st);
        assert_eq!(f.count("conv true"), 2);
        assert_eq!(f.count("input t1 \\u{1b}"), 1);
        assert_eq!(f.count("hold true"), 1);
        assert_eq!(lease_of(&st).state, "held");
        // Keep both: its checkout uploads again; the conversation stays here only.
        keep_both(&st, TERM).unwrap();
        look(&f, &st);
        assert_eq!(f.count("hold false"), 1);
        let lease = lease_of(&st);
        assert_eq!(lease.state, "elsewhere");
        assert!(lease.kept);
        assert_eq!(f.count("input"), 1);
    }

    #[test]
    fn a_moved_conversation_leaves_an_idle_claude_alone() {
        let f = fake("moved-idle");
        f.terms.borrow_mut().push(term(TERM, true, false));
        f.read(Ok(Some(conv(ME, true, NOW))));
        let st = Mutex::new(St::default());
        look(&f, &st);
        f.clock.set(NOW + 90_000);
        f.read(Ok(Some(conv(PEER, true, NOW + 80_000))));
        look(&f, &st);
        assert_eq!(lease_of(&st).state, "elsewhere");
        assert_eq!(f.count("input"), 0);
        assert_eq!(f.count("hold"), 0);
    }

    #[test]
    fn the_policy_is_sent_when_it_changes() {
        let mut f = fake("policy-send");
        f.flags = HandoffFlags::default();
        let st = Mutex::new(St::default());
        let mut policy = Map::new();
        policy.insert("historyOnDisk".to_string(), json!(true));
        *f.policy.borrow_mut() = policy.clone();
        look(&f, &st);
        look(&f, &st);
        assert_eq!(f.count("policy"), 1);
        policy.insert("claudeGate".to_string(), json!(true));
        *f.policy.borrow_mut() = policy;
        look(&f, &st);
        assert_eq!(f.count("policy"), 2);
        // Handoff off: no lease is watched.
        f.terms.borrow_mut().push(term(TERM, false, true));
        look(&f, &st);
        assert_eq!(f.count("conv"), 0);
        assert!(lock(&st).leases.is_empty());
    }

    #[test]
    fn a_wake_or_a_push_reads_the_conversations_again() {
        let mut s = St::default();
        assert!(!s.begin(NOW).recheck);
        s.recheck = true;
        assert!(s.begin(NOW + 1_000).recheck);
        // Pushes at most every 10 s.
        s.recheck = true;
        assert!(!s.begin(NOW + 2_000).recheck);
        assert!(s.begin(NOW + 12_000).recheck);
        // A wake.
        assert!(s.begin(NOW + 90_000).recheck);
        assert!(!s.begin(NOW + 95_000).recheck);
    }

    #[test]
    fn a_links_peer_top_maps_where_the_terminal_continues() {
        // Wiring (§7 "Integration"): a link that knows the other computer's top, map_path, then
        // the pty.create parameters of continue_plan.
        let Some(dir) = crate::syncgit::test_repo("handoff-wire-map", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("handoff-wire-map-core");
        crate::syncstore::test_set_key(&core);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let info = crate::workspace::open_folder(&core, &dir).unwrap();
        let ws = info["ws"].as_str().unwrap().to_string();
        let w = core.workspace_by_id(&ws).unwrap();
        let root = display(&w.roots[0]);
        let extra = crate::syncauto::LinkExtra {
            peer_wt: Some("f".repeat(16)),
            peer_top: Some("C:\\src\\app".to_string()),
            ..crate::syncauto::LinkExtra::default()
        };
        let peer = (PEER, "WINDOWS-PC");
        crate::syncauto::link_for_mirror_ex(&core, &w, &root, peer, None, extra).unwrap();
        // A folder below the other computer's top: the deepest one that is here too.
        let m = syncpub::map_path(&core, PEER, "C:\\src\\app\\src\\gone").unwrap();
        assert_eq!(m.ws, ws);
        assert_eq!(m.how, "repo");
        assert!(m.top.join("a.txt").is_file(), "{}", display(&m.top));
        assert_eq!(m.path, m.top.join("src"));
        let exact = syncpub::map_path(&core, PEER, "C:\\src\\app").unwrap();
        assert_eq!((exact.how, exact.path), ("exact", m.top.clone()));
        let elsewhere = syncpub::map_path(&core, ME, "C:\\src\\app");
        assert!(elsewhere.is_none(), "another computer");
        assert!(syncpub::map_path(&core, PEER, "D:\\other").is_none());
        // The terminal starts in that folder, in its window.
        let item = json!({"vt": "line 1\r\n", "cols": 100, "rows": 30});
        let plan = Plan {
            item: &item,
            name: "WINDOWS-PC",
            at: NOW,
            cwd: &m.path,
            ws: Some(&m.ws),
            cols: None,
            rows: None,
            resume: None,
        };
        let out = continue_plan(&plan);
        assert_eq!(out["cwd"], json!(display(&m.path)));
        assert_eq!(out["ws"], json!(ws));
        assert_eq!(out["cols"], json!(100));
        assert!(out["seedMarker"].is_string());
        assert!(!out.contains_key("claudeResume"), "a shell");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }
}
