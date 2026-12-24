//! Dormant sessions and restore after a reboot (spec §5, D14, D15).
//!
//! At every start, before the info file is written, `scan_on_start` loads every session folder
//! whose holder is gone. A session that was still running when its holder went away becomes
//! dormant now (reason `restart` or `crash`); `schedule_auto_restore` then brings the restorable
//! ones back (policy `all`): the shell in its last folder, and Claude resumed by typing
//! `claude --resume <id>` into it. Only interactive shells and Claude are ever started again.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use tp_ipc::proto;
use tp_ipc::util::now_ms;

use crate::claude::{self, ClaudeState, ShellKind};
use crate::registry::{Ctx, MetaUpdate, SessionMeta};

/// Auto-restore: at most this many sessions per start, two at a time, one second apart.
const MAX_AUTO_RESTORE: usize = 32;
/// A session restored this many times is no longer restorable.
const MAX_RESTORES: u64 = 50;
/// Crash-loop guard: a crashed session restored less than this ago stays dormant.
const CRASH_GUARD_MS: u64 = 10 * 60 * 1000;
/// "Prompt ready" for the typed resume line: first output then this much quiet, at most 10 s.
const QUIET_MS: u64 = 400;
const READY_MAX: Duration = Duration::from_secs(10);
/// `on_end_session` budget (§5.1).
const END_BUDGET: Duration = Duration::from_secs(4);
/// The `--test-end-session` trigger file in `<data>/ptyd` (tests only).
const TEST_END_TRIGGER: &str = "test-end-session";

/// `restoreAfterRestart` (§5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestoreMode {
    All,
    Ask,
}

/// `<data>/ptyd/policy.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
    pub restore_after_restart: RestoreMode,
    pub history_on_disk: bool,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            restore_after_restart: RestoreMode::All,
            history_on_disk: true,
        }
    }
}

fn policy_file(data: &Path) -> PathBuf {
    data.join("ptyd").join("policy.json")
}

/// Missing or unreadable → the defaults (`all`, history on disk).
pub(crate) fn read_policy(data: &Path) -> Policy {
    let text = std::fs::read_to_string(policy_file(data)).unwrap_or_default();
    parse_policy(&text)
}

fn parse_policy(text: &str) -> Policy {
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let mode = match v.get("restoreAfterRestart").and_then(Value::as_str) {
        Some("ask") => RestoreMode::Ask,
        _ => RestoreMode::All,
    };
    let history = v
        .get("historyOnDisk")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Policy {
        restore_after_restart: mode,
        history_on_disk: history,
    }
}

pub(crate) fn write_policy(data: &Path, p: Policy) -> Result<(), String> {
    let mode = match p.restore_after_restart {
        RestoreMode::All => "all",
        RestoreMode::Ask => "ask",
    };
    let v = json!({"v": 1, "restoreAfterRestart": mode, "historyOnDisk": p.history_on_disk});
    let file = policy_file(data);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    tp_ipc::util::atomic_write(&file, v.to_string().as_bytes())
}

// ---------------------------------------------------------------------------------------------
// Interactive shells (§5.1 table)
// ---------------------------------------------------------------------------------------------

/// Is `shell` an interactive shell that a restore may start again?
pub(crate) fn interactive_shell(shell: &str) -> bool {
    matches!(
        crate::procs::base_name(shell).as_str(),
        "powershell"
            | "pwsh"
            | "cmd"
            | "bash"
            | "zsh"
            | "sh"
            | "dash"
            | "ksh"
            | "fish"
            | "nu"
            | "wsl"
    )
}

/// The stored args a restore keeps (§5.1): Some(list) to spawn with exactly those, None for the
/// shell's defaults (what the other args would have run is never started again).
pub(crate) fn kept_args(shell: &str, args: Option<&Value>) -> Option<Vec<String>> {
    let list: Vec<String> = args?
        .as_array()?
        .iter()
        .map(|a| a.as_str().map(str::to_string))
        .collect::<Option<Vec<String>>>()?;
    let ok = match crate::procs::base_name(shell).as_str() {
        "powershell" | "pwsh" => only_flags(
            &list,
            &["-nologo", "-noprofile", "-noexit"],
            &["-executionpolicy", "-workingdirectory"],
            true,
        ),
        "bash" | "zsh" | "sh" | "dash" | "ksh" | "fish" | "nu" => only_flags(
            &list,
            &["-l", "--login", "-i", "--noprofile", "--norc"],
            &[],
            false,
        ),
        "wsl" => wsl_args_ok(&list),
        _ => false,
    };
    ok.then_some(list)
}

fn only_flags(list: &[String], plain: &[&str], valued: &[&str], ci: bool) -> bool {
    let norm = |s: &str| if ci { s.to_lowercase() } else { s.to_string() };
    let mut i = 0;
    while let Some(a) = list.get(i) {
        let a = norm(a);
        if plain.contains(&a.as_str()) {
            i += 1;
        } else if valued.contains(&a.as_str()) && list.get(i + 1).is_some() {
            i += 2;
        } else {
            return false;
        }
    }
    true
}

fn wsl_args_ok(list: &[String]) -> bool {
    match list {
        [] => true,
        [a] => a == "~",
        [f, _] => f == "-d" || f == "--distribution",
        _ => false,
    }
}

