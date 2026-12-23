//! Shells, their arguments and environments, and the JS coercions of `ptycore.js` (pipe v1 is
//! reproduced byte for byte, so `clampInt`, `String(x)`, `trim()` and `slice(0, 200)` keep their
//! JavaScript meaning).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::path::Path;

use serde_json::Value;

/// What the client asked for as `args`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ArgsSpec {
    /// No `args`: the shell's defaults (and the PowerShell integration, §4.7).
    Default,
    List(Vec<String>),
    /// A string: appended raw to the quoted file (node-pty's command-line form).
    Line(String),
}

impl ArgsSpec {
    /// From a v1/v2 `spawn` (`Array.isArray(a.args) ? a.args.map(String) : typeof a.args ===
    /// 'string' ? a.args : defaults`).
    pub(crate) fn from_value(v: Option<&Value>) -> ArgsSpec {
        match v {
            Some(Value::Array(items)) => {
                ArgsSpec::List(items.iter().map(|x| js_string(Some(x))).collect())
            }
            Some(Value::String(s)) => ArgsSpec::Line(s.clone()),
            _ => ArgsSpec::Default,
        }
    }

    /// As stored in `meta.json` `args` (null for the defaults).
    pub(crate) fn to_value(&self) -> Value {
        match self {
            ArgsSpec::Default => Value::Null,
            ArgsSpec::List(v) => Value::from(v.clone()),
            ArgsSpec::Line(s) => Value::from(s.clone()),
        }
    }
}

/// The resolved argument list of a process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Argv {
    List(Vec<String>),
    Line(String),
}

/// Where the environment of a new shell comes from (D13).
#[derive(Clone, Debug)]
pub(crate) enum EnvSpec {
    /// The user's fresh environment plus these entries (v2 `envAdd`).
    Fresh(Vec<(String, String)>),
    /// A v1 `spawn` with `env` (an old engine through the legacy face).
    Given(Vec<(String, String)>),
}

/// The session profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Profile {
    Shell,
    Claude,
}

impl Profile {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Profile::Shell => "shell",
            Profile::Claude => "claude",
        }
    }
}

// ------------------------------------------------------------------------------------------------
// JS coercions
// ------------------------------------------------------------------------------------------------

/// JS whitespace for `trim()` (WhiteSpace and LineTerminator).
fn js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// `String.prototype.trim`.
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(js_space)
}

