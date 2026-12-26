//! The `pty.*` methods (PROTOCOL.md §10.17). The ones a keystroke or a view change sends
//! ([`inline`]) run in order on the engine link's reader task and never wait for the host; the
//! others ([`call`]) run on the blocking pool like every other method, and never join a room.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::mpsc::unbounded_channel;

use crate::error::{SvcError, SvcResult};
use crate::ptyhost::{args, config_flag, config_text, home_dir, Hook, HostErr, Reply};
use crate::ptysess::{self, clamp_js, cut_utf16, id_param, no_such, pty_error, Creator, Responder};
use crate::svccore::{Caller, Core};
use crate::util::{display, read_json};

/// A spawn may take this long (the host writes its state before it answers).
const SPAWN_WAIT: Duration = Duration::from_secs(20);
/// `pty.create` waits at most this long for the new shell's pid.
const PID_WAIT: Duration = Duration::from_secs(3);
/// `restore`, `procs`, `policy` and a waited inline call.
const HOST_WAIT: Duration = Duration::from_secs(20);
/// Default size of a new terminal.
const DEFAULT_COLS: i64 = 120;
const DEFAULT_ROWS: i64 = 30;
/// A title is cut to this many UTF-16 units.
const TITLE_MAX: usize = 200;
/// 2.4 (handoff, C11.5): a continued terminal's old output (bytes), its marker line (characters),
/// and the carried Claude flags (strings, characters each).
const SEED_MAX: usize = 1_048_576;
const MARKER_MAX: usize = 200;
const RESUME_ARGS_MAX: usize = 32;
const RESUME_ARG_MAX: usize = 512;
/// The one variable `envAdd` may set.
const CONFIG_DIR_VAR: &str = "CLAUDE_CONFIG_DIR";

/// The calls of §7.1 handled on the reader task, in arrival order. False when `m` is not one of
/// them; otherwise the answer goes through `out` (at once, or when the host answers).
pub(crate) fn inline(
    core: &Arc<Core>,
    m: &str,
    p: &Value,
    caller: &Caller,
    out: Responder,
) -> bool {
    match m {
        "pty.attach" => ptysess::attach(core, p, caller, out),
        "pty.setVisible" => set_visible(core, p, caller, out),
        "pty.input" => out.send(ptysess::input(core, p)),
        "pty.resize" => out.send(ptysess::claim_size(core, p, caller, true)),
        "pty.claimSize" => out.send(claim_size(core, p, caller)),
        "pty.detach" => out.send(ptysess::detach(core, p, caller)),
        _ => return false,
    }
    true
}

/// Every other `pty.*` method (blocking: it may wait for the host).
pub(crate) fn call(core: &Arc<Core>, m: &str, p: &Value, caller: &Caller) -> SvcResult {
    match m {
        "pty.list" => Ok(list(core, p)),
        "pty.create" => create(core, p, caller),
        "pty.kill" => ptysess::kill(core, &id_param(p)),
        "pty.rename" => ptysess::rename(core, p),
        "pty.assign" => assign(core, p),
        "pty.restore" => restore(core, p),
        "pty.resumeClaude" => resume_claude(core, p),
        "pty.procs" => procs(core, p),
        "pty.policy" => policy(core, p),
        "pty.shells" => Ok(shells(core)),
        _ => waited(core, m, p, caller),
    }
}

/// An inline method that did not come from an engine link (tests, the host): waits for its
/// answer. Data for an attachment made this way goes nowhere.
fn waited(core: &Arc<Core>, m: &str, p: &Value, caller: &Caller) -> SvcResult {
    let (done, answer) = std::sync::mpsc::channel::<SvcResult>();
    let (tx, _lines) = unbounded_channel::<String>();
    let out = Responder::waiting(tx, done);
    if !inline(core, m, p, caller, out) {
        return Err(SvcError::new("E_NOMETHOD", format!("unknown method: {m}")));
    }
    match answer.recv_timeout(HOST_WAIT) {
        Ok(result) => result,
        Err(_) => Err(HostErr::Timeout.svc()),
    }
}

/// Continuing a terminal and resuming Claude (2.4): a ptyd with feature `claudeResume`, else
/// E_UNSUPPORTED (a ptyd of 2.3 still runs the terminals).
fn need_resume(core: &Core) -> Result<(), SvcError> {
    need_pty2(core)?;
    if core.host.claude_resume() {
        return Ok(());
    }
    let message = "the terminal host is from an older TermPocket and cannot do this yet";
    Err(SvcError::new("E_UNSUPPORTED", message))
}

/// Methods of pipe v2 only: on the Node host they are E_UNSUPPORTED (§6.7); with no host at all
/// the caller is asked to try again.
fn need_pty2(core: &Core) -> Result<(), SvcError> {
    if core.host.pty2() {
        return Ok(());
    }
    if core.host.status().mode == "node" {
        let message = "the terminal host runs in basic mode and cannot do this";
        return Err(SvcError::new("E_UNSUPPORTED", message));
    }
    Err(HostErr::Gone.svc())
}

