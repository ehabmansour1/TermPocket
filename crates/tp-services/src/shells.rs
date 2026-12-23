//! The shells of this PC (`pty.shells`, PROTOCOL.md §10.17): what the new-terminal menus offer.
//!
//! Windows: Windows PowerShell, PowerShell 7 (`pwsh`), Command Prompt, Git Bash (Git for Windows:
//! its `InstallPath` in the registry, the usual Program Files folders, or the `git.exe` on PATH)
//! and WSL (when `wsl.exe` exists). macOS / Linux: zsh, bash and fish from `$SHELL` and
//! `/etc/shells`. The detection reads the PC through a [`Probe`], so tests can fake one.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::util::lock;

/// A detection is reused this long (it may start `reg.exe` twice).
const CACHE_FOR: Duration = Duration::from_secs(30);

/// The macOS / Linux shells offered, in menu order.
const UNIX_SHELLS: [&str; 3] = ["zsh", "bash", "fish"];

/// Where to look when `/etc/shells` cannot be read.
const UNIX_FALLBACK: [&str; 4] = ["/bin/zsh", "/bin/bash", "/usr/bin/zsh", "/usr/bin/bash"];

/// PowerShell's arguments (ptyd adds its folder integration to them).
const NO_LOGO: [&str; 1] = ["-NoLogo"];

/// Git for Windows' bash, under its install folder.
const GIT_BASH: &str = r"bin\bash.exe";

/// The id of Git Bash: never the default by file name alone (a bare `bash.exe` is WSL's).
const GIT_BASH_ID: &str = "gitbash";

static CACHE: Mutex<Option<(Instant, Vec<Shell>)>> = Mutex::new(None);

/// One shell a new terminal can start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Shell {
    /// `powershell`, `pwsh`, `cmd`, `gitbash`, `wsl`; `zsh`, `bash`, `fish`.
    pub(crate) id: String,
    pub(crate) label: String,
    /// What `pty.create {shell}` takes (and `defaultShell` stores).
    pub(crate) path: String,
    /// The arguments it starts with when `pty.create` gives none.
    pub(crate) args: Vec<String>,
}

impl Shell {
    fn new(id: &str, label: &str, path: &str, args: &[&str]) -> Shell {
        Shell {
            id: id.to_string(),
            label: label.to_string(),
            path: path.to_string(),
            args: args.iter().map(|a| a.to_string()).collect(),
        }
    }

    fn to_json(&self) -> Value {
        json!({"id": self.id, "label": self.label, "path": self.path, "args": self.args})
    }
}

/// What the detection reads.
pub(crate) trait Probe {
    /// A file exists at `path`.
    fn is_file(&self, path: &str) -> bool;
    /// A non-empty environment variable.
    fn var(&self, name: &str) -> Option<String>;
    /// Git for Windows' `InstallPath` values in the registry (HKLM, then HKCU).
    fn git_install_paths(&self) -> Vec<String>;
    /// A text file.
    fn read(&self, path: &str) -> Option<String>;
}

/// This PC.
struct RealProbe;

impl Probe for RealProbe {
    fn is_file(&self, path: &str) -> bool {
        std::path::Path::new(path).is_file()
    }

    fn var(&self, name: &str) -> Option<String> {
        let value = std::env::var(name).ok()?;
        (!value.trim().is_empty()).then_some(value)
    }