/// `Number(s)` for a string.
fn js_str_number(s: &str) -> f64 {
    let t = js_trim(s);
    if t.is_empty() {
        return 0.0;
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = t.strip_prefix(prefix) {
            return match u64::from_str_radix(digits, radix) {
                Ok(n) if !digits.is_empty() => n as f64,
                _ => f64::NAN,
            };
        }
    }
    let plain = t
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E'));
    if !plain {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number(v)`; `None` is `undefined`.
pub(crate) fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => js_str_number(s),
        Some(Value::Array(_)) => js_str_number(&js_string(v)),
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `clampInt(v, min, max, NaN)`: `None` when the value is not a finite number.
pub(crate) fn clamp_int(v: Option<&Value>, min: i64, max: i64) -> Option<i64> {
    let n = js_number(v).floor();
    if !n.is_finite() {
        return None;
    }
    let n = n.clamp(min as f64, max as f64);
    Some(n as i64)
}

/// `String(v)`; `None` is `undefined`.
pub(crate) fn js_string(v: Option<&Value>) -> String {
    match v {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => js_number_text(n),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let parts: Vec<String> = items
                .iter()
                .map(|x| match x {
                    Value::Null => String::new(),
                    other => js_string(Some(other)),
                })
                .collect();
            parts.join(",")
        }
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

fn js_number_text(n: &serde_json::Number) -> String {
    if n.is_i64() || n.is_u64() {
        return n.to_string();
    }
    let f = n.as_f64().unwrap_or(f64::NAN);
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e21 {
        return format!("{f:.0}");
    }
    format!("{f}")
}

/// Length in UTF-16 units (JS `.length`).
pub(crate) fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, n)` in UTF-16 units; a cut through a surrogate pair gives U+FFFD (where JS would
/// keep a lone surrogate).
pub(crate) fn slice_utf16(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if used + w > n {
            if used < n {
                out.push('\u{fffd}');
            }
            break;
        }
        out.push(c);
        used += w;
    }
    out
}

/// `typeof v === 'string' && v.trim() ? v.trim().slice(0, 200) : None`.
pub(crate) fn clean_title(v: Option<&Value>) -> Option<String> {
    let t = js_trim(v?.as_str()?);
    (!t.is_empty()).then(|| slice_utf16(t, 200))
}

// ------------------------------------------------------------------------------------------------
// Shells
// ------------------------------------------------------------------------------------------------

/// `path.basename` of the host OS (Windows accepts both separators).
fn basename(p: &str) -> &str {
    let trimmed = if cfg!(windows) {
        p.trim_end_matches(['/', '\\'])
    } else {
        p.trim_end_matches('/')
    };
    let cut = if cfg!(windows) {
        trimmed.rfind(['/', '\\'])
    } else {
        trimmed.rfind('/')
    };
    match cut {
        Some(i) => trimmed.get(i + 1..).unwrap_or_default(),
        None => trimmed,
    }
}

fn strip_exe_ext(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat"] {
        if lower.ends_with(ext) {
            return name.get(..name.len() - ext.len()).unwrap_or(name);
        }
    }
    name
}

/// Git for Windows' bash (`…\Git\bin\bash.exe`, as `ptycore.js` `isGitBash`): on Windows only.
pub(crate) fn is_git_bash(shell: &str) -> bool {
    cfg!(windows) && git_bash_path(shell)
}

/// The folders that hold WSL's `bash.exe` launcher (lower case).
const WSL_BASH_DIRS: [&str; 4] = [
    r"\system32\",
    r"\sysnative\",
    r"\syswow64\",
    r"\windowsapps\",
];

/// A path (not a bare name: PATH finds WSL's `System32\bash.exe` first) to a `bash.exe` outside
/// the Windows folders that hold WSL's launcher.
fn git_bash_path(shell: &str) -> bool {
    let t = shell.trim().trim_matches('"');
    if !t.contains(['\\', '/']) {
        return false;
    }
    let name = t.rsplit(['\\', '/']).next().unwrap_or(t);
    if !name.eq_ignore_ascii_case("bash.exe") && !name.eq_ignore_ascii_case("bash") {
        return false;
    }
    let lower = t.to_ascii_lowercase().replace('/', "\\");
    !WSL_BASH_DIRS.iter().any(|dir| lower.contains(dir))
}

/// `shellTitle` of `ptycore.js`.
pub(crate) fn shell_title(shell: &str) -> String {
    if is_git_bash(shell) {
        return "Git Bash".to_string();
    }
    let base = basename(shell);
    let short = strip_exe_ext(base);
    match short.to_lowercase().as_str() {
        "powershell" => "PowerShell".to_string(),
        "pwsh" => "PowerShell 7".to_string(),
        "cmd" => "Command Prompt".to_string(),
        "bash" => "Bash".to_string(),
        "wsl" => "WSL".to_string(),
        _ if short.is_empty() => "Terminal".to_string(),
        _ => short.to_string(),
    }
}

/// The shell for a `spawn` without one (D13): `powershell.exe` on Windows, the login shell on
/// macOS (`pw_shell`, then `$SHELL`, then `/bin/zsh`).
pub(crate) fn default_shell() -> String {
    if cfg!(windows) {
        return "powershell.exe".to_string();
    }
    login_shell()
        .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "/bin/zsh".to_string())
}

#[cfg(unix)]
fn login_shell() -> Option<String> {
    // SAFETY: getpwuid_r writes into our passwd and buffer; pw_shell points into the buffer,
    // which outlives the CStr read.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![libc::c_char::default(); 4096];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let r = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        );
        if r != 0 || result.is_null() || pwd.pw_shell.is_null() {
            return None;
        }
        let shell = std::ffi::CStr::from_ptr(pwd.pw_shell).to_string_lossy();
        (!shell.is_empty()).then(|| shell.into_owned())
    }
}

#[cfg(not(unix))]
fn login_shell() -> Option<String> {
    None
}

/// `-NoLogo` for powershell/pwsh, `--login -i` for Git Bash (a login shell, as VS Code starts it),
/// `-l` for the macOS login shell (when the shell was defaulted), nothing else.
pub(crate) fn default_args(shell: &str, defaulted: bool) -> Vec<String> {
    if is_git_bash(shell) {
        return vec!["--login".to_string(), "-i".to_string()];
    }
    let base = basename(shell).to_lowercase();
    if matches!(
        base.as_str(),
        "powershell.exe" | "powershell" | "pwsh.exe" | "pwsh"
    ) {
        return vec!["-NoLogo".to_string()];
    }
    if defaulted && !cfg!(windows) {
        return vec!["-l".to_string()];
    }
    Vec::new()
}

