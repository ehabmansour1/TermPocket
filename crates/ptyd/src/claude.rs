//! Claude in a terminal (spec §4.8, D17): finding an interactive Claude among a shell's
//! descendants, its session id (hook file → Claude's pid file → argv), the flags a resume carries,
//! the lines typed into a shell (quoted per shell kind), the "New Claude terminal" settings file,
//! and the `termpocket-ptyd hook claude --dir <session>` subcommand.
//!
//! Text typed into a shell is injection-checked: ids must be UUIDs, control characters drop a
//! flag, and a shell we cannot quote for gets nothing typed (R20).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde_json::{json, Value};

use crate::procs::{self, ProcInfo, ProcTable};

/// The hook output of a Claude tab, in the session folder.
pub(crate) const HOOK_FILE: &str = "claude.json";
/// The `--settings` file of a Claude tab (hooks only).
pub(crate) const SETTINGS_FILE: &str = "claude-settings.json";
/// How long before `ending` a running Claude still counts at the end of the session (§4.8).
pub(crate) const STICKY_MS: u64 = 10_000;
const MAX_HOOK_INPUT: u64 = 64 * 1024;

/// How text is quoted when it is typed into a shell (from the shell's basename).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellKind {
    PowerShell,
    Cmd,
    Posix,
    Fish,
    /// nu, xonsh, wsl, anything unknown: nothing is typed.
    Other,
}

pub(crate) fn shell_kind(shell: &str) -> ShellKind {
    match procs::base_name(shell).as_str() {
        "powershell" | "pwsh" => ShellKind::PowerShell,
        "cmd" => ShellKind::Cmd,
        "sh" | "bash" | "zsh" | "dash" | "ksh" => ShellKind::Posix,
        "fish" => ShellKind::Fish,
        _ => ShellKind::Other,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ClaudeState {
    pub running: bool,
    pub session_id: Option<String>,
    pub source: &'static str,
    /// Carried flags (§4.8), as tokens: a flag, followed by its value when it takes one.
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
}

/// Flags re-passed on a resume; `true` = takes a value.
const CARRIED: [(&str, bool); 11] = [
    ("--model", true),
    ("--permission-mode", true),
    ("--dangerously-skip-permissions", false),
    ("--add-dir", true),
    ("--mcp-config", true),
    ("--plugin-dir", true),
    ("--agent", true),
    ("--allowedTools", true),
    ("--allowed-tools", true),
    ("--disallowedTools", true),
    ("--disallowed-tools", true),
];

/// argv of a non-interactive Claude (print mode, SDK children).
const NON_INTERACTIVE: [&str; 5] = [
    "-p",
    "--print",
    "--output-format",
    "--input-format",
    "--sdk-url",
];

/// `^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$` after lowercasing.
pub(crate) fn valid_uuid(s: &str) -> Option<String> {
    let l = s.to_ascii_lowercase();
    let groups: Vec<&str> = l.split('-').collect();
    let lens = [8, 4, 4, 4, 12];
    let ok = groups.len() == 5
        && groups
            .iter()
            .zip(lens)
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()));
    ok.then_some(l)
}