    fn git_install_paths(&self) -> Vec<String> {
        registry_git_paths()
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
}

/// The shells of this PC (cached for [`CACHE_FOR`]).
pub(crate) fn detected() -> Vec<Shell> {
    let mut cache = lock(&CACHE);
    if let Some((at, shells)) = cache.as_ref() {
        if at.elapsed() < CACHE_FOR {
            return shells.clone();
        }
    }
    let shells = detect(&RealProbe, cfg!(windows));
    *cache = Some((Instant::now(), shells.clone()));
    shells
}

/// The shells `probe` shows, for Windows or for macOS / Linux.
pub(crate) fn detect(probe: &dyn Probe, windows: bool) -> Vec<Shell> {
    if windows {
        windows_shells(probe)
    } else {
        unix_shells(probe)
    }
}

/// `pty.shells` → `{shells, default, defaultShell}`: `defaultShell` is the shell a new terminal
/// without one starts, `default` the id of its entry (null when it is none of them).
pub(crate) fn list_json(shells: &[Shell], default_shell: &str, windows: bool) -> Value {
    let default = default_of(shells, default_shell, windows);
    let default = default.map(|s| s.id.clone());
    let list: Vec<Value> = shells.iter().map(Shell::to_json).collect();
    json!({"shells": list, "default": default, "defaultShell": default_shell})
}

/// The entry a `defaultShell` value names: the same path, else the same file name when one side
/// is a bare name (`powershell.exe`; `C:\Windows\System32\cmd.exe` is the `cmd.exe` entry), Git
/// Bash excepted (a bare `bash.exe` is WSL's).
pub(crate) fn default_of<'a>(
    shells: &'a [Shell],
    wanted: &str,
    windows: bool,
) -> Option<&'a Shell> {
    let wanted = normalized(wanted, windows);
    if wanted.is_empty() {
        return None;
    }
    let same = |s: &&Shell| normalized(&s.path, windows) == wanted;
    if let Some(exact) = shells.iter().find(same) {
        return Some(exact);
    }
    let name = file_name(&wanted, windows);
    let bare = name.len() == wanted.len();
    shells
        .iter()
        .filter(|s| s.id != GIT_BASH_ID)
        .find(|s| {
            let path = normalized(&s.path, windows);
            let own = file_name(&path, windows);
            own == name && (bare || own.len() == path.len())
        })
}

/// macOS / Linux: zsh, bash and fish start as login shells (`-l`), as a terminal app starts them.
pub(crate) fn wants_login_flag(shell: &str) -> bool {
    !cfg!(windows) && UNIX_SHELLS.contains(&file_name(shell.trim(), false))
}

/// Trimmed and unquoted; on Windows lower case, `\` only, without `.exe`.
fn normalized(path: &str, windows: bool) -> String {
    let t = path.trim().trim_matches('"');
    if !windows {
        return t.to_string();
    }
    let lower = t.replace('/', "\\").to_ascii_lowercase();
    match lower.strip_suffix(".exe") {
        Some(stem) => stem.to_string(),
        None => lower,
    }
}

/// The last part of a path.
fn file_name(path: &str, windows: bool) -> &str {
    let cut = if windows {
        path.rfind(['\\', '/'])
    } else {
        path.rfind('/')
    };
    match cut {
        Some(i) => path.get(i + 1..).unwrap_or_default(),
        None => path,
    }
}

// ------------------------------------------------------------------------------------------------
// Windows
// ------------------------------------------------------------------------------------------------

fn windows_shells(p: &dyn Probe) -> Vec<Shell> {
    let ps = Shell::new("powershell", "PowerShell", "powershell.exe", &NO_LOGO);
    let mut out = vec![ps];
    if let Some(pwsh) = find_pwsh(p) {
        out.push(Shell::new("pwsh", "PowerShell 7", &pwsh, &NO_LOGO));
    }
    out.push(Shell::new("cmd", "Command Prompt", "cmd.exe", &[]));
    if let Some(bash) = find_git_bash(p) {
        let args = ["--login", "-i"];
        out.push(Shell::new(GIT_BASH_ID, "Git Bash", &bash, &args));
    }
    let system = p.var("SystemRoot").or_else(|| p.var("windir"));
    let system = system.unwrap_or_else(|| r"C:\Windows".to_string());
    if p.is_file(&win_join(&system, r"System32\wsl.exe")) {
        out.push(Shell::new("wsl", "WSL", "wsl.exe", &[]));
    }
    out
}

/// `pwsh.exe` of PowerShell 7 (Program Files, then PATH).
fn find_pwsh(p: &dyn Probe) -> Option<String> {
    let mut candidates = Vec::new();
    for var in ["ProgramW6432", "ProgramFiles"] {
        if let Some(dir) = p.var(var) {
            candidates.push(win_join(&dir, r"PowerShell\7\pwsh.exe"));
            candidates.push(win_join(&dir, r"PowerShell\7-preview\pwsh.exe"));
        }
    }
    for dir in path_dirs(p) {
        candidates.push(win_join(&dir, "pwsh.exe"));
    }
    candidates.into_iter().find(|c| p.is_file(c))
}