/// The args a restore keeps (§5.1 table, `dormant::kept_args`): the stored ones when every one of
/// them is allowed, else the defaults (which also bring the PowerShell integration back).
pub(crate) fn restore_args(shell: &str, args: &Value) -> ArgsSpec {
    match crate::dormant::kept_args(shell, Some(args)) {
        Some(list) if !list.is_empty() && list != default_args(shell, false) => {
            ArgsSpec::List(list)
        }
        _ => ArgsSpec::Default,
    }
}

/// node-pty's `argsToCommandLine` (Windows): quote an argument that is empty or contains a space
/// or tab and is not already quoted; double the backslashes before a quote and at the end of a
/// quoted argument. A string `args` is appended raw after the (quoted) file.
#[cfg(any(windows, test))]
pub(crate) fn args_to_command_line(file: &str, args: &Argv) -> String {
    match args {
        Argv::Line(line) if line.is_empty() => file.to_string(),
        Argv::Line(line) => format!("{} {line}", args_to_command_line(file, &Argv::List(vec![]))),
        Argv::List(list) => {
            let mut out = String::new();
            let all = std::iter::once(file).chain(list.iter().map(String::as_str));
            for (i, arg) in all.enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                quote_arg(arg, &mut out);
            }
            out
        }
    }
}

#[cfg(any(windows, test))]
fn quote_arg(arg: &str, out: &mut String) {
    let first_quote = arg.starts_with('"');
    let last_quote = arg.ends_with('"');
    let lopsided = first_quote != last_quote;
    let no_enclosing = !first_quote && !last_quote;
    let has_space = arg.contains(' ') || arg.contains('\t');
    let quote = arg.is_empty() || (has_space && utf16_len(arg) > 1 && (lopsided || no_enclosing));
    if quote {
        out.push('"');
    }
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                backslashes = 0;
                out.push(c);
            }
        }
    }
    if quote {
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
    } else {
        out.push_str(&"\\".repeat(backslashes));
    }
}

/// A string `args` as a list (macOS, which has no command-line form): split on whitespace.
#[cfg(unix)]
pub(crate) fn split_line(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_string).collect()
}

// ------------------------------------------------------------------------------------------------
// Environment (D13, §4.4)
// ------------------------------------------------------------------------------------------------

/// Claude's child markers: a shell must not look like it runs inside Claude.
const CLAUDE_MARKERS: [&str; 14] = [
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
];

fn same_name(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn set_var(env: &mut Vec<(String, String)>, key: &str, value: &str) {
    env.retain(|(k, _)| !same_name(k, key));
    env.push((key.to_string(), value.to_string()));
}

fn get_var<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
    env.iter()
        .find(|(k, _)| same_name(k, key))
        .map(|(_, v)| v.as_str())
}

/// Whether a variable is removed from every shell's environment.
pub(crate) fn scrubbed(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("TERMPOCKET_")
        || upper.starts_with("VSCONTROL_")
        || CLAUDE_MARKERS.iter().any(|m| same_name(m, key))
}

/// The environment of a new shell (§4.4): base (fresh user environment, or the v1 `env`), minus
/// TermPocket's and Claude's markers, plus `envAdd`, `TERM`, `COLORTERM`, `TERMPOCKET_PTY=<uid>`;
/// `LANG` defaulted on macOS; `--test-path` prepended to `PATH` (tests only). Sorted by name,
/// case-insensitively, as `CreateProcessW` wants a Unicode block.
pub(crate) fn build_env(
    spec: &EnvSpec,
    uid: &str,
    test_path: Option<&Path>,
) -> Vec<(String, String)> {
    let (mut env, add) = match spec {
        EnvSpec::Given(given) => (given.clone(), Vec::new()),
        EnvSpec::Fresh(add) => (base_env(), add.clone()),
    };
    env.retain(|(k, _)| !k.is_empty() && !scrubbed(k));
    for (k, v) in &add {
        if !k.is_empty() && !k.to_ascii_uppercase().starts_with("TERMPOCKET_") {
            set_var(&mut env, k, v);
        }
    }
    set_var(&mut env, "TERM", "xterm-256color");
    set_var(&mut env, "COLORTERM", "truecolor");
    set_var(&mut env, "TERMPOCKET_PTY", uid);
    if !cfg!(windows) && get_var(&env, "LANG").is_none() && get_var(&env, "LC_ALL").is_none() {
        set_var(&mut env, "LANG", "en_US.UTF-8");
    }
    if let Some(dir) = test_path {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let old = get_var(&env, "PATH").unwrap_or_default().to_string();
        let path = format!("{}{sep}{old}", dir.display());
        set_var(&mut env, "PATH", &path);
    }
    env.sort_by_key(|(k, _)| k.to_uppercase());
    env
}