/// Does the shell resolve: absolute and existing, or found on `PATH` (searched in-process)?
fn shell_resolves(shell: &str) -> bool {
    let p = Path::new(shell);
    if p.is_absolute() {
        return p.is_file();
    }
    if shell.contains(['/', '\\']) {
        return false;
    }
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let exts: Vec<String> = if cfg!(windows) && p.extension().is_none() {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path).any(|dir| {
        exts.iter()
            .any(|e| dir.join(format!("{shell}{e}")).is_file())
    })
}

/// Why a dormant session cannot be restarted, if it cannot.
fn not_restorable(meta: &Value) -> Option<&'static str> {
    let shell = meta.get("shell").and_then(Value::as_str).unwrap_or("");
    if !interactive_shell(shell) {
        return Some("it ran a program, not a shell");
    }
    if !shell_resolves(shell) {
        return Some("its shell no longer exists");
    }
    if meta
        .get("restoreCount")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        >= MAX_RESTORES
    {
        return Some("it was restarted too often");
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Classification (§5.1)
// ---------------------------------------------------------------------------------------------

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn u(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

/// Is the process that held this session still the same live process?
fn holder_alive(meta: &Value) -> bool {
    let Some(holder) = meta.get("holder") else {
        return false;
    };
    let Some(pid) = u(holder, "pid").and_then(|p| u32::try_from(p).ok()) else {
        return false;
    };
    if pid == std::process::id() || !tp_ipc::util::pid_alive(pid) {
        return false;
    }
    match s(holder, "pidStart") {
        Some(start) => tp_ipc::util::process_start(pid).as_deref() == Some(start),
        None => true,
    }
}

/// The dormant reason of a session whose holder died while it ran.
pub(crate) fn classify(meta: &Value, boot_id: &str) -> &'static str {
    if s(meta, "endReason") == Some("restart") {
        return "restart";
    }
    let held_on = meta
        .get("holder")
        .and_then(|h| s(h, "bootId"))
        .unwrap_or("");
    if crate::boot::same_boot(held_on, boot_id) {
        "crash"
    } else {
        "restart"
    }
}

/// `endedAt` of a session that became dormant (§5.1).
fn ended_at(meta: &Value, alive: &Value) -> u64 {
    if let Some(t) = u(meta, "endedAt") {
        return t;
    }
    let mut t = u(meta, "checkpointAt")
        .unwrap_or(0)
        .max(u(meta, "lastOutputAt").unwrap_or(0));
    let holder_pid = meta.get("holder").and_then(|h| u(h, "pid"));
    if holder_pid.is_some() && holder_pid == u(alive, "pid") {
        t = t.max(u(alive, "at").unwrap_or(0));
    }
    t
}

/// Is this meta a dormant session (exited without an exit code, ended by restart or crash)?
fn is_dormant(meta: &Value) -> bool {
    meta.get("exited").and_then(Value::as_bool) == Some(true)
        && meta.get("exitCode").is_none_or(Value::is_null)
        && matches!(s(meta, "endReason"), Some("restart") | Some("crash"))
}

/// The Claude state a dormant session ended with (`meta.claude`, running).
fn dormant_claude(meta: &Value) -> Option<ClaudeState> {
    claude::from_json(meta.get("claude")?).filter(|c| c.running)
}

/// `Meta2.dormant` of a session (§3.3), or None when it is not dormant.
pub(crate) fn dormant_of(meta: &SessionMeta, session_dir: &Path) -> Option<proto::Dormant> {
    let v = serde_json::to_value(meta).ok()?;
    serde_json::from_value(dormant_json(&v, session_dir)?).ok()
}

fn dormant_json(meta: &Value, session_dir: &Path) -> Option<Value> {
    if !is_dormant(meta) {
        return None;
    }
    let last_cwd = crate::cwd::restore_cwd_of(meta, session_dir);
    Some(json!({
        "endedAt": u(meta, "endedAt").unwrap_or(0),
        "reason": s(meta, "endReason").unwrap_or("crash"),
        "restorable": not_restorable(meta).is_none(),
        "lastCwd": last_cwd.to_string_lossy(),
        "claude": dormant_claude(meta).is_some(),
    }))
}

fn sessions_dir(ctx: &Ctx) -> PathBuf {
    ctx.opts.data.join("sessions")
}

fn session_dir_of(ctx: &Ctx, meta: &Value) -> Option<PathBuf> {
    Some(sessions_dir(ctx).join(s(meta, "uid")?))
}

fn now(ctx: &Ctx) -> u64 {
    now_ms().saturating_add_signed(ctx.opts.test_now_offset)
}

/// At every start, before the info file is written (§5.1): load every session folder whose
/// holder is gone, mark the ones that were running as dormant, and return those sids. Folders
/// held by a live process (an older ptyd, a Node host) are left for adoption (§6.4/§6.5).
pub(crate) fn scan_on_start(ctx: &Arc<Ctx>) -> Vec<String> {
    crate::cwd::set_probe_enabled(!ctx.opts.no_cwd_probe);
    install_end_session(ctx);
    if ctx.opts.test && ctx.opts.test_end_session {
        watch_test_trigger(ctx);
    }
    let alive: Value = std::fs::read_to_string(ctx.opts.data.join("ptyd").join("alive.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(Value::Null);
    let Ok(entries) = std::fs::read_dir(sessions_dir(ctx)) else {
        return Vec::new();
    };
    let mut newly = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        let file = dir.join("meta.json");
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<Value>(&text) else {
            ctx.log
                .warn(&format!("dormant: unreadable {}", file.display()));
            continue;
        };
        if u(&meta, "v") != Some(1) || holder_alive(&meta) {
            continue;
        }
        let became = meta.get("exited").and_then(Value::as_bool) == Some(false);
        let reason = classify(&meta, &ctx.boot_id);
        let ended = ended_at(&meta, &alive);
        let mut m = match serde_json::from_value::<SessionMeta>(meta) {
            Ok(m) => m,
            Err(e) => {
                ctx.log
                    .warn(&format!("dormant: cannot load {}: {e}", file.display()));
                continue;
            }
        };
        // The uid names this folder (a copied or edited meta.json must not point elsewhere).
        if entry.file_name().to_string_lossy() != m.uid.as_str() {
            ctx.log.warn(&format!(
                "dormant: {} does not match its folder",
                file.display()
            ));
            continue;
        }
        if became {
            m.exited = true;
            m.exit_code = None;
            m.signal = None;
            m.end_reason = Some(reason.to_string());
            m.ended_at = Some(ended);
            // Written through SessionMeta, so meta.json keeps the key order of §4.3.
            let written = serde_json::to_vec(&m)
                .map_err(|e| e.to_string())
                .and_then(|bytes| tp_ipc::util::atomic_write(&file, &bytes));
            if let Err(e) = written {
                ctx.log
                    .warn(&format!("dormant: cannot write {}: {e}", file.display()));
            }
        }
        let (id, uid) = (m.id.clone(), m.uid.clone());
        ctx.reg.insert_loaded(m);
        // A second folder with the same id is not loaded; only the loaded one may come back.
        let loaded = ctx.reg.meta(&id).is_some_and(|x| x.uid == uid);
        if became && loaded {
            ctx.log.info(&format!("dormant: {id} ended by {reason}"));
            newly.push(id);
        }
    }
    newly
}

/// Auto-restore after a restart (§5.2): only sessions that became dormant at this start, with
/// policy `all`, restorable, reason `restart` (or `crash` outside the crash-loop guard); newest
/// output first, at most 32, two at a time, one second apart. Runs on its own thread, after
/// adoption and after the info file is written; also used for proxied Node sessions whose host
/// died (they become dormant with reason `crash`, §6.4-6).
pub(crate) fn schedule_auto_restore(ctx: &Arc<Ctx>, sids: Vec<String>) {
    if sids.is_empty() || read_policy(&ctx.opts.data).restore_after_restart == RestoreMode::Ask {
        return;
    }
    let mut picked: Vec<(u64, String, Value)> = Vec::new();
    for sid in sids {
        let Some(v) = ctx
            .reg
            .meta(&sid)
            .and_then(|m| serde_json::to_value(m).ok())
        else {
            continue;
        };
        if auto_restore_due(&v, now(ctx)) {
            picked.push((u(&v, "lastOutputAt").unwrap_or(0), sid, v));
        }
    }
    let plan = auto_restore_plan(
        picked
            .into_iter()
            .map(|(at, sid, v)| (at, sid, dormant_claude(&v).and_then(|c| c.session_id)))
            .collect(),
    );
    let ctx2 = Arc::clone(ctx);
    let spawned = std::thread::Builder::new()
        .name("tp-ptyd-autorestore".into())
        .spawn(move || {
            for (i, (sid, resume)) in plan.into_iter().enumerate() {
                if i > 0 && i % 2 == 0 {
                    std::thread::sleep(Duration::from_secs(1));
                }
                if crate::adopt::draining() {
                    return;
                }
                match restore_inner(&ctx2, &sid, resume) {
                    Ok(_) => ctx2.log.info(&format!("dormant: {sid} restored")),
                    Err(e) => ctx2.log.warn(&format!("dormant: {sid} not restored: {e}")),
                }
            }
        });
    if let Err(e) = spawned {
        ctx.log
            .error(&format!("dormant: cannot start auto-restore: {e}"));
    }
}

/// The auto-restore order (§5.2): newest `lastOutputAt` first, at most 32. Each entry says
/// whether that terminal may resume its Claude conversation: one resume per `sessionId`, given
/// to the most recently active terminal (two Claude processes on one transcript corrupt it, R18).
fn auto_restore_plan(mut picked: Vec<(u64, String, Option<String>)>) -> Vec<(String, bool)> {
    picked.sort_by_key(|(at, _, _)| std::cmp::Reverse(*at));
    picked.truncate(MAX_AUTO_RESTORE);
    let mut claimed: HashSet<String> = HashSet::new();
    picked
        .into_iter()
        .map(|(_, sid, id)| {
            let resume = id.is_none_or(|id| claimed.insert(id));
            (sid, resume)
        })
        .collect()
}

/// Should a session that became dormant at this start be restored automatically?
fn auto_restore_due(meta: &Value, now: u64) -> bool {
    if !is_dormant(meta) || not_restorable(meta).is_some() {
        return false;
    }
    match s(meta, "endReason") {
        Some("restart") => true,
        Some("crash") => {
            // Crash-loop guard: the last restore (it sets startedAt) was not in the last 10 min.
            let restored = u(meta, "restoreCount").unwrap_or(0) > 0;
            let started = u(meta, "startedAt").unwrap_or(0);
            !(restored && now.saturating_sub(started) < CRASH_GUARD_MS)
        }
        _ => false,
    }
}

/// The `restore` op (§5.3).
pub(crate) fn restore(ctx: &Arc<Ctx>, sid: &str) -> Result<proto::Meta2, String> {
    restore_inner(ctx, sid, true)
}

fn restore_inner(ctx: &Arc<Ctx>, sid: &str, allow_resume: bool) -> Result<proto::Meta2, String> {
    let meta = ctx
        .reg
        .meta(sid)
        .ok_or_else(|| format!("no such session: {sid}"))?;
    if crate::adopt::draining() {
        // Checked before the marker goes into the stream: a draining host starts nothing.
        return Err("pty host is draining".into());
    }
    let v = serde_json::to_value(&meta).map_err(|e| e.to_string())?;
    if !is_dormant(&v) {
        return Err("terminal is not dormant".into());
    }
    if let Some(why) = not_restorable(&v) {
        return Err(format!("terminal cannot be restarted: {why}"));
    }
    let dir = session_dir_of(ctx, &v).ok_or_else(|| "terminal is not dormant".to_string())?;
    let shell = s(&v, "shell").unwrap_or("").to_string();
    let kind = claude::shell_kind(&shell);
    let last_cwd = crate::cwd::restore_cwd(&meta, &dir);
    let st = dormant_claude(&v);
    let plan = st
        .as_ref()
        .map(|c| resume_plan(ctx, sid, c, kind, allow_resume));
    let start_dir = start_folder(plan.as_ref(), st.as_ref(), last_cwd);
    // The marker (and a hint when Claude cannot be resumed) goes into the stream first: ring,
    // log, VT and subscribers, counted in seq.
    let reason = s(&v, "endReason").unwrap_or("crash");
    let ended = local_hhmm(u(&v, "endedAt").unwrap_or(0));
    let rows = u(&v, "rows").unwrap_or(30);
    let mut text = marker(
        crate::snapshot::reset_preamble(),
        reason,
        &ended,
        &local_hhmm(now_ms()),
        rows,
    );
    if let (Some(p), Some(c)) = (&plan, &st) {
        if let Some(h) = hint(p, c) {
            text.push_str(&h);
        }
    }
    ctx.reg.push_output(sid, text.as_bytes());
    crate::cwd::clear_cwd_file(&dir);
    let spawned_at = SystemTime::now();
    let m2 = ctx.reg.respawn(ctx, sid, &start_dir)?;
    if let (Some(ResumePlan::Type), Some(c)) = (plan, st) {
        if let Some(line) = claude::resume_line(kind, &c, &dir, &ctx.exe) {
            remember_resume(c.session_id.as_deref());
            type_when_ready(ctx, sid, line, &dir, spawned_at);
        }
    }
    Ok(m2)
}

/// What a restore does about a Claude that ran in the session.
#[derive(Debug, PartialEq)]
enum ResumePlan {
    /// Type `claude --resume <id> …` once the prompt is ready.
    Type,
    /// Write the dim hint line: Claude's folder exists, but no resume is due.
    Hint,
    /// Write "…which no longer exists".
    Gone,
}

fn resume_plan(
    ctx: &Ctx,
    sid: &str,
    c: &ClaudeState,
    kind: ShellKind,
    allow_resume: bool,
) -> ResumePlan {
    let folder_ok = c.cwd.as_deref().is_some_and(Path::is_dir);
    if c.cwd.is_some() && !folder_ok {
        return ResumePlan::Gone;
    }
    let id = c.session_id.as_deref().and_then(claude::valid_uuid);
    let due = allow_resume
        && folder_ok
        && kind != ShellKind::Other
        && id
            .as_deref()
            .is_some_and(|id| !resumed_elsewhere(ctx, sid, id));
    if due {
        ResumePlan::Type
    } else {
        ResumePlan::Hint
    }
}

/// The folder a restore starts the shell in (§5.3-3): Claude's own folder when a resume is due
/// (Claude finds its transcripts by folder, and relative carried flags need it), else `lastCwd`.
fn start_folder(plan: Option<&ResumePlan>, st: Option<&ClaudeState>, last_cwd: PathBuf) -> PathBuf {
    match (plan, st.and_then(|c| c.cwd.clone())) {
        (Some(ResumePlan::Type), Some(dir)) => dir,
        _ => last_cwd,
    }
}

fn hint(plan: &ResumePlan, c: &ClaudeState) -> Option<String> {
    let folder = c
        .cwd
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let clean: String = folder.chars().filter(|ch| !ch.is_control()).collect();
    let line = match plan {
        ResumePlan::Type => return None,
        ResumePlan::Hint if clean.is_empty() => {
            "Claude was running here. Type claude --resume to pick the conversation.".to_string()
        }
        ResumePlan::Hint => format!(
            "Claude was running here (folder {clean}). Type claude --resume to pick the conversation."
        ),
        ResumePlan::Gone => format!("Claude was running in {clean}, which no longer exists."),
    };
    Some(format!("\x1b[2m{line}\x1b[22m\r\n"))
}

/// Claude ids typed by this process (two Claude processes writing one transcript corrupt it).
static RESUMED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

fn remember_resume(id: Option<&str>) {
    if let Some(id) = id {
        let mut g = RESUMED.lock().unwrap_or_else(PoisonError::into_inner);
        g.get_or_insert_with(HashSet::new).insert(id.to_string());
    }
}

/// Is the conversation already running (or being resumed) in another live terminal?
fn resumed_elsewhere(ctx: &Ctx, sid: &str, id: &str) -> bool {
    let typed = {
        let g = RESUMED.lock().unwrap_or_else(PoisonError::into_inner);
        g.as_ref().is_some_and(|set| set.contains(id))
    };
    typed
        || ctx.reg.live().iter().any(|l| {
            l.sid != sid
                && ctx
                    .reg
                    .meta(&l.sid)
                    .and_then(|m| serde_json::to_value(m).ok())
                    .and_then(|v| dormant_claude(&v))
                    .and_then(|c| c.session_id)
                    .is_some_and(|other| other == id)
        })
}

/// Type `line` into the session once its prompt is ready (§5.3): the PowerShell integration
/// wrote the `cwd` file after the spawn, or the first output was followed by 400 ms of quiet;
/// at most 10 s. Runs on its own thread. Also used for the Claude profile's start line.
pub(crate) fn type_when_ready(
    ctx: &Arc<Ctx>,
    sid: &str,
    line: String,
    session_dir: &Path,
    spawned_at: SystemTime,
) {
    let ctx2 = Arc::clone(ctx);
    let sid = sid.to_string();
    let dir = session_dir.to_path_buf();
    // Output counts from the spawn on (the shell may print its prompt before this runs).
    let spawned_ms = spawned_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let spawned = std::thread::Builder::new()
        .name("tp-ptyd-type".into())
        .spawn(move || {
            let deadline = std::time::Instant::now() + READY_MAX;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                if crate::cwd::cwd_file_written_since(&dir, spawned_at) {
                    break;
                }
                let last = ctx2
                    .reg
                    .meta(&sid)
                    .and_then(|m| serde_json::to_value(m).ok())
                    .and_then(|v| u(&v, "lastOutputAt"))
                    .unwrap_or(0);
                if last > spawned_ms && now_ms().saturating_sub(last) >= QUIET_MS {
                    break;
                }
            }
            if let Err(e) = ctx2.reg.type_text(&sid, &line) {
                ctx2.log
                    .warn(&format!("dormant: {sid}: cannot type the start line: {e}"));
            }
        });
    if let Err(e) = spawned {
        ctx.log
            .error(&format!("dormant: cannot start the typing thread: {e}"));
    }
}

/// The restore marker (§5.3): reset preamble, the dim line, then `rows` blank lines that push
/// the old screen into the scrollback before ConPTY's first `ESC[2J`.
pub(crate) fn marker(preamble: &str, reason: &str, ended: &str, now: &str, rows: u64) -> String {
    let what = if reason == "restart" {
        "Ended by restart"
    } else {
        "Ended unexpectedly"
    };
    let mut out = String::from(preamble);
    out.push_str(&format!("\r\n\x1b[2m\u{2500}\u{2500} {what} {ended} \u{b7} restarted {now} \u{2500}\u{2500}\x1b[22m\r\n"));
    for _ in 0..rows.min(500) {
        out.push_str("\r\n");
    }
    out
}

/// Local `HH:MM` of a Unix ms time.
pub(crate) fn local_hhmm(ms: u64) -> String {
    os::local_hhmm(ms).unwrap_or_else(|| "--:--".into())
}

// ---------------------------------------------------------------------------------------------
// End of session (§5.1)
// ---------------------------------------------------------------------------------------------

/// Sessions marked by `query`, so a cancelled shutdown can undo exactly those marks.
static MARKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn install_end_session(ctx: &Arc<Ctx>) {
    let (a, b, c) = (Arc::clone(ctx), Arc::clone(ctx), Arc::clone(ctx));
    crate::boot::install_end_session(crate::boot::EndHooks {
        query: Box::new(move || on_query_end(&a)),
        end: Box::new(move || on_end_session(&b)),
        cancel: Box::new(move || on_cancel_end(&c)),
    });
}

fn mark_update(at: u64) -> MetaUpdate {
    MetaUpdate {
        end_reason: Some(Some("restart".to_string())),
        ended_at: Some(Some(at)),
        ..MetaUpdate::default()
    }
}

/// `WM_QUERYENDSESSION` / SIGTERM: set `ending` and mark every held live session at once (small
/// writes, before anything gets killed), then note which Claude runs where (sticky rule).
fn on_query_end(ctx: &Arc<Ctx>) {
    let at = now_ms();
    let _ = ctx
        .ending
        .compare_exchange(0, at, Ordering::SeqCst, Ordering::SeqCst);
    let live = ctx.reg.live();
    {
        let mut marked = MARKED.lock().unwrap_or_else(PoisonError::into_inner);
        marked.clear();
        marked.extend(live.iter().map(|l| l.sid.clone()));
    }
    for l in &live {
        ctx.reg.update_meta(&l.sid, mark_update(at));
    }
    if let Ok(t) = crate::procs::snapshot() {
        for l in &live {
            if let Some(pid) = l.pid {
                let _ = claude::detect(&t, pid, &l.session_dir);
            }
        }
    }
    ctx.log.info(&format!(
        "end of session: {} terminal(s) marked",
        live.len()
    ));
}

/// `WM_ENDSESSION(TRUE)` / SIGTERM, within 4 s: a checkpoint scan of every live session (it may
/// add Claude information, never clear it), `endReason: restart`, then snapshots and fsync.
fn on_end_session(ctx: &Arc<Ctx>) {
    let started = std::time::Instant::now();
    let at = now_ms();
    let _ = ctx
        .ending
        .compare_exchange(0, at, Ordering::SeqCst, Ordering::SeqCst);
    let ending_at = ctx.ending.load(Ordering::SeqCst);
    let table = crate::procs::snapshot().ok();
    for l in ctx.reg.live() {
        let mut up = mark_update(at);
        if started.elapsed() < END_BUDGET {
            let now_state = match (&table, l.pid) {
                (Some(t), Some(pid)) => claude::detect(t, pid, &l.session_dir),
                _ => None,
            };
            if let Some(st) = claude::end_state(&l.session_dir, now_state, ending_at) {
                up.claude = Some(Some(claude::to_json(&st, at)));
            }
            if let Some((dir, _)) = crate::cwd::scan_cwd(&l.session_dir, l.pid, &l.shell) {
                up.cwd_now = Some(dir);
            }
        }
        ctx.reg.update_meta(&l.sid, up);
    }
    let _ = ctx.reg.checkpoint_all(ctx);
    ctx.log.info(&format!(
        "end of session: saved in {} ms",
        started.elapsed().as_millis()
    ));
}

/// `WM_ENDSESSION(FALSE)`: the shutdown was cancelled; clear `ending` and the marks.
fn on_cancel_end(ctx: &Arc<Ctx>) {
    ctx.ending.store(0, Ordering::SeqCst);
    let marked = std::mem::take(&mut *MARKED.lock().unwrap_or_else(PoisonError::into_inner));
    for sid in marked {
        ctx.reg.update_meta(
            &sid,
            MetaUpdate {
                end_reason: Some(None),
                ended_at: Some(None),
                ..MetaUpdate::default()
            },
        );
    }
    ctx.log.info("end of session cancelled");
}

/// `--test --test-end-session`: creating `<data>/ptyd/test-end-session` runs the
/// `WM_QUERYENDSESSION` + `WM_ENDSESSION` path once (tests only; ptyd keeps running).
fn watch_test_trigger(ctx: &Arc<Ctx>) {
    let ctx2 = Arc::clone(ctx);
    let file = ctx.opts.data.join("ptyd").join(TEST_END_TRIGGER);
    let _ = std::thread::Builder::new()
        .name("tp-ptyd-test-end".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_millis(100));
            if std::fs::remove_file(&file).is_ok() {
                on_query_end(&ctx2);
                on_end_session(&ctx2);
                let _ = std::fs::write(file.with_extension("done"), b"1");
            }
        });
}