/// `pty.setVisible {visible:false}` → true; `{visible:true, since?, viewer?}` = `pty.attach`.
fn set_visible(core: &Arc<Core>, p: &Value, caller: &Caller, out: Responder) {
    if let Err(e) = need_pty2(core) {
        return out.send(Err(e));
    }
    if p.get("visible").and_then(Value::as_bool) == Some(false) {
        return out.send(ptysess::hide(core, p, caller));
    }
    ptysess::attach(core, p, caller, out);
}

fn claim_size(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    need_pty2(core)?;
    ptysess::claim_size(core, p, caller, false)
}

/// `pty.list {ws?}`.
fn list(core: &Core, p: &Value) -> Value {
    let ws = p.get("ws").and_then(Value::as_str);
    let ws = ws.filter(|ws| !ws.is_empty());
    ptysess::list(core, ws)
}

/// `pty.create {shell?, args?, cwd?, cols?, rows?, title?, ws?, profile?, vscodeWindowId?, seed?,
/// seedMarker?, claudeResume?, envAdd?}`. The caller's device is the terminal's creator (its size
/// rank 1, §7.2); host-internal calls create none. The 2.4 fields (a continued terminal, C11.5)
/// need pipe v2.
fn create(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let ws = match p.get("ws") {
        None | Some(Value::Null) => None,
        Some(Value::String(ws)) if ws.is_empty() => None,
        Some(Value::String(ws)) => Some(ws.clone()),
        Some(_) => return Err(SvcError::bad_param("ws")),
    };
    let claude = p.get("profile").and_then(Value::as_str) == Some("claude");
    if claude {
        need_pty2(core)?;
    }
    let continued = handoff_params(p, &home_dir())?;
    if !continued.is_empty() {
        need_resume(core)?;
    }
    let given = p.get("cwd").and_then(Value::as_str).map(str::trim);
    let given = given.filter(|c| !c.is_empty());
    let base = match &ws {
        Some(ws) => workspace_root(core, ws)?,
        None => home_dir(),
    };
    let cwd = match given {
        Some(given) => absolute(&base, Path::new(given)),
        None => base,
    };
    let shown = display(&cwd);
    match std::fs::metadata(&cwd) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(pty_error(&format!("cwd is not a directory: {shown}"))),
        Err(_) => return Err(pty_error(&format!("cwd does not exist: {shown}"))),
    }
    let window = p.get("vscodeWindowId").and_then(Value::as_str);
    let window = window.filter(|w| !w.is_empty());
    let window = window.map(|w| cut_utf16(w, TITLE_MAX));
    let mut spawn = Map::new();
    if let Some(shell) = shell_for(core, p) {
        spawn.insert("shell".to_string(), Value::from(shell));
    }
    match p.get("args") {
        Some(Value::Array(list)) => {
            let list = list.iter().map(js_string).map(Value::from).collect();
            spawn.insert("args".to_string(), Value::Array(list));
        }
        Some(Value::String(line)) if !line.trim().is_empty() => {
            spawn.insert("args".to_string(), Value::from(line.as_str()));
        }
        _ => {
            // macOS / Linux: a chosen zsh, bash or fish starts as a login shell, like the default.
            let shell = spawn.get("shell").and_then(Value::as_str);
            if !claude && shell.is_some_and(crate::shells::wants_login_flag) {
                spawn.insert("args".to_string(), json!(["-l"]));
            }
        }
    }
    spawn.insert("cwd".to_string(), Value::from(shown.as_str()));
    let cols = clamp_js(p.get("cols"), 2, 1000).unwrap_or(DEFAULT_COLS);
    let rows = clamp_js(p.get("rows"), 1, 500).unwrap_or(DEFAULT_ROWS);
    spawn.insert("cols".to_string(), Value::from(cols));
    spawn.insert("rows".to_string(), Value::from(rows));
    let title = p.get("title").and_then(Value::as_str).map(str::trim);
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        let title = cut_utf16(title, TITLE_MAX);
        spawn.insert("title".to_string(), Value::from(title));
        // A name the user typed ("New terminal → Title") counts as a rename (PROTOCOL §10.17).
        if p.get("userTitle") == Some(&Value::Bool(true)) {
            spawn.insert("userTitle".to_string(), Value::Bool(true));
        }
    }
    let mirror = window.clone().map_or(Value::Null, Value::from);
    spawn.insert("mirrorWindowId".to_string(), mirror);
    if claude {
        spawn.insert("profile".to_string(), Value::from("claude"));
    }
    if !config_flag(core, "terminalShellIntegration") {
        spawn.insert("integration".to_string(), Value::Bool(false));
    }
    spawn.extend(continued);
    let creator = (!caller.client.is_empty()).then(|| Creator::of(caller));
    let hook: Hook = Box::new(move |core: &Arc<Core>, reply: &Reply| {
        if let Ok(meta) = reply {
            ptysess::spawned(core, meta, ws.as_deref(), window.as_deref(), creator);
        }
    });
    let meta = core.host.call("spawn", spawn, SPAWN_WAIT, Some(hook));
    let meta = meta.map_err(|e| e.svc())?;
    let id = meta.get("id").and_then(Value::as_str).unwrap_or_default();
    core.log(&format!("terminals: {id} started"));
    ptysess::wait_pid(core, id, PID_WAIT);
    Ok(ptysess::session(core, id).unwrap_or(meta))
}