fn has_control(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn flag_of(arg: &str) -> &str {
    arg.split_once('=').map_or(arg, |(f, _)| f)
}

/// The Claude arguments of a process's argv: after the `cli.js` for `node …`, else after argv[0].
fn claude_args(argv: &[String]) -> &[String] {
    let pos = argv
        .iter()
        .position(|a| is_claude_script(a))
        .map_or(1, |p| p + 1);
    argv.get(pos..).unwrap_or(&[])
}

fn is_claude_script(a: &str) -> bool {
    let a = a.replace('\\', "/");
    a.contains("@anthropic-ai/claude-code") || a.contains("claude-code/cli.js")
}

/// Is this process Claude (the native binary, the macOS versioned binary, or node + cli.js)?
fn is_claude(p: &ProcInfo, argv: &[String], image: Option<&Path>) -> bool {
    let first = argv.first().map(String::as_str).unwrap_or("");
    if procs::base_name(&p.name) == "claude" || procs::base_name(first) == "claude" {
        return true;
    }
    let versions = "/.local/share/claude/versions/";
    let image = image
        .map(|i| i.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    if image.contains(versions) || first.replace('\\', "/").contains(versions) {
        return true;
    }
    procs::base_name(&p.name) == "node" && argv.iter().skip(1).any(|a| is_claude_script(a))
}

/// Only an interactive Claude counts: no print/SDK flags.
fn interactive(args: &[String]) -> bool {
    !args.iter().any(|a| NON_INTERACTIVE.contains(&flag_of(a)))
}

/// A process between the shell and Claude that only starts Claude. `parent` is the process above
/// it: the next one in the chain, or the shell.
///
/// Git Bash on Windows puts two `bash.exe` between the session's shell and Claude: the shell
/// (`Git\bin\bash.exe`) only runs `usr\bin\bash.exe` with the same arguments, and MSYS starts a
/// native program from a forked copy of bash that waits for it (its argv is the bare image path).
/// Neither has `-c`, so on Windows a shell whose parent is the same shell counts as well.
fn is_launcher(p: &ProcInfo, argv: &[String], parent: Option<&ProcInfo>) -> bool {
    let name = procs::base_name(&p.name);
    match name.as_str() {
        "cmd" => argv
            .iter()
            .skip(1)
            .any(|a| a.to_lowercase().contains("claude")),
        "node" | "npx" | "bun" | "bunx" | "env" => true,
        "sh" | "bash" | "zsh" => {
            argv.iter().any(|a| a == "-c")
                || (cfg!(windows) && parent.is_some_and(|q| procs::base_name(&q.name) == name))
        }
        _ => false,
    }
}

/// Carried flags of a Claude argv (§4.8); a value with a control character drops its flag.
pub(crate) fn carried_flags(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        // Anything else (`--settings` is re-created on every resume) is dropped.
        let Some(&(name, takes)) = CARRIED.iter().find(|(n, _)| *n == flag) else {
            continue;
        };
        if !takes {
            out.push(name.to_string());
            continue;
        }
        let value = match inline {
            Some(v) => v,
            None => match args.get(i) {
                Some(v) if !v.starts_with('-') || v.len() == 1 => {
                    i += 1;
                    v.clone()
                }
                _ => continue,
            },
        };
        if value.is_empty() || has_control(&value) {
            continue;
        }
        out.push(name.to_string());
        out.push(value);
    }
    out
}

/// The session id named on a Claude argv (`--session-id`, `--resume`, `-r`; UUIDs only).
pub(crate) fn argv_session_id(args: &[String]) -> Option<String> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) => (f, Some(v.to_string())),
            None => (a.as_str(), None),
        };
        if matches!(flag, "--session-id" | "--resume" | "-r") {
            let v = inline.or_else(|| args.get(i).cloned());
            if let Some(id) = v.as_deref().and_then(valid_uuid) {
                return Some(id);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------------------------

/// The last running state seen per session folder, with its time (the sticky rule, §4.8).
static STICKY: Mutex<Option<HashMap<PathBuf, (ClaudeState, u64)>>> = Mutex::new(None);

fn remember(session_dir: &Path, st: &ClaudeState) {
    let mut g = STICKY.lock().unwrap_or_else(PoisonError::into_inner);
    let map = g.get_or_insert_with(HashMap::new);
    let now = tp_ipc::util::now_ms();
    // Only a sighting shortly before `ending` matters: old entries (ended sessions) go.
    map.retain(|_, (_, at)| at.saturating_add(60 * STICKY_MS) >= now);
    map.insert(session_dir.to_path_buf(), (st.clone(), now));
}

/// Forget a session.
#[cfg(test)]
pub(crate) fn forget(session_dir: &Path) {
    let mut g = STICKY.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(map) = g.as_mut() {
        map.remove(session_dir);
    }
}

/// The Claude state at the end of a session: the current one when Claude still runs, else the
/// last running state seen within 10 s before `ending_at` (shutdown may kill Claude first).
pub(crate) fn end_state(
    session_dir: &Path,
    now: Option<ClaudeState>,
    ending_at: u64,
) -> Option<ClaudeState> {
    if let Some(st) = now.filter(|s| s.running) {
        return Some(st);
    }
    let (st, at) = {
        let g = STICKY.lock().unwrap_or_else(PoisonError::into_inner);
        g.as_ref()?.get(session_dir)?.clone()
    };
    if !sticky_applies(at, ending_at) {
        return None;
    }
    // The user quit Claude (SessionEnd `prompt_input_exit`) after that sighting and before the
    // shutdown began: no resume.
    let text = std::fs::read_to_string(session_dir.join(HOOK_FILE)).unwrap_or_default();
    (!user_quit_between(&text, at, ending_at)).then_some(st)
}

/// Does the hook file say the user quit Claude (`prompt_input_exit`) at or after `seen_at` (a
/// Claude started again later is a new sighting) and before `ending_at`?
fn user_quit_between(hook_text: &str, seen_at: u64, ending_at: u64) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(hook_text) else {
        return false;
    };
    v.get("event").and_then(Value::as_str) == Some("SessionEnd")
        && v.get("reason").and_then(Value::as_str) == Some("prompt_input_exit")
        && v.get("at")
            .and_then(Value::as_u64)
            .is_some_and(|at| at >= seen_at && at < ending_at)
}

fn sticky_applies(seen_at: u64, ending_at: u64) -> bool {
    ending_at > 0 && seen_at.saturating_add(STICKY_MS) >= ending_at
}

/// Find the outermost interactive Claude below `shell_pid` and its session id. None when no
/// Claude runs (or its hook says the session ended).
pub(crate) fn detect(t: &ProcTable, shell_pid: u32, session_dir: &Path) -> Option<ClaudeState> {
    let mut argv_cache: HashMap<u32, Vec<String>> = HashMap::new();
    let mut argv_of = |pid: u32| -> Vec<String> {
        argv_cache
            .entry(pid)
            .or_insert_with(|| procs::command_line(pid).unwrap_or_default())
            .clone()
    };
    for k in t.descendants(shell_pid) {
        let argv = argv_of(k.pid);
        let image = tp_ipc::util::process_image(k.pid);
        if !is_claude(&k, &argv, image.as_deref()) {
            continue;
        }
        let args = claude_args(&argv).to_vec();
        if !interactive(&args) {
            continue;
        }
        let Some(chain) = t.chain_to(k.pid, shell_pid) else {
            continue;
        };
        let launchers = chain.iter().enumerate().all(|(i, p)| {
            let parent = chain.get(i + 1).or_else(|| t.get(shell_pid));
            is_launcher(p, &argv_of(p.pid), parent)
        });
        if !launchers {
            continue;
        }
        let st = identify(&k, &args, session_dir)?;
        remember(session_dir, &st);
        return Some(st);
    }
    None
}

/// The session id and folder of a running Claude: hook → pid file → argv.
fn identify(k: &ProcInfo, args: &[String], session_dir: &Path) -> Option<ClaudeState> {
    let start_ms = procs::start_ms(&k.start).unwrap_or(0);
    let flags = carried_flags(args);
    let own_cwd = || crate::cwd::process_cwd(k.pid);
    match read_hook(session_dir, start_ms) {
        Some(Hook::End) => return None,
        Some(Hook::Start { id, cwd }) => {
            return Some(ClaudeState {
                running: true,
                session_id: Some(id),
                source: "hook",
                args: flags,
                cwd: cwd.or_else(own_cwd),
            });
        }
        None => {}
    }
    if let Some((id, cwd)) = read_pid_file(k) {
        return Some(ClaudeState {
            running: true,
            session_id: Some(id),
            source: "pidfile",
            args: flags,
            cwd: cwd.or_else(own_cwd),
        });
    }
    Some(ClaudeState {
        running: true,
        session_id: argv_session_id(args),
        source: "argv",
        args: flags,
        cwd: own_cwd(),
    })
}

enum Hook {
    Start { id: String, cwd: Option<PathBuf> },
    End,
}

/// The hook file, accepted only if written at or after the Claude process start − 2 s.
fn read_hook(session_dir: &Path, start_ms: u64) -> Option<Hook> {
    let text = std::fs::read_to_string(session_dir.join(HOOK_FILE)).ok()?;
    parse_hook(&text, start_ms)
}

fn parse_hook(text: &str, start_ms: u64) -> Option<Hook> {
    let v: Value = serde_json::from_str(text).ok()?;
    let at = v.get("at").and_then(Value::as_u64)?;
    if at.saturating_add(2000) < start_ms {
        return None;
    }
    match v.get("event").and_then(Value::as_str)? {
        "SessionStart" => {
            let id = v
                .get("sessionId")
                .and_then(Value::as_str)
                .and_then(valid_uuid)?;
            let cwd = v.get("cwd").and_then(Value::as_str).map(PathBuf::from);
            Some(Hook::Start { id, cwd })
        }
        "SessionEnd" => Some(Hook::End),
        _ => None,
    }
}

/// Claude's own `<cfg>/sessions/<pid>.json` (internal format, checked on 2.1.357).
fn read_pid_file(k: &ProcInfo) -> Option<(String, Option<PathBuf>)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(d) = procs::env_var(k.pid, "CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    if let Some(d) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        dirs.push(PathBuf::from(d));
    }
    dirs.push(crate::cwd::home_dir().join(".claude"));
    dirs.iter().find_map(|d| {
        let text =
            std::fs::read_to_string(d.join("sessions").join(format!("{}.json", k.pid))).ok()?;
        parse_pid_file(&text, k)
    })
}