/// What a shell needs on top of [`build_env`]: Git Bash's login profile changes to the home folder
/// unless `CHERE_INVOKING` is set, so the terminal stays in the folder it was started in.
pub(crate) fn add_shell_env(env: &mut Vec<(String, String)>, shell: &str) {
    if is_git_bash(shell) {
        set_var(env, "CHERE_INVOKING", "1");
        env.sort_by_key(|(k, _)| k.to_uppercase());
    }
}

/// The user's environment: `CreateEnvironmentBlock(own token, FALSE)` on Windows (so an adopted
/// or restored shell gets the same environment whoever launched ptyd), ptyd's own elsewhere.
fn base_env() -> Vec<(String, String)> {
    #[cfg(windows)]
    {
        if let Some(env) = user_env_block() {
            return env;
        }
    }
    std::env::vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

#[cfg(windows)]
fn user_env_block() -> Option<Vec<(String, String)>> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        TOKEN_ACCESS_MASK, TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let access = TOKEN_ACCESS_MASK(TOKEN_QUERY.0 | TOKEN_DUPLICATE.0 | TOKEN_IMPERSONATE.0);
    let mut token = HANDLE::default();
    let mut block: *mut c_void = std::ptr::null_mut();
    // SAFETY: the token is ours and closed below; the block is read up to its double NUL and
    // freed with DestroyEnvironmentBlock.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), access, &mut token).ok()?;
        let made = CreateEnvironmentBlock(&mut block, Some(token), false);
        let _ = CloseHandle(token);
        made.ok()?;
        if block.is_null() {
            return None;
        }
        let env = parse_block(block.cast::<u16>());
        let _ = DestroyEnvironmentBlock(block);
        Some(env)
    }
}

/// `K=V\0K=V\0\0` → pairs.
///
/// # Safety
/// `p` must point at a valid environment block (ended by an empty entry).
#[cfg(windows)]
unsafe fn parse_block(p: *const u16) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut at = p;
    loop {
        let mut len = 0usize;
        // SAFETY: every entry of the block is NUL-terminated and the block ends with an empty one.
        while unsafe { *at.add(len) } != 0 {
            len += 1;
        }
        if len == 0 {
            break;
        }
        // SAFETY: `len` u16s were just read from `at`.
        let entry = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(at, len) });
        // A name may start with '=' (the per-drive folders): split at the first '=' after it.
        let split = entry
            .get(1..)
            .and_then(|rest| rest.find('='))
            .map(|i| i + 1);
        if let Some(i) = split {
            let key = entry.get(..i).unwrap_or_default().to_string();
            let value = entry.get(i + 1..).unwrap_or_default().to_string();
            out.push((key, value));
        }
        // SAFETY: skip the entry and its NUL; still inside the block.
        at = unsafe { at.add(len + 1) };
    }
    out
}