/// The 2.4 fields of `pty.create`, checked (E_BADPARAM): `seed` (at most 1 MiB), `seedMarker` (at
/// most 200 characters), `claudeResume {sessionId, args?, fork?, cmd?, fromPath?}` and `envAdd`,
/// which may only be `{CLAUDE_CONFIG_DIR: <an existing folder inside the home folder>}`.
fn handoff_params(p: &Value, home: &Path) -> Result<Map<String, Value>, SvcError> {
    let mut out = Map::new();
    if let Some(seed) = given(p, "seed") {
        let seed = seed.as_str().filter(|s| s.len() <= SEED_MAX);
        let seed = param(seed, "seed")?;
        out.insert("seed".to_string(), Value::from(seed));
    }
    if let Some(marker) = given(p, "seedMarker") {
        let marker = marker.as_str().filter(|m| m.chars().count() <= MARKER_MAX);
        let marker = param(marker, "seedMarker")?;
        out.insert("seedMarker".to_string(), Value::from(marker));
    }
    if let Some(resume) = given(p, "claudeResume") {
        let resume = param(claude_resume(resume), "claudeResume")?;
        out.insert("claudeResume".to_string(), resume);
    }
    if let Some(env) = given(p, "envAdd") {
        let env = param(env_add(env, home), "envAdd")?;
        out.insert("envAdd".to_string(), env);
    }
    Ok(out)
}

/// A field that is there and not null.
fn given<'a>(p: &'a Value, key: &str) -> Option<&'a Value> {
    p.get(key).filter(|v| !v.is_null())
}

fn param<T>(v: Option<T>, key: &str) -> Result<T, SvcError> {
    v.ok_or_else(|| SvcError::bad_param(key))
}

/// `claudeResume` as the host gets it; None when it is not one: `sessionId` a Claude uuid, `args`
/// at most 32 strings of at most 512 characters, `fork` a bool, `cmd` a command name
/// (`^[A-Za-z0-9._-]{1,64}$`), `fromPath` an absolute path.
fn claude_resume(v: &Value) -> Option<Value> {
    let sid = v.get("sessionId").and_then(Value::as_str)?;
    if !crate::syncshelf::valid_uuid(sid) {
        return None;
    }
    let args: Vec<&str> = match given(v, "args") {
        None => Vec::new(),
        Some(Value::Array(list)) if list.len() <= RESUME_ARGS_MAX => {
            let args: Option<Vec<&str>> = list.iter().map(resume_arg).collect();
            args?
        }
        Some(_) => return None,
    };
    let mut out = json!({"sessionId": sid, "args": args});
    if let Some(fork) = given(v, "fork") {
        out["fork"] = Value::Bool(fork.as_bool()?);
    }
    if let Some(cmd) = given(v, "cmd") {
        let cmd = cmd.as_str().filter(|c| valid_cmd(c))?;
        out["cmd"] = Value::from(cmd);
    }
    if let Some(from) = given(v, "fromPath") {
        let from = from.as_str().filter(|f| Path::new(f).is_absolute())?;
        out["fromPath"] = Value::from(from);
    }
    Some(out)
}

fn resume_arg(a: &Value) -> Option<&str> {
    a.as_str().filter(|s| s.chars().count() <= RESUME_ARG_MAX)
}

/// A launch command (`claudeLaunch`): `^[A-Za-z0-9._-]{1,64}$`.
pub(crate) fn valid_cmd(cmd: &str) -> bool {
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (1..=64).contains(&cmd.len()) && cmd.bytes().all(ok)
}

/// `envAdd` as the host gets it: only `CLAUDE_CONFIG_DIR`, an existing folder inside `home` (not
/// `home` itself); None otherwise.
fn env_add(v: &Value, home: &Path) -> Option<Value> {
    let map = v.as_object().filter(|m| m.len() == 1)?;
    let dir = map.get(CONFIG_DIR_VAR).and_then(Value::as_str)?;
    let dir = Path::new(dir);
    if !dir.is_absolute() || !dir.is_dir() {
        return None;
    }
    let real = dunce::canonicalize(dir).ok()?;
    let home = dunce::canonicalize(home).ok()?;
    if real == home || !real.starts_with(&home) {
        return None;
    }
    let mut out = Map::new();
    out.insert(CONFIG_DIR_VAR.to_string(), Value::from(display(&real)));
    Some(Value::Object(out))
}