fn parse_pid_file(text: &str, k: &ProcInfo) -> Option<(String, Option<PathBuf>)> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v.get("pid").and_then(Value::as_u64) != Some(u64::from(k.pid)) {
        return None;
    }
    let fresh = if cfg!(windows) {
        let ps = match v.get("procStart") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return None,
        };
        ps == k.start
    } else {
        let started = v.get("startedAt").and_then(Value::as_u64)?;
        started.saturating_add(5000) >= procs::start_ms(&k.start).unwrap_or(0)
    };
    if !fresh {
        return None;
    }
    let id = v
        .get("sessionId")
        .and_then(Value::as_str)
        .and_then(valid_uuid)?;
    let cwd = v.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    Some((id, cwd))
}

// ---------------------------------------------------------------------------------------------
// meta.json form (`meta.claude`)
// ---------------------------------------------------------------------------------------------

/// `meta.claude` as stored: `{running, sessionId, source, args, cwd, seenAt}`.
pub(crate) fn to_json(st: &ClaudeState, seen_at: u64) -> Value {
    json!({
        "running": st.running,
        "sessionId": st.session_id,
        "source": st.source,
        "args": st.args,
        "cwd": st.cwd.as_ref().map(|c| c.to_string_lossy().into_owned()),
        "seenAt": seen_at,
    })
}