/// `<Git>\bin\bash.exe`: the registry's install folders, the usual folders, then the folders
/// around the `git.exe` on PATH (`<Git>\cmd`, `<Git>\bin`, `<Git>\mingw64\bin`).
fn find_git_bash(p: &dyn Probe) -> Option<String> {
    let mut roots = p.git_install_paths();
    for var in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(dir) = p.var(var) {
            roots.push(win_join(&dir, "Git"));
        }
    }
    if let Some(dir) = p.var("LOCALAPPDATA") {
        roots.push(win_join(&dir, r"Programs\Git"));
    }
    for dir in path_dirs(p) {
        if !p.is_file(&win_join(&dir, "git.exe")) {
            continue;
        }
        let up = win_parent(&dir);
        if let Some(up) = up {
            roots.push(up.to_string());
        }
        if let Some(up2) = up.and_then(win_parent) {
            roots.push(up2.to_string());
        }
    }
    let mut bashes = roots.iter().map(|root| win_join(root, GIT_BASH));
    bashes.find(|bash| p.is_file(bash))
}

/// The folders of PATH (`;`-separated, quotes dropped).
fn path_dirs(p: &dyn Probe) -> Vec<String> {
    let path = p.var("PATH").unwrap_or_default();
    let mut out = Vec::new();
    for dir in path.split(';') {
        let dir = dir.trim().trim_matches('"');
        if !dir.is_empty() {
            out.push(dir.to_string());
        }
    }
    out
}

/// `dir\rel` with Windows separators (on every OS, for the tests).
fn win_join(dir: &str, rel: &str) -> String {
    format!("{}\\{rel}", dir.trim_end_matches(['\\', '/']))
}

/// The folder above `dir`, if any.
fn win_parent(dir: &str) -> Option<&str> {
    let dir = dir.trim_end_matches(['\\', '/']);
    let cut = dir.rfind(['\\', '/'])?;
    let parent = dir.get(..cut)?;
    (!parent.is_empty()).then_some(parent)
}

/// `InstallPath` of `HKLM\SOFTWARE\GitForWindows`, then of `HKCU\…`.
#[cfg(windows)]
fn registry_git_paths() -> Vec<String> {
    let hives = ["HKLM", "HKCU"];
    hives.into_iter().filter_map(reg_install_path).collect()
}

#[cfg(not(windows))]
fn registry_git_paths() -> Vec<String> {
    Vec::new()
}

/// `reg query <hive>\SOFTWARE\GitForWindows /v InstallPath`.
#[cfg(windows)]
fn reg_install_path(hive: &str) -> Option<String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system = std::env::var("SystemRoot");
    let system = system.unwrap_or_else(|_| r"C:\Windows".to_string());
    let key = format!(r"{hive}\SOFTWARE\GitForWindows");
    let mut cmd = Command::new(win_join(&system, r"System32\reg.exe"));
    cmd.args(["query", key.as_str(), "/v", "InstallPath"]);
    cmd.stdin(Stdio::null()).stderr(Stdio::null());
    cmd.creation_flags(CREATE_NO_WINDOW);
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    reg_value(&String::from_utf8_lossy(&out.stdout), "InstallPath")
}