/// The shell to ask for: the parameter, else config.json's `defaultShell` (never
/// `powershell.exe` on macOS, an old default). The Node host needs one (its own default is
/// powershell.exe everywhere); ptyd picks its own.
fn shell_for(core: &Core, p: &Value) -> Option<String> {
    let given = p.get("shell").and_then(Value::as_str).map(str::trim);
    if let Some(shell) = given.filter(|s| !s.is_empty()) {
        return Some(shell.to_string());
    }
    let configured = config_text(core, "defaultShell");
    let usable = |s: &String| !cfg!(target_os = "macos") || !is_powershell(s);
    if let Some(shell) = configured.filter(usable) {
        return Some(shell);
    }
    if ptysess::is_v2(core) {
        return None;
    }
    Some(os_shell())
}

/// `pty.shells` → `{shells: [{id, label, path, args}], default, defaultShell}` (PROTOCOL §10.17):
/// the shells of this PC and the one a new terminal without `shell` starts.
fn shells(core: &Core) -> Value {
    let list = crate::shells::detected();
    let configured = config_text(core, "defaultShell");
    let usable = |s: &String| !cfg!(target_os = "macos") || !is_powershell(s);
    let default = configured.filter(usable).unwrap_or_else(os_shell);
    crate::shells::list_json(&list, &default, cfg!(windows))
}

/// Both separators on every OS (like Node's `path.win32.basename`): a config.json written on
/// Windows can name `C:\...\powershell.exe` on macOS too.
fn is_powershell(shell: &str) -> bool {
    let name = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    name.eq_ignore_ascii_case("powershell.exe")
}

/// The shell a terminal gets when nobody chose one (for the Node host).
fn os_shell() -> String {
    if cfg!(windows) {
        return "powershell.exe".to_string();
    }
    match std::env::var("SHELL") {
        Ok(shell) if !shell.trim().is_empty() => shell,
        _ => "/bin/zsh".to_string(),
    }
}

/// JavaScript's `String(v)` for an argument.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        other => other.to_string(),
    }
}