pub(crate) fn from_json(v: &Value) -> Option<ClaudeState> {
    let source = match v.get("source").and_then(Value::as_str) {
        Some("hook") => "hook",
        Some("pidfile") => "pidfile",
        Some("profile") => "profile",
        _ => "argv",
    };
    let args = v
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some(ClaudeState {
        running: v.get("running").and_then(Value::as_bool)?,
        session_id: v
            .get("sessionId")
            .and_then(Value::as_str)
            .and_then(valid_uuid),
        source,
        args,
        cwd: v.get("cwd").and_then(Value::as_str).map(PathBuf::from),
    })
}

// ---------------------------------------------------------------------------------------------
// Typed lines
// ---------------------------------------------------------------------------------------------

/// Quote one value for a shell kind; None drops it (a character that shell would interpret).
pub(crate) fn quote(kind: ShellKind, s: &str) -> Option<String> {
    if has_control(s) {
        return None;
    }
    match kind {
        ShellKind::PowerShell => {
            let mut out = String::from("'");
            for c in s.chars() {
                if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('\'');
            Some(out)
        }
        ShellKind::Cmd => {
            if s.contains(['"', '%', '!', '^']) {
                return None;
            }
            Some(format!("\"{s}\""))
        }
        ShellKind::Posix => Some(format!("'{}'", s.replace('\'', "'\\''"))),
        ShellKind::Fish => {
            if s.contains('\\') {
                return None;
            }
            Some(format!("'{}'", s.replace('\'', "'\\''")))
        }
        ShellKind::Other => None,
    }
}

/// The carried flags, quoted for `kind`; a flag whose value cannot be quoted is dropped.
fn quoted_flags(kind: ShellKind, args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(flag) = args.get(i) {
        i += 1;
        let Some(&(name, takes)) = CARRIED.iter().find(|(n, _)| n == flag) else {
            continue;
        };
        if !takes {
            out.push(name.to_string());
            continue;
        }
        let Some(value) = args.get(i) else {
            break;
        };
        i += 1;
        if let Some(q) = quote(kind, value) {
            out.push(name.to_string());
            out.push(q);
        }
    }
    out
}

/// The settings file of a Claude tab: SessionStart/SessionEnd hooks that run
/// `"<exe>" hook claude --dir "<session dir>"`, one double-quoted string with `/` separators (R13).
pub(crate) fn settings_json(exe: &Path, session_dir: &Path) -> Value {
    let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let command = format!(
        "\"{}\" hook claude --dir \"{}\"",
        slash(exe),
        slash(session_dir)
    );
    let entry = json!([{"hooks": [{"type": "command", "command": command}]}]);
    json!({"hooks": {"SessionStart": entry.clone(), "SessionEnd": entry}})
}

fn write_settings(exe: &Path, session_dir: &Path) -> Result<PathBuf, String> {
    let file = session_dir.join(SETTINGS_FILE);
    let text = serde_json::to_string_pretty(&settings_json(exe, session_dir))
        .map_err(|e| e.to_string())?;
    tp_ipc::util::atomic_write(&file, text.as_bytes())?;
    Ok(file)
}

/// "New Claude terminal" (§4.8): writes the settings file and returns the line to type
/// (`claude --session-id <uuid> --settings <file>\r`) and the new session id.
pub(crate) fn profile_line(
    kind: ShellKind,
    session_dir: &Path,
    exe: &Path,
) -> Result<(String, String), String> {
    if kind == ShellKind::Other {
        return Err("cannot start Claude in this shell".into());
    }
    let id = uuid::Uuid::new_v4().to_string();
    let file = write_settings(exe, session_dir)?;
    let file = quote(kind, &file.to_string_lossy())
        .ok_or_else(|| "the session folder cannot be typed into this shell".to_string())?;
    Ok((format!("claude --session-id {id} --settings {file}\r"), id))
}

/// The resume line (§5.3): `claude --resume <id> [carried flags] --settings <file>\r`.
/// None when nothing may be typed (unknown shell, no valid id).
pub(crate) fn resume_line(
    kind: ShellKind,
    st: &ClaudeState,
    session_dir: &Path,
    exe: &Path,
) -> Option<String> {
    if kind == ShellKind::Other {
        return None;
    }
    let id = st.session_id.as_deref().and_then(valid_uuid)?;
    let mut line = format!("claude --resume {id}");
    for t in quoted_flags(kind, &st.args) {
        line.push(' ');
        line.push_str(&t);
    }
    if let Some(file) = write_settings(exe, session_dir)
        .ok()
        .and_then(|f| quote(kind, &f.to_string_lossy()))
    {
        line.push_str(" --settings ");
        line.push_str(&file);
    }
    line.push('\r');
    Some(line)
}

// ---------------------------------------------------------------------------------------------
// `termpocket-ptyd hook claude --dir <session dir>`
// ---------------------------------------------------------------------------------------------

/// The hook subcommand. Reads the hook input (≤ 64 KiB JSON) from stdin and writes
/// `<dir>/claude.json`. Always exits 0 and never writes to stdout: a hook must not disturb Claude.
pub(crate) fn run_hook(args: &[String]) -> i32 {
    let mut input = String::new();
    let _ = std::io::stdin()
        .take(MAX_HOOK_INPUT)
        .read_to_string(&mut input);
    let _ = write_hook(args, &input, tp_ipc::util::now_ms());
    0
}

fn write_hook(args: &[String], input: &str, now: u64) -> Option<()> {
    // `claude --dir <d>`, with or without the `hook` word in front (however main.rs slices argv).
    let args = match args.first().map(String::as_str) {
        Some("hook") => args.get(1..)?,
        _ => args,
    };
    if args.first().map(String::as_str) != Some("claude") {
        return None;
    }
    let pos = args.iter().position(|a| a == "--dir")?;
    let dir = PathBuf::from(args.get(pos + 1)?);
    if !dir.join("meta.json").is_file() {
        return None;
    }
    let parent = dir.parent()?.file_name()?.to_string_lossy().to_lowercase();
    if parent != "sessions" {
        return None;
    }
    let v: Value = serde_json::from_str(input).ok()?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let event = s("hook_event_name").or_else(|| s("hookEventName"))?;
    if event != "SessionStart" && event != "SessionEnd" {
        return None;
    }
    let out = json!({
        "event": event,
        "sessionId": s("session_id").or_else(|| s("sessionId")),
        "transcriptPath": s("transcript_path").or_else(|| s("transcriptPath")),
        "cwd": s("cwd"),
        "source": s("source"),
        "reason": s("reason"),
        "at": now,
    });
    tp_ipc::util::atomic_write(&dir.join(HOOK_FILE), out.to_string().as_bytes()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn proc_(pid: u32, ppid: u32, name: &str, start: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            name: name.into(),
            start: start.into(),
        }
    }

    #[test]
    fn uuid_validation() {
        assert_eq!(valid_uuid(&ID.to_uppercase()).as_deref(), Some(ID));
        assert!(valid_uuid("0f8fad5b-d9cb-469f-a165-70867728950").is_none());
        assert!(valid_uuid("0f8fad5b-d9cb-469f-a165-70867728950g").is_none());
        assert!(valid_uuid("x; rm -rf ~").is_none());
    }

    #[test]
    fn argv_parsing() {
        assert_eq!(
            argv_session_id(&strings(&["--session-id", ID])).as_deref(),
            Some(ID)
        );
        assert_eq!(argv_session_id(&strings(&["-r", ID])).as_deref(), Some(ID));
        assert_eq!(
            argv_session_id(&strings(&[&format!("--resume={ID}")])).as_deref(),
            Some(ID)
        );
        assert_eq!(argv_session_id(&strings(&["--continue"])), None);
        assert_eq!(argv_session_id(&strings(&["--resume"])), None);
        assert_eq!(argv_session_id(&strings(&["--resume", "not-a-uuid"])), None);
        let node = strings(&[
            "node",
            "C:\\npm\\node_modules\\@anthropic-ai\\claude-code\\cli.js",
            "-r",
            ID,
        ]);
        assert_eq!(claude_args(&node), &strings(&["-r", ID])[..]);
        assert_eq!(
            claude_args(&strings(&["claude", "--model", "opus"])),
            &strings(&["--model", "opus"])[..]
        );
    }

    #[test]
    fn carried_flags_table() {
        let args = strings(&[
            "--model",
            "opus",
            "--add-dir",
            "..",
            "--add-dir=../b",
            "--dangerously-skip-permissions",
            "--verbose",
            "--permission-mode",
            "plan",
            "--mcp-config",
            "x.json",
            "--plugin-dir",
            "p",
            "--agent",
            "a",
            "--allowedTools",
            "Bash",
            "--allowed-tools",
            "Edit",
            "--disallowedTools",
            "Web",
            "--disallowed-tools",
            "Read",
            "--settings",
            "s.json",
            "--continue",
            "--model",
            "bad\u{1b}[2J",
            "--agent",
            "x\ny",
            "--resume",
            ID,
        ]);
        let got = carried_flags(&args);
        assert_eq!(
            got,
            strings(&[
                "--model",
                "opus",
                "--add-dir",
                "..",
                "--add-dir",
                "../b",
                "--dangerously-skip-permissions",
                "--permission-mode",
                "plan",
                "--mcp-config",
                "x.json",
                "--plugin-dir",
                "p",
                "--agent",
                "a",
                "--allowedTools",
                "Bash",
                "--allowed-tools",
                "Edit",
                "--disallowedTools",
                "Web",
                "--disallowed-tools",
                "Read",
            ])
        );
        assert!(
            carried_flags(&strings(&["--model", "a\u{85}b"])).is_empty(),
            "C1 control"
        );
    }

    #[test]
    fn quoting_per_shell() {
        use ShellKind::*;
        assert_eq!(quote(PowerShell, "it's").as_deref(), Some("'it''s'"));
        assert_eq!(
            quote(PowerShell, "a\u{2018}b\u{201B}").as_deref(),
            Some("'a\u{2018}\u{2018}b\u{201B}\u{201B}'")
        );
        assert_eq!(
            quote(PowerShell, "a\u{2019}\u{201A}").as_deref(),
            Some("'a\u{2019}\u{2019}\u{201A}\u{201A}'")
        );
        assert_eq!(quote(Cmd, "C:\\a b").as_deref(), Some("\"C:\\a b\""));
        assert_eq!(quote(Cmd, "%PATH%"), None);
        assert_eq!(quote(Cmd, "a!b"), None);
        assert_eq!(quote(Cmd, "a^b"), None);
        assert_eq!(quote(Cmd, "a\"b"), None);
        assert_eq!(quote(Posix, "it's").as_deref(), Some("'it'\\''s'"));
        assert_eq!(quote(Fish, "it's").as_deref(), Some("'it'\\''s'"));
        assert_eq!(quote(Fish, "a\\b"), None);
        assert_eq!(quote(Posix, "a\u{3}b"), None, "control characters");
        assert_eq!(quote(Other, "x"), None);
        assert_eq!(
            shell_kind("C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe"),
            PowerShell
        );
        assert_eq!(shell_kind("pwsh"), PowerShell);
        assert_eq!(shell_kind("CMD.EXE"), Cmd);
        assert_eq!(shell_kind("/bin/zsh"), Posix);
        assert_eq!(shell_kind("/usr/local/bin/fish"), Fish);
        assert_eq!(shell_kind("nu"), Other);
        assert_eq!(shell_kind("wsl.exe"), Other);
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("tp-ptyd-claude-{name}-{}", std::process::id()))
            .join("sessions")
            .join("0123456789abcdef0123456789abcdef");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn resume_and_profile_lines() {
        let d = temp("lines");
        let exe = PathBuf::from(if cfg!(windows) {
            r"C:\Users\A B\termpocket-ptyd.exe"
        } else {
            "/A B/ptyd"
        });
        let st = ClaudeState {
            running: true,
            session_id: Some(ID.into()),
            source: "pidfile",
            args: strings(&[
                "--model",
                "opus",
                "--add-dir",
                "%TEMP%",
                "--dangerously-skip-permissions",
            ]),
            cwd: None,
        };
        let line = resume_line(ShellKind::Cmd, &st, &d, &exe).unwrap();
        let settings = d.join(SETTINGS_FILE).to_string_lossy().into_owned();
        assert_eq!(
            line,
            format!("claude --resume {ID} --model \"opus\" --dangerously-skip-permissions --settings \"{settings}\"\r")
        );
        let line = resume_line(ShellKind::PowerShell, &st, &d, &exe).unwrap();
        assert!(line.starts_with(&format!("claude --resume {ID} --model 'opus' --add-dir '%TEMP%' --dangerously-skip-permissions --settings '")));
        assert!(
            resume_line(ShellKind::Other, &st, &d, &exe).is_none(),
            "unknown shell: nothing typed"
        );
        let bad = ClaudeState {
            session_id: Some("../etc".into()),
            ..st.clone()
        };
        assert!(resume_line(ShellKind::Posix, &bad, &d, &exe).is_none());
        let (line, id) = profile_line(ShellKind::Posix, &d, &exe).unwrap();
        assert!(valid_uuid(&id).is_some());
        assert!(
            line.starts_with(&format!("claude --session-id {id} --settings '"))
                && line.ends_with("'\r")
        );
        assert!(profile_line(ShellKind::Other, &d, &exe).is_err());
    }

    #[test]
    fn settings_shape() {
        let exe = PathBuf::from(
            r"C:\Users\A B\AppData\Local\TermPocketData\runtime\ptyd-2.0.0\termpocket-ptyd.exe",
        );
        let dir = PathBuf::from(r"C:\Users\A B\AppData\Local\TermPocketData\sessions\abc");
        let v = settings_json(&exe, &dir);
        for ev in ["SessionStart", "SessionEnd"] {
            let hook = &v["hooks"][ev][0]["hooks"][0];
            assert_eq!(hook["type"], "command");
            let cmd = hook["command"].as_str().unwrap();
            if cfg!(windows) {
                assert_eq!(
                    cmd,
                    "\"C:/Users/A B/AppData/Local/TermPocketData/runtime/ptyd-2.0.0/termpocket-ptyd.exe\" hook claude --dir \"C:/Users/A B/AppData/Local/TermPocketData/sessions/abc\""
                );
            }
            assert!(hook.get("args").is_none());
            assert_eq!(hook.as_object().unwrap().len(), 2);
        }
    }

    #[test]
    fn interactive_only_and_launchers() {
        let t = ProcTable::from_vec(vec![
            proc_(10, 1, "cmd.exe", "100"),
            proc_(11, 10, "node.exe", "110"),
        ]);
        let claude_node = proc_(11, 10, "node.exe", "110");
        let argv = strings(&[
            "node",
            "/x/@anthropic-ai/claude-code/cli.js",
            "--model",
            "opus",
        ]);
        assert!(is_claude(&claude_node, &argv, None));
        assert!(interactive(claude_args(&argv)));
        for flag in [
            "-p",
            "--print",
            "--output-format=stream-json",
            "--input-format",
            "--sdk-url",
        ] {
            let mut a = argv.clone();
            a.push(flag.into());
            assert!(!interactive(claude_args(&a)), "{flag}");
        }
        assert!(!is_claude(
            &proc_(5, 1, "node.exe", "1"),
            &strings(&["node", "app.js"]),
            None
        ));
        let mac = Path::new("/Users/u/.local/share/claude/versions/2.1.357");
        assert!(is_claude(
            &proc_(6, 1, "2.1.357", "1"),
            &strings(&["2.1.357"]),
            Some(mac)
        ));
        // Launchers: cmd running claude.cmd, sh -c; a dev server (node app.js) is not one.
        assert!(is_launcher(
            &proc_(1, 0, "cmd.exe", "1"),
            &strings(&["cmd.exe", "/c", "claude.cmd"]),
            None
        ));
        assert!(!is_launcher(
            &proc_(1, 0, "cmd.exe", "1"),
            &strings(&["cmd.exe", "/c", "build.cmd"]),
            None
        ));
        assert!(is_launcher(
            &proc_(1, 0, "bash", "1"),
            &strings(&["bash", "-c", "claude"]),
            None
        ));
        assert!(!is_launcher(
            &proc_(1, 0, "python.exe", "1"),
            &strings(&["python", "x.py"]),
            None
        ));
        assert_eq!(t.chain_to(11, 10).map(|c| c.len()), Some(0));
    }

    #[test]
    fn git_bash_chain_on_windows() {
        // ptyd → Git\bin\bash.exe (the shell) → usr\bin\bash.exe (same arguments) → the MSYS fork
        // that runs a native program (bare argv) → claude.exe: seen on a Windows 10 PC.
        let t = ProcTable::from_vec(vec![
            proc_(10, 1, "bash.exe", "100"),
            proc_(11, 10, "bash.exe", "110"),
            proc_(12, 11, "bash.exe", "120"),
            proc_(13, 12, "claude.exe", "130"),
            proc_(20, 1, "pwsh.exe", "100"),
            proc_(21, 20, "bash.exe", "110"),
        ]);
        let chain = t.chain_to(13, 10).unwrap_or_default();
        let pids: Vec<u32> = chain.iter().map(|p| p.pid).collect();
        assert_eq!(pids, vec![12, 11]);
        const BASH: &str = "C:\\Git\\usr\\bin\\bash.exe";
        let fork = strings(&[BASH]);
        let inner = strings(&[BASH, "--login", "-i"]);
        assert_eq!(is_launcher(&chain[0], &fork, chain.get(1)), cfg!(windows));
        assert_eq!(is_launcher(&chain[1], &inner, t.get(10)), cfg!(windows));
        // A bash the user started from PowerShell is a shell of its own, not a launcher.
        let own = proc_(21, 20, "bash.exe", "110");
        assert!(!is_launcher(&own, &inner, t.get(20)));
        assert!(!is_launcher(&chain[1], &inner, None));
    }

    #[test]
    fn hook_and_pid_file_parsing() {
        let start = 1_766_400_000_000u64;
        let hook = format!(
            r#"{{"event":"SessionStart","sessionId":"{ID}","cwd":"/w","at":{}}}"#,
            start - 1000
        );
        assert!(matches!(parse_hook(&hook, start), Some(Hook::Start { .. })));
        let old = format!(
            r#"{{"event":"SessionStart","sessionId":"{ID}","at":{}}}"#,
            start - 5000
        );
        assert!(
            parse_hook(&old, start).is_none(),
            "written before this Claude started"
        );
        let end = format!(
            r#"{{"event":"SessionEnd","sessionId":"{ID}","reason":"other","at":{}}}"#,
            start + 10
        );
        assert!(matches!(parse_hook(&end, start), Some(Hook::End)));

        // Fixture with the keys Claude Code 2.1.357 writes.
        let (k, file) = if cfg!(windows) {
            let k = proc_(4242, 1, "claude.exe", "134100000000000000");
            let f = format!(
                r#"{{"pid":4242,"sessionId":"{ID}","cwd":"C:\\w","startedAt":1766400000000,"procStart":"134100000000000000","version":"2.1.357","kind":"interactive","entrypoint":"cli","status":"idle","updatedAt":1766400000500}}"#
            );
            (k, f)
        } else {
            let k = proc_(4242, 1, "claude", "1766400000.000000");
            let f = format!(
                r#"{{"pid":4242,"sessionId":"{ID}","cwd":"/w","startedAt":1766400000100,"procStart":"x","version":"2.1.357","kind":"interactive","entrypoint":"cli","status":"busy","updatedAt":1766400000500}}"#
            );
            (k, f)
        };
        let (id, cwd) = parse_pid_file(&file, &k).unwrap();
        assert_eq!(id, ID);
        assert!(cwd.is_some());
        let other = ProcInfo {
            pid: 4243,
            ..k.clone()
        };
        assert!(parse_pid_file(&file, &other).is_none(), "another pid");
        let reused = ProcInfo {
            start: if cfg!(windows) {
                "134100000000000001".into()
            } else {
                "1766400100.000000".into()
            },
            ..k
        };
        assert!(parse_pid_file(&file, &reused).is_none(), "pid reuse");
    }

    #[test]
    fn proc_start_check_against_our_own_process() {
        let me = std::process::id();
        let start = tp_ipc::util::process_start(me).unwrap();
        let k = ProcInfo {
            pid: me,
            ppid: 0,
            name: "x".into(),
            start: start.clone(),
        };
        let ms = procs::start_ms(&start).unwrap();
        let f =
            format!(r#"{{"pid":{me},"sessionId":"{ID}","procStart":"{start}","startedAt":{ms}}}"#);
        assert!(parse_pid_file(&f, &k).is_some());
    }

    #[test]
    fn sticky_end_rule() {
        let d = PathBuf::from("sticky-test-session");
        let st = ClaudeState {
            running: true,
            session_id: Some(ID.into()),
            source: "argv",
            args: vec![],
            cwd: None,
        };
        remember(&d, &st);
        let now = tp_ipc::util::now_ms();
        assert_eq!(
            end_state(&d, None, now + 5_000),
            Some(st.clone()),
            "seen 5 s before ending"
        );
        assert_eq!(
            end_state(&d, None, now + 60_000),
            None,
            "seen long before ending"
        );
        let current = ClaudeState {
            session_id: None,
            ..st.clone()
        };
        assert_eq!(
            end_state(&d, Some(current.clone()), now + 60_000),
            Some(current)
        );
        assert!(sticky_applies(1000, 11_000));
        assert!(!sticky_applies(1000, 11_001));
        assert!(!sticky_applies(1000, 0));
        forget(&d);
        assert_eq!(end_state(&d, None, now), None);
        // The user quit Claude before the shutdown: the sticky state does not resume it.
        let quit = format!(
            r#"{{"event":"SessionEnd","reason":"prompt_input_exit","at":{}}}"#,
            now + 2000
        );
        assert!(user_quit_between(&quit, now, now + 5_000));
        assert!(
            !user_quit_between(&quit, now, now + 500),
            "after ending began: shutdown, not the user"
        );
        assert!(
            !user_quit_between(&quit, now + 3000, now + 5_000),
            "Claude ran again after the quit"
        );
        let killed = format!(
            r#"{{"event":"SessionEnd","reason":"other","at":{}}}"#,
            now + 2000
        );
        assert!(!user_quit_between(&killed, now, now + 5_000));
        assert!(!user_quit_between("", now, now + 5_000));
        let dir = std::env::temp_dir().join(format!("tp-ptyd-claude-quit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        remember(&dir, &st);
        assert_eq!(end_state(&dir, None, now + 5_000), Some(st.clone()));
        std::fs::write(dir.join(HOOK_FILE), &quit).unwrap();
        assert_eq!(end_state(&dir, None, now + 5_000), None);
        forget(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let disk = to_json(&st, 7);
        assert_eq!(disk["seenAt"], 7);
        assert_eq!(from_json(&disk), Some(st));
    }

    #[test]
    fn hook_subcommand() {
        let d = temp("hook");
        let dir = d.to_string_lossy().replace('\\', "/");
        let input = format!(
            r#"{{"session_id":"{ID}","transcript_path":"/t.jsonl","cwd":"/w","hook_event_name":"SessionStart","source":"startup"}}"#
        );
        let args = strings(&["claude", "--dir", &dir]);
        assert!(write_hook(&args, &input, 5).is_none(), "no meta.json yet");
        std::fs::write(d.join("meta.json"), "{}").unwrap();
        assert!(write_hook(&args, &input, 5).is_some());
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(d.join(HOOK_FILE)).unwrap()).unwrap();
        assert_eq!(v["event"], "SessionStart");
        assert_eq!(v["sessionId"], ID);
        assert_eq!(v["at"], 5);
        assert!(write_hook(&strings(&["hook", "claude", "--dir", &dir]), &input, 6).is_some());
        assert!(write_hook(&strings(&["hook"]), &input, 6).is_none());
        assert!(write_hook(&strings(&["claude", "--dir"]), &input, 6).is_none());
        let bad = d.parent().unwrap().parent().unwrap().to_path_buf();
        std::fs::write(bad.join("meta.json"), "{}").unwrap();
        let _ = std::fs::remove_file(bad.join(HOOK_FILE));
        assert!(write_hook(
            &strings(&["claude", "--dir", &bad.to_string_lossy()]),
            &input,
            5
        )
        .is_none());
        assert!(
            !bad.join(HOOK_FILE).exists(),
            "a folder outside sessions/ gets nothing"
        );
        let _ = std::fs::remove_dir_all(&bad);
    }
}