/// A Windows environment block: `K=V\0…\0\0`, UTF-16.
#[cfg(any(windows, test))]
pub(crate) fn env_block(env: &[(String, String)]) -> Vec<u16> {
    let mut out: Vec<u16> = Vec::new();
    for (k, v) in env {
        out.extend(format!("{k}={v}").encode_utf16());
        out.push(0);
    }
    if out.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clamp_int_coercions() {
        let c = |v: Value| clamp_int(Some(&v), 2, 1000);
        assert_eq!(c(json!(null)), Some(2));
        assert_eq!(c(json!("")), Some(2));
        assert_eq!(c(json!("12")), Some(12));
        assert_eq!(c(json!(" 0x10 ")), Some(16));
        assert_eq!(c(json!(true)), Some(2));
        assert_eq!(c(json!(-3)), Some(2));
        assert_eq!(c(json!(99999)), Some(1000));
        assert_eq!(c(json!(12.9)), Some(12));
        assert_eq!(c(json!("Infinity")), None);
        assert_eq!(c(json!("inf")), None);
        assert_eq!(c(json!("12px")), None);
        assert_eq!(c(json!({})), None);
        assert_eq!(c(json!([40])), Some(40));
        assert_eq!(c(json!([])), Some(2));
        assert_eq!(clamp_int(None, 2, 1000), None);
        assert_eq!(js_number(Some(&json!("1e3"))), 1000.0);
    }

    #[test]
    fn js_strings_and_utf16() {
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&json!(null))), "null");
        assert_eq!(js_string(Some(&json!(7))), "7");
        assert_eq!(js_string(Some(&json!(1.5))), "1.5");
        assert_eq!(js_string(Some(&json!(["a", null, 2]))), "a,,2");
        assert_eq!(js_string(Some(&json!({"a": 1}))), "[object Object]");
        assert_eq!(utf16_len("a😀"), 3);
        assert_eq!(slice_utf16("ab😀c", 3), "ab\u{fffd}");
        assert_eq!(slice_utf16("ab😀c", 4), "ab😀");
        let long = "x".repeat(300);
        assert_eq!(clean_title(Some(&json!(long))).unwrap().len(), 200);
        assert_eq!(
            clean_title(Some(&json!("  hi \u{feff}"))).as_deref(),
            Some("hi")
        );
        assert_eq!(clean_title(Some(&json!("   "))), None);
        assert_eq!(clean_title(Some(&json!(5))), None);
    }

    #[test]
    fn shell_titles() {
        assert_eq!(shell_title("powershell.exe"), "PowerShell");
        assert_eq!(shell_title("PWSH.EXE"), "PowerShell 7");
        assert_eq!(shell_title("cmd.exe"), "Command Prompt");
        // A bash path outside System32 is Git Bash's on Windows.
        let bash = if cfg!(windows) { "Git Bash" } else { "Bash" };
        assert_eq!(shell_title("/bin/bash"), bash);
        assert_eq!(shell_title("wsl"), "WSL");
        assert_eq!(shell_title("/usr/bin/zsh"), "zsh");
        assert_eq!(shell_title("node.CMD"), "node");
        assert_eq!(shell_title(""), "Terminal");
        if cfg!(windows) {
            let git = r"C:\Program Files\Git\bin\bash.exe";
            assert_eq!(shell_title(git), "Git Bash");
            assert_eq!(shell_title(r"C:\Windows\System32\bash.exe"), "Bash");
        }
    }

    #[test]
    fn git_bash_is_a_login_shell_in_its_folder() {
        assert!(git_bash_path(r"C:\Program Files\Git\bin\bash.exe"));
        assert!(git_bash_path("D:/tools/Git/usr/bin/BASH.EXE"));
        assert!(git_bash_path(r#""C:\Program Files\Git\bin\bash.exe""#));
        assert!(!git_bash_path("bash.exe"));
        assert!(!git_bash_path("bash"));
        assert!(!git_bash_path(r"C:\Windows\System32\bash.exe"));
        assert!(!git_bash_path(r"C:\Windows\Sysnative\bash.exe"));
        assert!(!git_bash_path(r"C:\Program Files\Git\bin\sh.exe"));
        let git = r"C:\Program Files\Git\bin\bash.exe";
        let mut env = vec![("PATH".to_string(), "p".to_string())];
        add_shell_env(&mut env, git);
        if cfg!(windows) {
            assert!(is_git_bash(git));
            assert_eq!(default_args(git, false), vec!["--login", "-i"]);
            assert_eq!(get_var(&env, "CHERE_INVOKING"), Some("1"));
            let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
            assert_eq!(keys, vec!["CHERE_INVOKING", "PATH"]);
        } else {
            assert!(!is_git_bash(git));
            assert!(get_var(&env, "CHERE_INVOKING").is_none());
        }
        let mut env = Vec::new();
        add_shell_env(&mut env, "powershell.exe");
        assert!(env.is_empty());
    }

    #[test]
    fn default_shell_per_os() {
        let shell = default_shell();
        if cfg!(windows) {
            assert_eq!(shell, "powershell.exe");
            assert_eq!(default_args(&shell, true), vec!["-NoLogo"]);
        } else {
            assert!(shell.starts_with('/'));
            assert_eq!(default_args(&shell, true), vec!["-l"]);
            assert!(default_args(&shell, false).is_empty());
        }
        assert_eq!(default_args("pwsh", false), vec!["-NoLogo"]);
        assert!(default_args("cmd.exe", false).is_empty() || !cfg!(windows));
    }

    #[test]
    fn command_lines_as_node_pty() {
        let l = |v: &[&str]| Argv::List(v.iter().map(|s| s.to_string()).collect());
        assert_eq!(args_to_command_line("cmd.exe", &l(&[])), "cmd.exe");
        assert_eq!(args_to_command_line("a b.exe", &l(&[])), "\"a b.exe\"");
        assert_eq!(args_to_command_line("x", &l(&[""])), "x \"\"");
        assert_eq!(args_to_command_line("x", &l(&["a b"])), "x \"a b\"");
        assert_eq!(args_to_command_line("x", &l(&["\"a b\""])), "x \\\"a b\\\"");
        assert_eq!(args_to_command_line("x", &l(&["\"a b"])), "x \"\\\"a b\"");
        assert_eq!(args_to_command_line("x", &l(&["a\\\"b"])), "x a\\\\\\\"b");
        assert_eq!(
            args_to_command_line("x", &l(&["c:\\a b\\"])),
            "x \"c:\\a b\\\\\""
        );
        assert_eq!(args_to_command_line("x", &l(&["c:\\dir\\"])), "x c:\\dir\\");
        let line = Argv::Line("/c echo hi".to_string());
        assert_eq!(
            args_to_command_line("my shell", &line),
            "\"my shell\" /c echo hi"
        );
        let empty = Argv::Line(String::new());
        assert_eq!(args_to_command_line("my shell", &empty), "my shell");
    }

    #[test]
    fn env_is_scrubbed() {
        let given = vec![
            ("PATH".to_string(), "p".to_string()),
            ("TERMPOCKET_HOME".to_string(), "x".to_string()),
            ("VSCONTROL_PORT".to_string(), "1".to_string()),
            ("CLAUDECODE".to_string(), "1".to_string()),
            ("CLAUDE_CODE_SSE_PORT".to_string(), "1".to_string()),
            ("CLAUDE_CONFIG_DIR".to_string(), "c".to_string()),
            ("TERM".to_string(), "dumb".to_string()),
        ];
        let env = build_env(&EnvSpec::Given(given), "u1", None);
        let has = |k: &str| env.iter().any(|(n, _)| n == k);
        assert!(!has("TERMPOCKET_HOME") && !has("VSCONTROL_PORT"));
        assert!(!has("CLAUDECODE") && !has("CLAUDE_CODE_SSE_PORT"));
        assert!(has("CLAUDE_CONFIG_DIR"));
        assert_eq!(get_var(&env, "TERM"), Some("xterm-256color"));
        assert_eq!(get_var(&env, "COLORTERM"), Some("truecolor"));
        assert_eq!(get_var(&env, "TERMPOCKET_PTY"), Some("u1"));
        let keys: Vec<String> = env.iter().map(|(k, _)| k.to_uppercase()).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        let add = vec![
            ("FOO".to_string(), "bar".to_string()),
            ("TERMPOCKET_X".to_string(), "no".to_string()),
        ];
        let dir = std::env::temp_dir();
        let env = build_env(&EnvSpec::Fresh(add), "u2", Some(&dir));
        assert_eq!(get_var(&env, "FOO"), Some("bar"));
        assert!(get_var(&env, "TERMPOCKET_X").is_none());
        let path = get_var(&env, "PATH").unwrap_or_default();
        assert!(path.starts_with(&dir.display().to_string()));
        let block = env_block(&env);
        assert_eq!(block.iter().rev().take(2).collect::<Vec<_>>(), vec![&0, &0]);
    }

    #[test]
    fn restore_keeps_only_interactive_args() {
        let ps = "powershell.exe";
        assert_eq!(restore_args(ps, &json!(null)), ArgsSpec::Default);
        assert_eq!(restore_args(ps, &json!(["-NoLogo"])), ArgsSpec::Default);
        let kept = json!(["-NoProfile", "-ExecutionPolicy", "Bypass"]);
        assert_eq!(
            restore_args(ps, &kept),
            ArgsSpec::List(vec![
                "-NoProfile".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into()
            ])
        );
        assert_eq!(
            restore_args(ps, &json!(["-Command", "x"])),
            ArgsSpec::Default
        );
        assert_eq!(
            restore_args("cmd.exe", &json!(["/k", "x"])),
            ArgsSpec::Default
        );
        assert_eq!(
            restore_args("/bin/zsh", &json!(["-l"])),
            ArgsSpec::List(vec!["-l".into()])
        );
        assert_eq!(
            restore_args("bash", &json!(["-c", "ls"])),
            ArgsSpec::Default
        );
        assert_eq!(restore_args("bash", &json!("-l")), ArgsSpec::Default);
        let wsl = json!(["-d", "Ubuntu"]);
        assert_eq!(
            restore_args("wsl.exe", &wsl),
            ArgsSpec::List(vec!["-d".into(), "Ubuntu".into()])
        );
    }
}