#[cfg(windows)]
mod os {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    pub(super) fn local_hhmm(ms: u64) -> Option<String> {
        let ticks = ms.checked_add(11_644_473_600_000)?.checked_mul(10_000)?;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        // SAFETY: plain Win32 conversions between our own structs.
        unsafe {
            FileTimeToSystemTime(&ft, &mut utc).ok()?;
            SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
        }
        Some(format!("{:02}:{:02}", local.wHour, local.wMinute))
    }
}

#[cfg(unix)]
mod os {
    pub(super) fn local_hhmm(ms: u64) -> Option<String> {
        let t = libc::time_t::try_from(ms / 1000).ok()?;
        // SAFETY: tm is plain data; all-zero is a valid value.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: localtime_r writes into our own `tm`.
        let r = unsafe { libc::localtime_r(&t, &mut tm) };
        if r.is_null() {
            return None;
        }
        Some(format!("{:02}:{:02}", tm.tm_hour, tm.tm_min))
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    pub(super) fn local_hhmm(_ms: u64) -> Option<String> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Value {
        Value::from(v.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn classification_table() {
        let restart = json!({"endReason": "restart", "holder": {"bootId": "w100"}});
        assert_eq!(classify(&restart, "w100"), "restart");
        let other_boot = json!({"endReason": null, "holder": {"bootId": "w100"}});
        assert_eq!(classify(&other_boot, "w500"), "restart");
        let same = json!({"endReason": null, "holder": {"bootId": "w100"}});
        assert_eq!(
            classify(&same, "w109"),
            "crash",
            "90 s clock shift = same boot"
        );
        assert_eq!(
            classify(&json!({"holder": {"bootId": "b1"}}), "b2"),
            "restart"
        );
        assert_eq!(
            classify(&json!({"holder": {"bootId": "b1"}}), "b1"),
            "crash"
        );
    }

    #[test]
    fn ended_at_rule() {
        let alive = json!({"pid": 7, "at": 500});
        assert_eq!(ended_at(&json!({"endedAt": 9}), &alive), 9);
        let m = json!({"checkpointAt": 100, "lastOutputAt": 300, "holder": {"pid": 7}});
        assert_eq!(ended_at(&m, &alive), 500);
        let m = json!({"checkpointAt": 100, "lastOutputAt": 300, "holder": {"pid": 8}});
        assert_eq!(ended_at(&m, &alive), 300);
    }

    #[test]
    fn interactive_shell_table() {
        let none: Option<&Value> = None;
        assert_eq!(
            kept_args("powershell.exe", none),
            None,
            "defaulted args stay defaulted"
        );
        let a = strs(&[
            "-NoLogo",
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-NoExit",
        ]);
        assert_eq!(
            kept_args("PowerShell.exe", Some(&a)),
            Some(vec![
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-NoExit".into(),
            ])
        );
        assert_eq!(
            kept_args(
                "pwsh",
                Some(&strs(&["-NoLogo", "-Command", "npm run deploy"]))
            ),
            None
        );
        assert_eq!(kept_args("pwsh", Some(&strs(&["-File", "x.ps1"]))), None);
        assert_eq!(
            kept_args("cmd.exe", Some(&strs(&["/k", "build.cmd"]))),
            None
        );
        assert_eq!(kept_args("cmd.exe", Some(&strs(&[]))), None);
        assert_eq!(
            kept_args("/bin/zsh", Some(&strs(&["-l"]))),
            Some(vec!["-l".into()])
        );
        assert_eq!(
            kept_args("bash", Some(&strs(&["--login", "-i"]))),
            Some(vec!["--login".into(), "-i".into()])
        );
        assert_eq!(kept_args("bash", Some(&strs(&["-c", "make"]))), None);
        assert_eq!(kept_args("bash", Some(&strs(&["script.sh"]))), None);
        assert_eq!(
            kept_args("wsl.exe", Some(&strs(&["-d", "Ubuntu"]))),
            Some(vec!["-d".into(), "Ubuntu".into()])
        );
        assert_eq!(
            kept_args("wsl", Some(&strs(&["~"]))),
            Some(vec!["~".into()])
        );
        assert_eq!(kept_args("wsl", Some(&strs(&["--", "rm", "-rf"]))), None);
        assert_eq!(
            kept_args("bash", Some(&Value::from("-l"))),
            None,
            "a string args is never kept"
        );
        for sh in [
            "powershell",
            "pwsh.exe",
            "cmd",
            "bash",
            "zsh",
            "sh",
            "dash",
            "ksh",
            "fish",
            "nu",
            "wsl",
        ] {
            assert!(interactive_shell(sh), "{sh}");
        }
        for prog in ["node", "npm", "ssh", "python.exe", "claude"] {
            assert!(!interactive_shell(prog), "{prog}");
        }
        let node =
            json!({"shell": "node", "args": ["-e", "setInterval(()=>{},1e9)"], "restoreCount": 0});
        assert_eq!(not_restorable(&node), Some("it ran a program, not a shell"));
        let sh = if cfg!(windows) { "cmd.exe" } else { "sh" };
        assert_eq!(
            not_restorable(&json!({"shell": sh, "restoreCount": 3})),
            None
        );
        assert_eq!(
            not_restorable(&json!({"shell": sh, "restoreCount": 50})),
            Some("it was restarted too often")
        );
        assert_eq!(
            not_restorable(&json!({"shell": "no-such-shell-xyz", "restoreCount": 0})),
            Some("it ran a program, not a shell")
        );
        assert!(!shell_resolves("bash-that-does-not-exist-xyz"));
    }

    #[test]
    fn dormant_detection_and_claude() {
        let dir = std::env::temp_dir();
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let sh = if cfg!(windows) { "cmd.exe" } else { "sh" };
        let m = json!({"exited": true, "exitCode": null, "endReason": "restart", "endedAt": 5, "shell": sh,
                       "cwd": dir.to_string_lossy(), "restoreCount": 0,
                       "claude": {"running": true, "sessionId": id, "source": "argv", "args": [], "cwd": null, "seenAt": 1}});
        let d = dormant_json(&m, Path::new("no-such-session-dir")).unwrap();
        assert_eq!(d["reason"], "restart");
        assert_eq!(d["restorable"], true);
        assert_eq!(d["claude"], true);
        assert_eq!(d["endedAt"], 5);
        assert!(dormant_json(
            &json!({"exited": true, "exitCode": 0, "endReason": "exit"}),
            &dir
        )
        .is_none());
        assert!(dormant_json(&json!({"exited": false}), &dir).is_none());
        let killed = json!({"exited": true, "exitCode": null, "endReason": "killed"});
        assert!(
            dormant_json(&killed, &dir).is_none(),
            "a kill is a real exit"
        );
    }

    #[test]
    fn crash_loop_guard() {
        let sh = if cfg!(windows) { "cmd.exe" } else { "sh" };
        let now = 100_000_000u64;
        let base = json!({"exited": true, "exitCode": null, "shell": sh, "restoreCount": 0, "startedAt": 0});
        let mut restart = base.clone();
        restart["endReason"] = json!("restart");
        assert!(auto_restore_due(&restart, now));
        let mut crash = base.clone();
        crash["endReason"] = json!("crash");
        assert!(
            auto_restore_due(&crash, now),
            "first crash is restored once"
        );
        crash["restoreCount"] = json!(1);
        crash["startedAt"] = json!(now - 60_000);
        assert!(
            !auto_restore_due(&crash, now),
            "crashed again within 10 minutes"
        );
        crash["startedAt"] = json!(now - CRASH_GUARD_MS - 1);
        assert!(auto_restore_due(&crash, now));
        let mut prog = restart.clone();
        prog["shell"] = json!("node");
        assert!(!auto_restore_due(&prog, now), "only shells come back");
    }

    #[test]
    fn exact_marker_bytes() {
        let pre = "\x1b[?1049l\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[r\x1b[0m\x1b[?25h";
        let m = marker(pre, "restart", "09:12", "09:14", 3);
        let want = format!("{pre}\r\n\x1b[2m\u{2500}\u{2500} Ended by restart 09:12 \u{b7} restarted 09:14 \u{2500}\u{2500}\x1b[22m\r\n\r\n\r\n\r\n");
        assert_eq!(m, want);
        assert_eq!(
            m.as_bytes()[pre.len()..pre.len() + 14],
            *b"\r\n\x1b[2m\xe2\x94\x80\xe2\x94\x80 E"
        );
        let c = marker("", "crash", "01:02", "01:03", 0);
        assert_eq!(c, "\r\n\x1b[2m\u{2500}\u{2500} Ended unexpectedly 01:02 \u{b7} restarted 01:03 \u{2500}\u{2500}\x1b[22m\r\n");
        let hhmm = local_hhmm(now_ms());
        assert_eq!(hhmm.len(), 5);
        assert_eq!(&hhmm[2..3], ":");
    }

    #[test]
    fn hints_and_start_folder() {
        let dir = std::env::temp_dir();
        let c = ClaudeState {
            running: true,
            session_id: Some("0f8fad5b-d9cb-469f-a165-70867728950e".into()),
            source: "hook",
            args: vec![],
            cwd: Some(dir.clone()),
        };
        assert_eq!(hint(&ResumePlan::Type, &c), None);
        let h = hint(&ResumePlan::Hint, &c).unwrap();
        assert!(h.starts_with("\x1b[2mClaude was running here (folder "));
        assert!(h.ends_with("Type claude --resume to pick the conversation.\x1b[22m\r\n"));
        // Start folder: Claude's own folder when the resume is due, else lastCwd.
        let last = dir.join("last");
        assert_eq!(
            start_folder(Some(&ResumePlan::Type), Some(&c), last.clone()),
            dir
        );
        assert_eq!(
            start_folder(Some(&ResumePlan::Hint), Some(&c), last.clone()),
            last
        );
        assert_eq!(start_folder(None, None, last.clone()), last);
        let no_cwd = ClaudeState {
            cwd: None,
            ..c.clone()
        };
        assert_eq!(
            start_folder(Some(&ResumePlan::Type), Some(&no_cwd), last.clone()),
            last
        );
        let gone = ClaudeState {
            cwd: Some(dir.join("gone-xyz")),
            ..c
        };
        let h = hint(&ResumePlan::Gone, &gone).unwrap();
        assert!(h.contains("which no longer exists."));
    }

    #[test]
    fn one_resume_per_session_id() {
        let a = Some("0f8fad5b-d9cb-469f-a165-70867728950e".to_string());
        let b = Some("1f8fad5b-d9cb-469f-a165-70867728950e".to_string());
        let plan = auto_restore_plan(vec![
            (100, "p1".into(), a.clone()),
            (300, "p2".into(), a.clone()),
            (200, "p3".into(), b),
            (50, "p4".into(), None),
            (400, "p5".into(), None),
        ]);
        // Newest output first; the newest terminal of conversation `a` (p2) resumes it, p1 not.
        assert_eq!(
            plan,
            vec![
                ("p5".to_string(), true),
                ("p2".to_string(), true),
                ("p3".to_string(), true),
                ("p1".to_string(), false),
                ("p4".to_string(), true),
            ]
        );
        let many: Vec<(u64, String, Option<String>)> =
            (0..40).map(|i| (i, format!("p{i}"), None)).collect();
        let plan = auto_restore_plan(many);
        assert_eq!(plan.len(), MAX_AUTO_RESTORE);
        assert_eq!(plan.first().map(|p| p.0.as_str()), Some("p39"));
    }

    #[test]
    fn policy_parsing() {
        assert_eq!(parse_policy(""), Policy::default());
        assert_eq!(
            parse_policy("{\"v\":1}").restore_after_restart,
            RestoreMode::All
        );
        assert_eq!(
            parse_policy("{\"v\":1,\"restoreAfterRestart\":\"ask\"}").restore_after_restart,
            RestoreMode::Ask
        );
        assert_eq!(
            parse_policy("\u{feff}{\"restoreAfterRestart\":\"ask\",\"historyOnDisk\":false}"),
            Policy {
                restore_after_restart: RestoreMode::Ask,
                history_on_disk: false
            }
        );
        assert_eq!(
            parse_policy("{\"restoreAfterRestart\":\"bogus\"}").restore_after_restart,
            RestoreMode::All
        );
        let d = std::env::temp_dir().join(format!("tp-ptyd-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = Policy {
            restore_after_restart: RestoreMode::Ask,
            history_on_disk: true,
        };
        write_policy(&d, p).unwrap();
        assert_eq!(read_policy(&d), p);
        let _ = std::fs::remove_dir_all(&d);
    }
}