/// The `REG_SZ` / `REG_EXPAND_SZ` value `name` in `reg query` output
/// (`    InstallPath    REG_SZ    C:\Program Files\Git`).
#[cfg(any(windows, test))]
fn reg_value(text: &str, name: &str) -> Option<String> {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix(name) else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        let value = rest
            .strip_prefix("REG_SZ")
            .or_else(|| rest.strip_prefix("REG_EXPAND_SZ"));
        let Some(value) = value.map(str::trim) else {
            continue;
        };
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

// ------------------------------------------------------------------------------------------------
// macOS / Linux
// ------------------------------------------------------------------------------------------------

fn unix_shells(p: &dyn Probe) -> Vec<Shell> {
    let mut paths: Vec<String> = Vec::new();
    if let Some(shell) = p.var("SHELL") {
        paths.push(shell.trim().to_string());
    }
    match p.read("/etc/shells") {
        Some(text) => paths.extend(etc_shells(&text)),
        None => paths.extend(UNIX_FALLBACK.iter().map(|s| s.to_string())),
    }
    let mut out: Vec<Shell> = Vec::new();
    for path in paths {
        let name = file_name(&path, false);
        if !UNIX_SHELLS.contains(&name) || out.iter().any(|s| s.id == name) {
            continue;
        }
        if p.is_file(&path) {
            out.push(Shell::new(name, name, &path, &["-l"]));
        }
    }
    out.sort_by_key(|s| UNIX_SHELLS.iter().position(|n| *n == s.id));
    out
}

/// The absolute paths of `/etc/shells` (comments and blank lines skipped).
fn etc_shells(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('/') {
            out.push(line.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    #[derive(Default)]
    struct Fake {
        files: HashSet<String>,
        vars: HashMap<String, String>,
        registry: Vec<String>,
        texts: HashMap<String, String>,
    }

    impl Fake {
        fn with_file(mut self, path: &str) -> Fake {
            self.files.insert(path.to_string());
            self
        }

        fn with_var(mut self, name: &str, value: &str) -> Fake {
            self.vars.insert(name.to_string(), value.to_string());
            self
        }
    }

    impl Probe for Fake {
        fn is_file(&self, path: &str) -> bool {
            self.files.contains(path)
        }

        fn var(&self, name: &str) -> Option<String> {
            self.vars.get(name).cloned()
        }

        fn git_install_paths(&self) -> Vec<String> {
            self.registry.clone()
        }

        fn read(&self, path: &str) -> Option<String> {
            self.texts.get(path).cloned()
        }
    }

    fn ids(shells: &[Shell]) -> Vec<&str> {
        shells.iter().map(|s| s.id.as_str()).collect()
    }

    fn windows_pc() -> Fake {
        Fake::default()
            .with_var("SystemRoot", r"C:\Windows")
            .with_var("ProgramFiles", r"C:\Program Files")
            .with_var("ProgramW6432", r"C:\Program Files")
    }

    #[test]
    fn windows_without_extras() {
        let shells = detect(&windows_pc(), true);
        assert_eq!(ids(&shells), vec!["powershell", "cmd"]);
        assert_eq!(shells[0].path, "powershell.exe");
        assert_eq!(shells[0].args, vec!["-NoLogo"]);
        assert_eq!(shells[1].label, "Command Prompt");
    }

    #[test]
    fn windows_finds_git_bash_pwsh_and_wsl() {
        let pc = windows_pc()
            .with_file(r"C:\Program Files\Git\bin\bash.exe")
            .with_file(r"C:\Program Files\PowerShell\7\pwsh.exe")
            .with_file(r"C:\Windows\System32\wsl.exe");
        let shells = detect(&pc, true);
        let want = ["powershell", "pwsh", "cmd", "gitbash", "wsl"];
        assert_eq!(ids(&shells), want);
        let git = &shells[3];
        assert_eq!(git.label, "Git Bash");
        assert_eq!(git.path, r"C:\Program Files\Git\bin\bash.exe");
        assert_eq!(git.args, vec!["--login", "-i"]);
        assert_eq!(shells[1].path, r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(shells[4].path, "wsl.exe");
    }

    #[test]
    fn git_bash_from_the_registry_first() {
        let mut pc = windows_pc()
            .with_file(r"D:\Tools\Git\bin\bash.exe")
            .with_file(r"C:\Program Files\Git\bin\bash.exe");
        pc.registry = vec![r"D:\Tools\Git\".to_string()];
        let shells = detect(&pc, true);
        let git = shells.iter().find(|s| s.id == "gitbash").unwrap();
        assert_eq!(git.path, r"D:\Tools\Git\bin\bash.exe");
    }

    #[test]
    fn git_bash_from_the_git_on_path() {
        let path = r"C:\Windows\System32;E:\PortableGit\cmd;E:\Other\mingw64\bin";
        let pc = Fake::default()
            .with_var("PATH", path)
            .with_file(r"C:\Windows\System32\bash.exe")
            .with_file(r"E:\PortableGit\cmd\git.exe")
            .with_file(r"E:\PortableGit\bin\bash.exe");
        let shells = detect(&pc, true);
        let git = shells.iter().find(|s| s.id == "gitbash").unwrap();
        assert_eq!(git.path, r"E:\PortableGit\bin\bash.exe");
        let pc = Fake::default()
            .with_var("PATH", path)
            .with_file(r"E:\Other\mingw64\bin\git.exe")
            .with_file(r"E:\Other\bin\bash.exe");
        let shells = detect(&pc, true);
        let git = shells.iter().find(|s| s.id == "gitbash").unwrap();
        assert_eq!(git.path, r"E:\Other\bin\bash.exe");
        let pc = Fake::default().with_var("PATH", path);
        assert!(detect(&pc, true).iter().all(|s| s.id != "gitbash"));
    }

    #[test]
    fn pwsh_on_path() {
        let pc = Fake::default()
            .with_var("PATH", r#""C:\tools\pwsh";C:\bin"#)
            .with_file(r"C:\tools\pwsh\pwsh.exe");
        let shells = detect(&pc, true);
        let pwsh = shells.iter().find(|s| s.id == "pwsh").unwrap();
        assert_eq!(pwsh.path, r"C:\tools\pwsh\pwsh.exe");
    }

    #[test]
    fn registry_output() {
        let text = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\GitForWindows\r\n    \
                    InstallPath    REG_SZ    C:\\Program Files\\Git\r\n\r\n";
        let value = reg_value(text, "InstallPath");
        assert_eq!(value.as_deref(), Some(r"C:\Program Files\Git"));
        let other = "    InstallPathX    REG_SZ    C:\\x\r\n";
        assert_eq!(reg_value(other, "InstallPath"), None);
        assert_eq!(reg_value("", "InstallPath"), None);
    }

    #[test]
    fn unix_shells_from_etc_shells() {
        let mut pc = Fake::default()
            .with_var("SHELL", "/opt/homebrew/bin/bash")
            .with_file("/bin/zsh")
            .with_file("/bin/bash")
            .with_file("/opt/homebrew/bin/bash")
            .with_file("/opt/homebrew/bin/fish")
            .with_file("/bin/sh");
        let etc = "# shells\n/bin/sh\n/bin/bash\n/bin/zsh\n/opt/homebrew/bin/fish\n/bin/tcsh\n";
        pc.texts.insert("/etc/shells".to_string(), etc.to_string());
        let shells = detect(&pc, false);
        assert_eq!(ids(&shells), vec!["zsh", "bash", "fish"]);
        assert_eq!(shells[1].path, "/opt/homebrew/bin/bash");
        assert_eq!(shells[0].args, vec!["-l"]);
        let pc = Fake::default().with_file("/bin/bash");
        assert_eq!(ids(&detect(&pc, false)), vec!["bash"]);
    }

    #[test]
    fn the_default_is_marked() {
        let git_bash = r"C:\Program Files\Git\bin\bash.exe";
        let pc = windows_pc().with_file(git_bash);
        let shells = detect(&pc, true);
        let id = |wanted: &str| default_of(&shells, wanted, true).map(|s| s.id.as_str());
        assert_eq!(id("powershell.exe"), Some("powershell"));
        assert_eq!(id("PowerShell"), Some("powershell"));
        assert_eq!(id(r"C:\Windows\System32\cmd.exe"), Some("cmd"));
        let ps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        assert_eq!(id(ps), Some("powershell"));
        assert_eq!(id(r"C:\Windows\System32\bash.exe"), None);
        assert_eq!(id(r"D:\Other\Git\bin\bash.exe"), None);
        assert_eq!(id("cmd.exe"), Some("cmd"));
        assert_eq!(id(r"c:/program files/git/bin/bash.exe"), Some("gitbash"));
        assert_eq!(id("bash.exe"), None);
        assert_eq!(id(""), None);
        let v = list_json(&shells, git_bash, true);
        assert_eq!(v["default"], "gitbash");
        let git = &v["shells"][2];
        assert_eq!(git["path"], git_bash);
        assert_eq!(git["args"], json!(["--login", "-i"]));
        let v = list_json(&shells, "nu.exe", true);
        assert_eq!(v["default"], Value::Null);
        assert_eq!(v["defaultShell"], "nu.exe");
        let unix = [Shell::new("zsh", "zsh", "/bin/zsh", &["-l"])];
        let id = |wanted: &str| default_of(&unix, wanted, false).map(|s| s.id.as_str());
        assert_eq!(id("/bin/zsh"), Some("zsh"));
        assert_eq!(id("zsh"), Some("zsh"));
        assert_eq!(id("/usr/local/bin/zsh"), None);
    }

    #[test]
    fn login_flag_on_macos_and_linux() {
        assert_eq!(wants_login_flag("/bin/zsh"), !cfg!(windows));
        assert_eq!(wants_login_flag("fish"), !cfg!(windows));
        assert!(!wants_login_flag("/bin/sh"));
        assert!(!wants_login_flag("powershell.exe"));
    }

    #[test]
    fn paths() {
        assert_eq!(win_join(r"C:\Git\", "bin"), r"C:\Git\bin");
        assert_eq!(win_parent(r"C:\Git\cmd\"), Some(r"C:\Git"));
        assert_eq!(win_parent("C:"), None);
        assert_eq!(file_name(r"C:\a\b.exe", true), "b.exe");
        assert_eq!(file_name(r"C:\a\b.exe", false), r"C:\a\b.exe");
        assert_eq!(etc_shells("/bin/a # x\n\n# c\nzsh\n"), vec!["/bin/a"]);
    }
}