/// Node's `path.resolve(base, given)`: absolute, `.` and `..` resolved without touching the disk.
fn absolute(base: &Path, given: &Path) -> PathBuf {
    let joined = base.join(given);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part {
            // The root (or a drive's root) has no parent: it stays.
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The first folder of workspace `ws`.
fn workspace_root(core: &Core, ws: &str) -> Result<PathBuf, SvcError> {
    let w = core.workspace_by_id(ws)?;
    match w.roots.first() {
        Some(root) => Ok(root.clone()),
        None => {
            let message = format!("unknown workspace {ws}: open the folder again");
            Err(SvcError::new("E_NOWS", message))
        }
    }
}

/// `pty.assign {id, ws|null}`: moves a terminal into a workspace, or out of every one.
fn assign(core: &Arc<Core>, p: &Value) -> SvcResult {
    let id = id_param(p);
    let Some((at, _, _)) = ptysess::status_of(core, &id) else {
        return Err(ptysess::unknown_terminal(&id));
    };
    let ws = match p.get("ws") {
        Some(Value::Null) => None,
        Some(Value::String(ws)) if !ws.is_empty() => Some(ws.as_str()),
        _ => return Err(SvcError::bad_param("ws")),
    };
    if let Some(ws) = ws {
        workspace_root(core, ws)?;
    }
    // It may have gone (or been replaced) meanwhile: assign checks createdAt again.
    ptysess::assign(core, &id, at, ws)
}

/// `pty.restore {id, cols?, rows?, resume?}` → Session: a dormant terminal starts again (2.4:
/// `resume:false` starts its Claude terminal without the resume line; it waits, C8). Without
/// `resume`, under the Claude gate it is false unless this computer holds the conversation (C11.6).
fn restore(core: &Arc<Core>, p: &Value) -> SvcResult {
    need_pty2(core)?;
    let id = id_param(p);
    if ptysess::status_of(core, &id).is_none() {
        return Err(no_such(&id));
    }
    let mut host_args = args(json!({"sid": id}));
    if let Some(cols) = clamp_js(p.get("cols"), 2, 1000) {
        host_args.insert("cols".to_string(), Value::from(cols));
    }
    if let Some(rows) = clamp_js(p.get("rows"), 1, 500) {
        host_args.insert("rows".to_string(), Value::from(rows));
    }
    let resume = match given(p, "resume") {
        Some(resume) => Some(param(resume.as_bool(), "resume")?),
        None => gated(core, &id).then_some(false),
    };
    // An older ptyd knows no `resume` (it never resumes on its own then).
    if let Some(resume) = resume.filter(|_| core.host.claude_resume()) {
        host_args.insert("resume".to_string(), Value::Bool(resume));
    }
    let hook = meta_hook();
    let meta = core.host.call("restore", host_args, HOST_WAIT, Some(hook));
    let meta = meta.map_err(|e| e.svc())?;
    core.log(&format!("terminals: {id} restarted"));
    Ok(ptysess::session(core, &id).unwrap_or(meta))
}

/// Whether a restore of terminal `id` (Restart, Restore all) must leave its Claude waiting for
/// the gate (C11.6): Claude handoff and its consent are on (`claudeGate`), and this computer does
/// not hold the conversation by its last look (`mine`). Another computer may have continued it;
/// the lease watch then resumes it, or shows where it went.
fn gated(core: &Arc<Core>, id: &str) -> bool {
    let flags = crate::syncpub::flags(core);
    if !flags.claude || flags.consent_at.is_none() {
        return false;
    }
    let leases = crate::synchandoff::status(core);
    let terms = &leases["terms"];
    let terms = terms.as_array().map(Vec::as_slice).unwrap_or_default();
    let mine = |t: &Value| t["id"] == id && t["state"] == "mine";
    !terms.iter().any(mine)
}

/// The host's answer is the session's new meta.
fn meta_hook() -> Hook {
    Box::new(|core: &Arc<Core>, reply: &Reply| {
        if let Ok(meta) = reply {
            ptysess::update(core, meta);
        }
    })
}

/// `pty.resumeClaude {id, fork?, fromPath?}` → Session (2.4, C11.5): the host types the
/// terminal's Claude resume line now (host op `resume`; it refuses with "claude is running", "no
/// conversation", "shell not supported", "shell is busy" (another program runs in front of the
/// shell) or "resumed elsewhere"). `fork`: as a new conversation;
/// `fromPath`: from that transcript file.
pub(crate) fn resume_claude(core: &Arc<Core>, p: &Value) -> SvcResult {
    need_resume(core)?;
    let id = id_param(p);
    if ptysess::status_of(core, &id).is_none() {
        return Err(no_such(&id));
    }
    let mut host_args = args(json!({"sid": id}));
    if let Some(fork) = given(p, "fork") {
        let fork = param(fork.as_bool(), "fork")?;
        host_args.insert("fork".to_string(), Value::Bool(fork));
    }
    if let Some(from) = given(p, "fromPath") {
        let from = from.as_str().filter(|f| Path::new(f).is_absolute());
        let from = param(from, "fromPath")?;
        host_args.insert("fromPath".to_string(), Value::from(from));
    }
    let hook = meta_hook();
    let meta = core.host.call("resume", host_args, HOST_WAIT, Some(hook));
    let meta = meta.map_err(|e| e.svc())?;
    core.log(&format!("terminals: {id} resumed its Claude conversation"));
    Ok(ptysess::session(core, &id).unwrap_or(meta))
}

/// `pty.procs {id}` → `{busy, programs, claude}` (a fresh scan).
pub(crate) fn procs(core: &Arc<Core>, p: &Value) -> SvcResult {
    need_pty2(core)?;
    let id = id_param(p);
    if ptysess::status_of(core, &id).is_none() {
        return Err(no_such(&id));
    }
    let host_args = args(json!({"sid": id}));
    let reply = core.host.call("procs", host_args, HOST_WAIT, None);
    reply.map_err(|e| e.svc())
}

/// `pty.policy {restoreAfterRestart?}` → `{restoreAfterRestart}`: reads `<data>/ptyd/policy.json`
/// or writes through the host (2.4: with `historyOnDisk`, `claudeGate` and `claudeLaunch`, C11.6).
fn policy(core: &Arc<Core>, p: &Value) -> SvcResult {
    need_pty2(core)?;
    let wanted = match p.get("restoreAfterRestart") {
        None | Some(Value::Null) => None,
        Some(Value::String(v)) if v == "all" || v == "ask" => Some(v.clone()),
        Some(_) => return Err(SvcError::bad_param("restoreAfterRestart")),
    };
    let Some(wanted) = wanted else {
        let stored = read_json(&core.data_dir.join("ptyd").join("policy.json"));
        let value = stored.as_ref().and_then(|s| s.get("restoreAfterRestart"));
        let value = value.and_then(Value::as_str).filter(|v| *v == "ask");
        return Ok(json!({"restoreAfterRestart": value.unwrap_or("all")}));
    };
    let mut host_args = crate::synchandoff::policy_args(core);
    let restore = Value::from(wanted.as_str());
    host_args.insert("restoreAfterRestart".to_string(), restore);
    let reply = core.host.call("policy", host_args, HOST_WAIT, None);
    reply.map_err(|e| e.svc())?;
    Ok(json!({"restoreAfterRestart": wanted}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cwd_resolves_like_node() {
        let base = if cfg!(windows) {
            PathBuf::from(r"C:\work\proj")
        } else {
            PathBuf::from("/work/proj")
        };
        assert_eq!(absolute(&base, Path::new("src")), base.join("src"));
        let up = absolute(&base, Path::new("../other/./x"));
        assert_eq!(up, base.parent().unwrap().join("other").join("x"));
        let far = absolute(&base, Path::new("../../../../.."));
        assert_eq!(far.parent(), None);
        let root = if cfg!(windows) {
            r"D:\elsewhere"
        } else {
            "/elsewhere"
        };
        assert_eq!(absolute(&base, Path::new(root)), PathBuf::from(root));
    }

    #[test]
    fn args_become_strings() {
        assert_eq!(js_string(&json!("a b")), "a b");
        assert_eq!(js_string(&json!(3)), "3");
        assert_eq!(js_string(&json!(true)), "true");
        assert_eq!(js_string(&json!(null)), "null");
        assert!(is_powershell(r"C:\Windows\PowerShell.exe"));
        assert!(!is_powershell("pwsh"));
    }

    #[test]
    fn without_a_host_calls_ask_to_try_again() {
        let (core, base) = crate::svccore::test_core("ptyrpc-none");
        let me = Caller::test(1, "c1");
        let p = json!({"id": "p1", "d": "x"});
        let e = call(&core, "pty.input", &p, &me).unwrap_err();
        assert_eq!(e.message, "no such session: p1");
        let e = call(&core, "pty.claimSize", &p, &me).unwrap_err();
        assert_eq!(e.code, "E_PTYHOST");
        let e = call(&core, "pty.restore", &p, &me).unwrap_err();
        assert_eq!(e.code, "E_PTYHOST");
        let e = call(&core, "pty.resumeClaude", &p, &me).unwrap_err();
        assert_eq!(e.code, "E_PTYHOST");
        let e = call(&core, "pty.nope", &p, &me).unwrap_err();
        assert_eq!(e.code, "E_NOMETHOD");
        assert_eq!(call(&core, "pty.list", &p, &me).unwrap(), json!([]));
        let home = json!({"cwd": "definitely-missing-folder-x", "shell": "sh"});
        let e = call(&core, "pty.create", &home, &me).unwrap_err();
        let missing = e.message.starts_with("cwd does not exist: ");
        assert!(missing, "{}", e.message);
        let e = call(&core, "pty.create", &json!({"ws": 3}), &me).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        let e = call(&core, "pty.create", &json!({}), &me).unwrap_err();
        assert_eq!(e.code, "E_PTYHOST");
        let e = call(&core, "pty.assign", &json!({"id": "p1"}), &me).unwrap_err();
        assert_eq!(e.message, "unknown terminal: p1");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn basic_mode_refuses_the_pipe_v2_calls() {
        let (core, base) = crate::svccore::test_core("ptyrpc-basic");
        let (tx, _host) = unbounded_channel::<String>();
        let status = crate::ptyhost::Status {
            mode: "node",
            version: "1.0.0".to_string(),
            pid: 7,
            started_at: 1,
        };
        let _gen = core.host.connect(tx, status);
        let p1 = json!({"id": "p1", "createdAt": 1, "cols": 80, "rows": 24, "exited": false});
        ptysess::on_host_ready(&core, false, &json!({"pid": 7, "sessions": [p1]}));
        let me = Caller::test(1, "c1");
        let size = json!({"id": "p1", "cols": 90, "rows": 20, "visible": true});
        let v2_only = ["pty.claimSize", "pty.setVisible", "pty.restore"];
        for m in v2_only.into_iter().chain(["pty.procs"]) {
            let e = call(&core, m, &size, &me).unwrap_err();
            assert_eq!(e.code, "E_UNSUPPORTED", "{m}");
        }
        let e = call(&core, "pty.resumeClaude", &size, &me).unwrap_err();
        assert_eq!(e.code, "E_UNSUPPORTED");
        let claude = json!({"profile": "claude"});
        let e = call(&core, "pty.create", &claude, &me).unwrap_err();
        assert_eq!(e.code, "E_UNSUPPORTED");
        // A continued terminal needs pipe v2 too.
        let continued = json!({"seed": "old output", "seedMarker": "-- marker --"});
        let e = call(&core, "pty.create", &continued, &me).unwrap_err();
        assert_eq!(e.code, "E_UNSUPPORTED");
        // The pre-M5 resize still works.
        assert_eq!(call(&core, "pty.resize", &size, &me).unwrap(), json!(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_continued_terminal_takes_checked_fields_only() {
        let (_core, base) = crate::svccore::test_core("ptyrpc-continued");
        let home = base.join("home");
        let cfg = home.join(".claude-a");
        std::fs::create_dir_all(&cfg).unwrap();
        let sid = "0123abcd-0000-4000-8000-0123456789ab";
        let resume = json!({"sessionId": sid, "args": ["--model", "opus"], "fork": true,
            "cmd": "claudea"});
        let p = json!({"seed": "a\r\nb", "seedMarker": "-- marker --", "claudeResume": resume,
            "envAdd": {"CLAUDE_CONFIG_DIR": display(&cfg)}});
        let got = handoff_params(&p, &home).unwrap();
        assert_eq!(got["seed"], "a\r\nb");
        assert_eq!(got["seedMarker"], "-- marker --");
        assert_eq!(got["claudeResume"], resume);
        let real = dunce::canonicalize(&cfg).unwrap();
        assert_eq!(got["envAdd"], json!({"CLAUDE_CONFIG_DIR": display(&real)}));
        let nothing = handoff_params(&json!({"seed": null}), &home).unwrap();
        assert!(nothing.is_empty());
        // envAdd: one name, a folder inside the home folder.
        let refused = [
            json!({"PATH": display(&cfg)}),
            json!({"CLAUDE_CONFIG_DIR": display(&cfg), "PATH": "/bin"}),
            json!({"CLAUDE_CONFIG_DIR": display(&base)}),
            json!({"CLAUDE_CONFIG_DIR": display(&home)}),
            json!({"CLAUDE_CONFIG_DIR": display(&home.join(".claude-missing"))}),
            json!({"CLAUDE_CONFIG_DIR": ".claude-a"}),
            json!({"CLAUDE_CONFIG_DIR": 7}),
            json!("CLAUDE_CONFIG_DIR"),
        ];
        for env in refused {
            assert_eq!(env_add(&env, &home), None, "{env}");
            let e = handoff_params(&json!({"envAdd": env}), &home).unwrap_err();
            assert_eq!(e.code, "E_BADPARAM");
        }
        // seed, marker and claudeResume within their limits.
        let big = "x".repeat(SEED_MAX + 1);
        let long = "x".repeat(MARKER_MAX + 1);
        let many: Vec<String> = (0..=RESUME_ARGS_MAX).map(|i| format!("a{i}")).collect();
        let wide = "x".repeat(RESUME_ARG_MAX + 1);
        let bad = [
            json!({"seed": big}),
            json!({"seed": 3}),
            json!({"seedMarker": long}),
            json!({"claudeResume": {"sessionId": "not-a-uuid"}}),
            json!({"claudeResume": {"sessionId": sid, "args": many}}),
            json!({"claudeResume": {"sessionId": sid, "args": [wide]}}),
            json!({"claudeResume": {"sessionId": sid, "args": [7]}}),
            json!({"claudeResume": {"sessionId": sid, "cmd": "claude a"}}),
            json!({"claudeResume": {"sessionId": sid, "fork": "yes"}}),
            json!({"claudeResume": {"sessionId": sid, "fromPath": "relative.jsonl"}}),
        ];
        for p in bad {
            let e = handoff_params(&p, &home).unwrap_err();
            assert_eq!(e.code, "E_BADPARAM", "{p}");
        }
        let plain = claude_resume(&json!({"sessionId": sid})).unwrap();
        assert_eq!(plain, json!({"sessionId": sid, "args": []}));
        assert!(valid_cmd("claude-glm_2.x"));
        assert!(!valid_cmd(""));
        assert!(!valid_cmd(&"c".repeat(65)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn create_records_the_creator_and_unknown_claim_modes_take() {
        let (core, base) = crate::svccore::test_core("ptyrpc-creator");
        let (tx, mut host) = unbounded_channel::<String>();
        let status = crate::ptyhost::Status {
            mode: "ptyd",
            version: "2.0.0".to_string(),
            pid: 7,
            started_at: 1,
        };
        let gen = core.host.connect(tx, status);
        ptysess::on_host_ready(&core, true, &json!({"pid": 7, "sessions": []}));
        let remote = |link: u64, client: &str, device_id: &str| Caller {
            local: false,
            device_id: device_id.to_string(),
            ..Caller::test(link, client)
        };
        // pty.create waits for the host's answer: it runs on another thread.
        let worker = {
            let core = core.clone();
            let mac = remote(2, "c2", "d_mac");
            std::thread::spawn(move || call(&core, "pty.create", &json!({}), &mac))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let spawn_id = loop {
            assert!(std::time::Instant::now() < deadline, "no spawn request");
            let Ok(line) = host.try_recv() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let frame: Value = serde_json::from_str(line.trim()).unwrap();
            if frame["op"] == "spawn" {
                break frame["id"].as_u64().unwrap();
            }
        };
        let meta = json!({"id": "p1", "title": "shell", "shell": "sh", "cwd": "/", "cols": 80,
            "rows": 24, "pid": 42, "createdAt": 1000, "exited": false});
        let res = json!({"t": "res", "id": spawn_id, "ok": true, "r": meta});
        crate::ptyhost::on_line(&core, gen, &res);
        let s = worker.join().unwrap().unwrap();
        assert_eq!(s["size"]["creator"]["deviceId"], "d_mac");
        assert_eq!(s["size"]["policy"], "rank");

        // An unknown mode is a plain claim: even a viewer takes the size.
        let phone = remote(4, "c4", "d_phone");
        let bogus = json!({"id": "p1", "cols": 90, "rows": 20, "mode": "bogus"});
        let s = call(&core, "pty.claimSize", &bogus, &phone).unwrap();
        assert_eq!(s["size"]["owner"]["clientId"], "c4");
        assert_eq!(s["size"]["owner"]["rank"], 0);
        let auto = json!({"id": "p1", "cols": 70, "rows": 20, "mode": "auto"});
        let other = remote(5, "c5", "d_tablet");
        let s = call(&core, "pty.claimSize", &auto, &other).unwrap();
        assert_eq!(s["size"]["owner"]["clientId"], "c4");
        assert_eq!(s["cols"], 90);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A core whose host is a ptyd with `claudeResume` that has the dormant terminal p1, with
    /// `handoff` as its handoff.json.
    struct GateRig {
        core: Arc<Core>,
        base: PathBuf,
        gen: u64,
        host: tokio::sync::mpsc::UnboundedReceiver<String>,
    }

    fn gate_rig(name: &str, handoff: Option<Value>) -> GateRig {
        let (core, base) = crate::svccore::test_core(name);
        if let Some(h) = handoff {
            let dir = crate::syncstore::sync_dir(&core);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("handoff.json"), h.to_string()).unwrap();
        }
        let (tx, host) = unbounded_channel::<String>();
        let status = crate::ptyhost::Status {
            mode: "ptyd",
            version: "2.2.0".to_string(),
            pid: 7,
            started_at: 1,
        };
        let gen = core.host.connect(tx, status);
        let dormant = json!({"id": "p1", "createdAt": 1, "cols": 80, "rows": 24, "exited": true,
            "dormant": {"reason": "restart", "restorable": true, "claude": true}});
        ptysess::on_host_ready(&core, true, &json!({"pid": 7, "sessions": [dormant]}));
        core.host.set_claude_resume(true);
        GateRig {
            core,
            base,
            gen,
            host,
        }
    }

    /// The host op of a `pty.restore` call with `params` (answered with a live meta).
    fn host_restore(rig: &mut GateRig, params: Value) -> Value {
        let worker = {
            let core = rig.core.clone();
            let me = Caller::test(1, "c1");
            std::thread::spawn(move || call(&core, "pty.restore", &params, &me))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let frame = loop {
            assert!(std::time::Instant::now() < deadline, "no restore request");
            let Ok(line) = rig.host.try_recv() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            let frame: Value = serde_json::from_str(line.trim()).unwrap();
            if frame["op"] == "restore" {
                break frame;
            }
        };
        let meta = json!({"id": "p1", "shell": "sh", "cwd": "/", "cols": 80, "rows": 24,
            "createdAt": 1, "exited": false});
        let res = json!({"t": "res", "id": frame["id"], "ok": true, "r": meta});
        crate::ptyhost::on_line(&rig.core, rig.gen, &res);
        worker.join().unwrap().unwrap();
        frame
    }

    #[test]
    fn a_restart_under_the_claude_gate_leaves_claude_waiting() {
        // Handoff off: a Restart sends no `resume` (ptyd types the resume line).
        let mut off = gate_rig("ptyrpc-gate-off", None);
        let f = host_restore(&mut off, json!({"id": "p1"}));
        assert!(f.get("resume").is_none(), "{f}");
        let _ = std::fs::remove_dir_all(&off.base);
        // Claude handoff on and this computer does not hold the conversation (another one may
        // have continued it meanwhile): the terminal waits for the gate, no resume line.
        let on = json!({"on": true, "terminals": true, "claude": true, "consentAt": 1});
        let mut rig = gate_rig("ptyrpc-gate-on", Some(on));
        let f = host_restore(&mut rig, json!({"id": "p1"}));
        assert_eq!(f["resume"], false, "{f}");
        // The caller's choice stands.
        let f = host_restore(&mut rig, json!({"id": "p1", "resume": true}));
        assert_eq!(f["resume"], true, "{f}");
        let _ = std::fs::remove_dir_all(&rig.base);
    }

    #[test]
    fn shells_of_this_pc_and_the_default() {
        let (core, base) = crate::svccore::test_core("ptyrpc-shells");
        let me = Caller::test(1, "c1");
        let v = call(&core, "pty.shells", &json!({}), &me).unwrap();
        let list = v["shells"].as_array().unwrap();
        for s in list {
            assert!(s["path"].is_string() && s["args"].is_array(), "{s}");
        }
        if cfg!(windows) {
            assert_eq!(v["default"], "powershell");
            assert_eq!(v["defaultShell"], "powershell.exe");
            assert!(list.iter().any(|s| s["id"] == "cmd"));
        }
        let config = core.config_dir.join("config.json");
        std::fs::write(&config, r#"{"defaultShell": "nu"}"#).unwrap();
        let v = call(&core, "pty.shells", &json!({}), &me).unwrap();
        assert_eq!(v["defaultShell"], "nu");
        assert_eq!(v["default"], Value::Null);
        let _ = std::fs::remove_dir_all(&base);
    }
}
