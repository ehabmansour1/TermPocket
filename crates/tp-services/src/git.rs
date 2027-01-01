// git.* handlers on the git CLI (no library): status (porcelain v2), show and blob (cat-file),
// stage, unstage, discard, commit, init, and the `git.changed` event. One repository per workspace
// root: the one that contains it (`rev-parse --show-toplevel`); a root that is a subfolder of its
// repository sees, and commits, only that subfolder. Every client path is resolved by pathsafe
// and passed after `--` with --literal-pathspecs (or as `<ref>:<rel>` to cat-file).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::gitparse::{self, BranchInfo, Change};
use crate::params::{blob_range, opt_bool, opt_str, req_str, req_str_array};
use crate::pathsafe::{resolve, Access};
use crate::search::{join_rel, rel_after};
use crate::svccore::{Caller, Core, Workspace};
use crate::text;
use crate::util::{display, hex, lock, path_starts_with, same_path, sha256};

const OP_TIMEOUT: Duration = Duration::from_secs(20);
pub(crate) const COMMIT_TIMEOUT: Duration = Duration::from_secs(25);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_TTL: Duration = Duration::from_secs(10);
const GIT_PATH_TTL: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(20);
/// How long to wait for the output pipes once git has exited (a hook's background child may keep
/// them open).
const DRAIN_WAIT: Duration = Duration::from_secs(5);
const ACTIVITY_GAP: Duration = Duration::from_secs(1);
/// Output kept per stream; git.show cuts at SHOW_CAP anyway, status at CHANGES_CAP entries.
const STDOUT_CAP: usize = 64 * 1024 * 1024;
const SHOW_CAP: usize = 2 * 1024 * 1024;
/// git.blob reads no larger version (STDOUT_CAP would cut it).
const BLOB_CAP: u64 = STDOUT_CAP as u64;
const CHANGES_CAP: usize = 5000;
const MERGE_MSG_CAP: u64 = 64 * 1024;
/// Paths per add / reset / checkout run (command-line length).
const CHUNK: usize = 200;
const MAX_PATHS: usize = 1000;

const NO_STAGED: &str =
    "there are no staged changes to commit: stage changes first (or pass all:true)";
const NO_CHANGES: &str = "there are no changes to commit";
const NO_AMEND: &str = "there is no commit to amend yet";
const SLOW_COMMIT: &str = "the commit is taking longer than 25 s (git hooks or signing?); \
                           it may still complete: refresh in a moment";

const RESET: [&str; 5] = ["--literal-pathspecs", "reset", "-q", "HEAD", "--"];
/// Unstage before the first commit (there is no HEAD to reset to).
const RM_CACHED: [&str; 7] = [
    "--literal-pathspecs",
    "rm",
    "--cached",
    "-r",
    "-q",
    "--ignore-unmatch",
    "--",
];

/// stderr phrases of cat-file meaning "no such version" (a new file, or no commit yet).
const MISSING: [&str; 8] = [
    "exists on disk, but not in",
    "neither on disk nor in the index",
    "does not exist in",
    "invalid object name",
    "bad revision",
    "unknown revision",
    "not a valid object",
    "ambiguous argument",
];

#[cfg(windows)]
const NO_GIT_WINDOWS: &str = "Git is not installed (install Git for Windows from git-scm.com)";
#[cfg(target_os = "macos")]
const NO_GIT_MACOS: &str =
    "Git needs the Command Line Tools: run `xcode-select --install` in a terminal";

/// Environment that redirects git to another repository or index; never passed to git.
const GIT_LOCATION_VARS: [&str; 5] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_COMMON_DIR",
];

type GitPathCache = (Instant, Result<PathBuf, String>);
type Chunk = (bool, Vec<u8>);

static GIT_PATH: Mutex<Option<GitPathCache>> = Mutex::new(None);

/// Extra environment for git in unit tests (a temp global config, no system config). Never
/// `std::env::set_var`: that is process-wide and races with the other tests.
#[cfg(test)]
static TEST_GIT_ENV: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();

/// Fills the test git environment once (a temp global config, no system config); false when git
/// is missing (the git tests are then skipped). Shared by every module's git tests.
#[cfg(test)]
pub(crate) fn test_git_env() -> bool {
    if let Err(why) = git_path() {
        eprintln!("git tests skipped: {why}");
        return false;
    }
    let env = TEST_GIT_ENV.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("tp-svc-gitcfg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg = dir.join("gitconfig");
        let text = "[user]\n\tname = Test\n\temail = test@example.com\n\
                    [init]\n\tdefaultBranch = main\n\
                    [core]\n\tautocrlf = false\n\
                    [commit]\n\tgpgsign = false\n";
        let _ = std::fs::write(&cfg, text);
        vec![
            ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
            ("GIT_CONFIG_GLOBAL".to_string(), display(&cfg)),
        ]
    });
    !env.is_empty()
}

pub(crate) struct GitOut {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// What to do with git when it runs past its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnTimeout {
    Kill,
    /// Let it finish in the background (a commit must not be cut in half).
    Leave,
}

/// Where a workspace root's repository is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoLoc {
    pub top: PathBuf,
    pub git_dir: PathBuf,
    /// The common git dir (`--git-common-dir`, absolute): `git_dir` except in linked worktrees.
    pub common: PathBuf,
    /// The root relative to `top`, '/'-joined; "" when the root is the top.
    pub sub: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RepoProbe {
    Repo(RepoLoc),
    NotARepo,
    /// git refuses to read it (dubious ownership, a broken `.git`): its first stderr line.
    Refused(String),
}

/// Per-workspace git state: repository probes (10 s) and the last `git.changed` signature.
#[derive(Default)]
pub struct GitCache {
    probes: HashMap<PathBuf, (Instant, RepoProbe)>,
    sig: Option<String>,
    last_run: Option<Instant>,
}

// ---- finding and running git ---------------------------------------------------------------

/// The git executable, or why there is none (the texts clients show). Cached for 60 s.
pub(crate) fn git_path() -> Result<PathBuf, String> {
    let mut cache = lock(&GIT_PATH);
    if let Some((at, found)) = cache.as_ref() {
        if at.elapsed() < GIT_PATH_TTL {
            return found.clone();
        }
    }
    let found = find_git();
    *cache = Some((Instant::now(), found.clone()));
    found
}

/// The absolute folders on PATH (a relative entry would depend on the current folder).
pub(crate) fn path_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.is_absolute() {
                dirs.push(dir);
            }
        }
    }
    dirs
}

#[cfg(windows)]
fn find_git() -> Result<PathBuf, String> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in path_dirs() {
        candidates.push(dir.join("git.exe"));
    }
    if let Some(dir) = std::env::var_os("ProgramFiles") {
        candidates.push(Path::new(&dir).join(r"Git\cmd\git.exe"));
    }
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(Path::new(&dir).join(r"Programs\Git\cmd\git.exe"));
    }
    match candidates.into_iter().find(|p| p.is_file()) {
        Some(git) => Ok(git),
        None => Err(NO_GIT_WINDOWS.to_string()),
    }
}

/// Never runs the /usr/bin/git stub without the Command Line Tools: it pops up the installer.
#[cfg(target_os = "macos")]
fn find_git() -> Result<PathBuf, String> {
    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/git"),
        PathBuf::from("/usr/local/bin/git"),
    ];
    for dir in path_dirs() {
        if dir != Path::new("/usr/bin") {
            candidates.push(dir.join("git"));
        }
    }
    if let Some(git) = candidates.into_iter().find(|p| p.is_file()) {
        return Ok(git);
    }
    let stub = PathBuf::from("/usr/bin/git");
    if stub.is_file() && command_line_tools() {
        return Ok(stub);
    }
    Err(NO_GIT_MACOS.to_string())
}

#[cfg(target_os = "macos")]
fn command_line_tools() -> bool {
    let mut cmd = Command::new("/usr/bin/xcode-select");
    cmd.arg("-p").stdin(Stdio::null());
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    cmd.status().is_ok_and(|s| s.success())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn find_git() -> Result<PathBuf, String> {
    let found = path_dirs()
        .into_iter()
        .map(|dir| dir.join("git"))
        .find(|p| p.is_file());
    found.ok_or_else(|| "Git is not installed".to_string())
}

fn no_git(reason: String) -> SvcError {
    SvcError::new("E_NOGIT", format!("Git is not available: {reason}"))
}

pub(crate) fn require_git() -> Result<(), SvcError> {
    git_path().map(|_| ()).map_err(no_git)
}

pub(crate) fn git_err(message: String) -> SvcError {
    SvcError::new("E_GIT", message)
}

/// `git <sub> failed: <first 500 characters of stderr (or stdout)>`.
pub(crate) fn git_fail(sub: &str, out: &GitOut) -> SvcError {
    let mut text = out.stderr.trim().to_string();
    if text.is_empty() {
        text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    let short: String = text.chars().take(500).collect();
    git_err(format!("git {sub} failed: {short}"))
}

/// Runs git in `cwd` with `-c core.quotepath=false -c color.ui=false` and a non-interactive
/// environment. No shell is involved; every argument is passed as is.
pub(crate) fn run_git(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_timeout: OnTimeout,
) -> Result<GitOut, SvcError> {
    run_git_env(cwd, args, stdin, timeout, on_timeout, &[])
}

/// [`run_git`] with extra environment, applied after the location variables are removed (so a
/// temporary `GIT_INDEX_FILE` reaches git) and after the unit tests' environment (so a test can
/// point git at a global config of its own).
pub(crate) fn run_git_env(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_timeout: OnTimeout,
    env: &[(&str, &OsStr)],
) -> Result<GitOut, SvcError> {
    let git = git_path().map_err(no_git)?;
    let mut cmd = Command::new(git);
    cmd.arg("-C").arg(cwd);
    cmd.args(["-c", "core.quotepath=false", "-c", "color.ui=false"]);
    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GCM_INTERACTIVE", "never");
    cmd.env("LC_ALL", "C");
    cmd.env("LANGUAGE", "C");
    // Inherited from a git hook or a shell inside one, these would point every command at
    // another repository.
    for var in GIT_LOCATION_VARS {
        cmd.env_remove(var);
    }
    apply_test_env(&mut cmd);
    for &(key, value) in env {
        cmd.env(key, value);
    }
    if args.contains(&"status") {
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    match run_command(cmd, stdin, timeout, on_timeout) {
        Ok(out) => Ok(out),
        Err(RunFail::Start(e)) => Err(git_err(format!("git could not be started: {e}"))),
        Err(RunFail::Timeout) => Err(SvcError::timeout(timeout_message(args, timeout))),
        Err(RunFail::Wait(e)) => Err(git_err(format!("waiting for git failed: {e}"))),
    }
}

/// What another program (gh, curl) printed: the same shape as git's.
pub(crate) type ToolOut = GitOut;

/// Runs another program (`exe`, an absolute path) the way git runs: argv only (no shell), stdin
/// given or null, no window, in the temp folder, killed at `timeout`. `remove_env` is removed,
/// then `env` is added.
pub(crate) fn run_tool(
    exe: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    env: &[(&str, &OsStr)],
    remove_env: &[&str],
) -> Result<ToolOut, SvcError> {
    let mut cmd = Command::new(exe);
    cmd.args(args);
    cmd.current_dir(std::env::temp_dir());
    for &var in remove_env {
        cmd.env_remove(var);
    }
    for &(key, value) in env {
        cmd.env(key, value);
    }
    let name = match exe.file_stem() {
        Some(stem) => stem.to_string_lossy().into_owned(),
        None => "the program".to_string(),
    };
    match run_command(cmd, stdin, timeout, OnTimeout::Kill) {
        Ok(out) => Ok(out),
        Err(RunFail::Start(e)) => {
            let msg = format!("{name} could not be started: {e}");
            Err(SvcError::new("E_IO", msg))
        }
        Err(RunFail::Timeout) => {
            let secs = timeout.as_secs();
            Err(SvcError::timeout(format!(
                "{name} took longer than {secs} s"
            )))
        }
        Err(RunFail::Wait(e)) => {
            let msg = format!("waiting for {name} failed: {e}");
            Err(SvcError::new("E_IO", msg))
        }
    }
}

/// Why a program gave no exit code.
enum RunFail {
    Start(std::io::Error),
    Timeout,
    Wait(std::io::Error),
}

/// Spawns `cmd` (no window, stdout and stderr piped), feeds `stdin` on its own thread and waits
/// up to `timeout`; past it, `on_timeout` decides what happens to the program.
fn run_command(
    mut cmd: Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    on_timeout: OnTimeout,
) -> Result<GitOut, RunFail> {
    hide_window(&mut cmd);
    let input_mode = match stdin {
        Some(_) => Stdio::piped(),
        None => Stdio::null(),
    };
    cmd.stdin(input_mode);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(RunFail::Start)?;
    if let Some(data) = stdin {
        feed_stdin(&mut child, data);
    }
    let (tx, rx) = mpsc::channel::<Chunk>();
    let mut readers = 0;
    if let Some(out) = child.stdout.take() {
        readers += usize::from(spawn_reader(Box::new(out), false, tx.clone()));
    }
    if let Some(err) = child.stderr.take() {
        readers += usize::from(spawn_reader(Box::new(err), true, tx.clone()));
    }
    drop(tx);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                stop_child(child, on_timeout);
                return Err(RunFail::Timeout);
            }
            Ok(None) => std::thread::sleep(POLL),
            Err(e) => {
                stop_child(child, OnTimeout::Kill);
                return Err(RunFail::Wait(e));
            }
        }
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let drained_by = Instant::now() + DRAIN_WAIT;
    for _ in 0..readers {
        let left = drained_by.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((true, bytes)) => stderr = bytes,
            Ok((false, bytes)) => stdout = bytes,
            Err(_) => break,
        }
    }
    Ok(GitOut {
        code: status.code().unwrap_or(-1),
        stdout,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

#[cfg(test)]
fn apply_test_env(cmd: &mut Command) {
    if let Some(env) = TEST_GIT_ENV.get() {
        cmd.envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
}

#[cfg(not(test))]
fn apply_test_env(_cmd: &mut Command) {}

#[cfg(windows)]
pub(crate) fn hide_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
pub(crate) fn hide_window(_cmd: &mut Command) {}

/// Writes stdin on its own thread (a large input must not block the timeout loop), then closes it.
fn feed_stdin(child: &mut Child, data: &[u8]) {
    let Some(mut pipe) = child.stdin.take() else {
        return;
    };
    let data = data.to_vec();
    let writer = std::thread::Builder::new().name("tp-git-in".to_string());
    let _ = writer.spawn(move || {
        let _ = pipe.write_all(&data);
    });
}

/// Reads one output stream to the end (keeping at most STDOUT_CAP bytes) and sends it back.
fn spawn_reader(mut source: Box<dyn Read + Send>, is_err: bool, tx: Sender<Chunk>) -> bool {
    let name = if is_err { "tp-git-err" } else { "tp-git-out" };
    let builder = std::thread::Builder::new().name(name.to_string());
    let spawned = builder.spawn(move || {
        let bytes = read_capped(&mut source, STDOUT_CAP);
        let _ = tx.send((is_err, bytes));
    });
    spawned.is_ok()
}

fn read_capped(source: &mut dyn Read, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match source.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let room = cap.saturating_sub(out.len());
                let kept = buf.get(..n.min(room)).unwrap_or_default();
                out.extend_from_slice(kept);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    out
}

fn stop_child(mut child: Child, on_timeout: OnTimeout) {
    match on_timeout {
        OnTimeout::Kill => {
            let _ = child.kill();
            let _ = child.wait();
        }
        OnTimeout::Leave => {
            let reaper = std::thread::Builder::new().name("tp-git-wait".to_string());
            let _ = reaper.spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// The git subcommand of an argument list (skipping `-c <value>` and options).
fn subcommand<'a>(args: &[&'a str]) -> &'a str {
    let mut skip_next = false;
    for &arg in args {
        if skip_next {
            skip_next = false;
        } else if arg == "-c" || arg == "-C" {
            skip_next = true;
        } else if !arg.starts_with('-') {
            return arg;
        }
    }
    "command"
}

fn timeout_message(args: &[&str], timeout: Duration) -> String {
    let secs = timeout.as_secs();
    format!("git {} took longer than {secs} s", subcommand(args))
}

/// `run_git` with the usual 20 s deadline, killed on timeout.
pub(crate) fn git_op(cwd: &Path, args: &[&str]) -> Result<GitOut, SvcError> {
    run_git(cwd, args, None, OP_TIMEOUT, OnTimeout::Kill)
}

// ---- repositories --------------------------------------------------------------------------

/// The repository that contains `root`: `rev-parse --show-toplevel --absolute-git-dir
/// --path-format=absolute --git-common-dir`. git < 2.31 has no `--path-format`: then the probe
/// runs again without it and a relative common dir is made absolute here.
pub(crate) fn repo_loc(root: &Path) -> RepoProbe {
    let mut args = vec![
        "-c",
        "core.fsmonitor=false",
        "rev-parse",
        "--show-toplevel",
        "--absolute-git-dir",
        "--path-format=absolute",
        "--git-common-dir",
    ];
    let out = match run_git(root, &args, None, PROBE_TIMEOUT, OnTimeout::Kill) {
        Ok(out) => out,
        Err(e) if e.code == "E_NOGIT" => return RepoProbe::NotARepo,
        Err(e) => return RepoProbe::Refused(e.message),
    };
    let out = if out.code != 0 && out.stderr.contains("path-format") {
        args.retain(|a| *a != "--path-format=absolute");
        match run_git(root, &args, None, PROBE_TIMEOUT, OnTimeout::Kill) {
            Ok(out) => out,
            Err(e) => return RepoProbe::Refused(e.message),
        }
    } else {
        out
    };
    if out.code != 0 {
        // "not a git repository (or any of the parent directories)"; a `.git` that points
        // nowhere says "not a git repository: <path>" and is refused, never re-initialised.
        if out.stderr.contains("not a git repository (or any") {
            return RepoProbe::NotARepo;
        }
        return RepoProbe::Refused(first_line(&out.stderr));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    // A git that does not know `--path-format` may echo it as a line of its own (rev-parse
    // passes unknown options through) instead of failing.
    let mut lines = text.lines().filter(|l| !l.starts_with("--path-format"));
    let (top, git_dir, common) = match (lines.next(), lines.next(), lines.next()) {
        (Some(top), Some(git_dir), Some(common)) => (native_dir(top), native_dir(git_dir), common),
        _ => return RepoProbe::Refused("git rev-parse did not name the folder".to_string()),
    };
    // Never treat the root as the top when it is not under it: a subfolder view would then
    // list, and commit, the whole repository.
    if !path_starts_with(root, &top) {
        let msg = format!("git names {} as the repository folder", display(&top));
        return RepoProbe::Refused(msg);
    }
    let common = common_dir(root, &top, common);
    let sub = rel_after(root, &top);
    RepoProbe::Repo(RepoLoc {
        top,
        git_dir,
        common,
        sub,
    })
}

/// The common dir, absolute and canonical (old gits print it relative to the folder git ran in,
/// some relative to the top).
fn common_dir(root: &Path, top: &Path, text: &str) -> PathBuf {
    let text = text.trim();
    let raw = if cfg!(windows) {
        PathBuf::from(text.replace('/', "\\"))
    } else {
        PathBuf::from(text)
    };
    if raw.is_absolute() {
        return native_dir(text);
    }
    let from_root = root.join(&raw);
    if from_root.exists() {
        return dunce::canonicalize(&from_root).unwrap_or(from_root);
    }
    let from_top = top.join(&raw);
    dunce::canonicalize(&from_top).unwrap_or(from_top)
}

/// The root is in a repository (also one git refuses to read). False when git is missing.
pub fn is_repo(root: &Path) -> bool {
    !matches!(repo_loc(root), RepoProbe::NotARepo)
}

fn first_line(text: &str) -> String {
    for line in text.lines() {
        let line = line.trim();
        if !line.is_empty() {
            return line.to_string();
        }
    }
    "git could not read this repository".to_string()
}

/// git prints '/'-separated paths (also on Windows): native separators, canonical spelling.
fn native_dir(text: &str) -> PathBuf {
    let raw = if cfg!(windows) {
        PathBuf::from(text.trim().replace('/', "\\"))
    } else {
        PathBuf::from(text.trim())
    };
    dunce::canonicalize(&raw).unwrap_or(raw)
}

/// `repo_loc`, cached for 10 s per workspace root.
pub(crate) fn probe(w: &Workspace, root: &Path) -> RepoProbe {
    {
        let cache = lock(&w.git);
        if let Some((at, found)) = cache.probes.get(root) {
            if at.elapsed() < PROBE_TTL {
                return found.clone();
            }
        }
    }
    let found = repo_loc(root);
    let entry = (Instant::now(), found.clone());
    let mut cache = lock(&w.git);
    cache.probes.insert(root.to_path_buf(), entry);
    found
}

/// A client path inside the workspace, located in its repository.
struct Target {
    loc: RepoLoc,
    /// Relative to the repository top, '/'-joined.
    rel: String,
    shown: String,
}

fn locate(w: &Workspace, input: &str) -> Result<Target, SvcError> {
    let r = resolve(w, input, Access::Read)?;
    let loc = match probe(w, &r.root) {
        RepoProbe::Repo(loc) => loc,
        RepoProbe::NotARepo => return Err(not_in_repo(input)),
        RepoProbe::Refused(msg) => return Err(git_err(msg)),
    };
    let rel = repo_rel(&loc.sub, &r.rel);
    Ok(Target {
        loc,
        rel,
        shown: r.display,
    })
}

fn not_in_repo(input: &str) -> SvcError {
    let msg = format!("{input} is not inside a Git repository of this folder");
    SvcError::new("E_NOREPO", msg)
}

/// A root-relative path made relative to the repository top (the root is `top/<sub>`).
fn repo_rel(sub: &str, rel: &str) -> String {
    match (sub.is_empty(), rel.is_empty()) {
        (true, _) => rel.to_string(),
        (false, true) => sub.to_string(),
        (false, false) => format!("{sub}/{rel}"),
    }
}

/// A pathspec for `rel`: "." for the top itself.
fn pathspec(rel: &str) -> &str {
    if rel.is_empty() {
        "."
    } else {
        rel
    }
}

/// Client paths grouped by repository.
struct Group {
    loc: RepoLoc,
    /// (rel to the top, the path as shown to the client)
    items: Vec<(String, String)>,
}

fn group(w: &Workspace, paths: &[String]) -> Result<Vec<Group>, SvcError> {
    let mut groups: Vec<Group> = Vec::new();
    for input in paths {
        let t = locate(w, input)?;
        let top = t.loc.top.clone();
        if let Some(g) = groups.iter_mut().find(|g| same_path(&g.loc.top, &top)) {
            g.items.push((t.rel, t.shown));
            continue;
        }
        groups.push(Group {
            loc: t.loc,
            items: vec![(t.rel, t.shown)],
        });
    }
    Ok(groups)
}

// ---- status --------------------------------------------------------------------------------

fn run_status(loc: &RepoLoc) -> Result<Vec<u8>, SvcError> {
    let mut args = vec!["-c", "core.fsmonitor=false", "--literal-pathspecs"];
    args.extend(["status", "-z", "--porcelain=v2"]);
    args.extend(["--branch", "--untracked-files=all"]);
    if !loc.sub.is_empty() {
        args.push("--");
        args.push(loc.sub.as_str());
    }
    let out = git_op(&loc.top, &args)?;
    if out.code != 0 {
        return Err(git_fail("status", &out));
    }
    Ok(out.stdout)
}

fn status_changes(loc: &RepoLoc) -> Result<Vec<Change>, SvcError> {
    let raw = run_status(loc)?;
    let (_, entries) = gitparse::parse_status_v2(&raw);
    Ok(gitparse::changes(&entries))
}

/// Status of every root: the `git.status` result, the `git.changed` summary and a signature.
struct Collected {
    available: bool,
    reason: String,
    repos: Vec<Value>,
    summary: Vec<Value>,
    sig: Vec<u8>,
}

impl Collected {
    fn new() -> Collected {
        Collected {
            available: true,
            reason: String::new(),
            repos: Vec::new(),
            summary: Vec::new(),
            sig: Vec::new(),
        }
    }

    fn add_repo(&mut self, loc: &RepoLoc, raw: &[u8]) {
        let (info, entries) = gitparse::parse_status_v2(raw);
        let changes = gitparse::changes(&entries);
        let root = display(&loc.top);
        let (ahead, behind) = ahead_behind(&info);
        let branch = branch_name(&info);
        let count = changes.len();
        self.summary.push(json!({
            "root": root, "branch": branch, "ahead": ahead, "behind": behind, "changes": count,
        }));
        self.repos.push(repo_value(loc, &info, &changes));
        self.sig.extend_from_slice(root.as_bytes());
        self.sig.push(0);
        self.sig.extend_from_slice(raw);
        self.sig.push(1);
    }

    fn add_error(&mut self, root: &Path, message: &str) {
        let root = display(root);
        self.summary.push(json!({
            "root": root, "branch": null, "ahead": null, "behind": null, "changes": 0,
        }));
        self.repos.push(json!({
            "root": root, "branch": null, "detached": false, "commit": null, "upstream": null,
            "ahead": null, "behind": null, "message": "", "changes": [], "error": message,
        }));
        self.sig.extend_from_slice(root.as_bytes());
        self.sig.push(0);
        self.sig.extend_from_slice(message.as_bytes());
        self.sig.push(2);
    }
}

fn collect(w: &Workspace) -> Collected {
    let mut c = Collected::new();
    if let Err(reason) = git_path() {
        c.available = false;
        c.reason = reason;
        c.sig = b"unavailable".to_vec();
        return c;
    }
    let mut tops: Vec<PathBuf> = Vec::new();
    for root in &w.roots {
        match probe(w, root) {
            RepoProbe::NotARepo => {}
            RepoProbe::Refused(msg) => c.add_error(root, &msg),
            RepoProbe::Repo(loc) => {
                if tops.iter().any(|t| same_path(t, &loc.top)) {
                    continue;
                }
                tops.push(loc.top.clone());
                match run_status(&loc) {
                    Ok(raw) => c.add_repo(&loc, &raw),
                    Err(e) => c.add_error(&loc.top, &e.message),
                }
            }
        }
    }
    c
}

fn branch_name(info: &BranchInfo) -> Option<String> {
    if info.detached {
        return info.oid.as_ref().map(|oid| oid.chars().take(8).collect());
    }
    info.head.clone()
}

/// Ahead/behind only with an upstream.
fn ahead_behind(info: &BranchInfo) -> (Option<i64>, Option<i64>) {
    match info.upstream {
        Some(_) => (info.ahead, info.behind),
        None => (None, None),
    }
}

fn repo_value(loc: &RepoLoc, info: &BranchInfo, changes: &[Change]) -> Value {
    let mut list: Vec<Value> = Vec::with_capacity(changes.len().min(CHANGES_CAP));
    for c in changes.iter().take(CHANGES_CAP) {
        list.push(change_value(&loc.top, c));
    }
    let (ahead, behind) = ahead_behind(info);
    let mut repo = json!({
        "root": display(&loc.top),
        "branch": branch_name(info),
        "detached": info.detached,
        "commit": info.oid,
        "upstream": info.upstream,
        "ahead": ahead,
        "behind": behind,
        "message": merge_message(&loc.git_dir),
        "changes": list,
    });
    if changes.len() > CHANGES_CAP {
        set_field(&mut repo, "truncated", Value::Bool(true));
    }
    repo
}

fn change_value(top: &Path, c: &Change) -> Value {
    let path = display(&join_rel(top, &c.rel));
    let status = c.status.to_string();
    let mut v = json!({"path": path, "status": status, "staged": c.staged});
    if let Some(orig) = &c.orig {
        if (c.status == 'R' || c.status == 'C') && *orig != c.rel {
            let original = display(&join_rel(top, orig));
            set_field(&mut v, "originalPath", Value::from(original));
        }
    }
    if c.conflict {
        set_field(&mut v, "conflict", Value::Bool(true));
    }
    v
}

/// The message of a merge in progress, else "".
fn merge_message(git_dir: &Path) -> String {
    let file = match std::fs::File::open(git_dir.join("MERGE_MSG")) {
        Ok(file) => file,
        Err(_) => return String::new(),
    };
    let mut bytes = Vec::new();
    let _ = file.take(MERGE_MSG_CAP).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

fn status_value(w: &Workspace) -> Value {
    let c = collect(w);
    if !c.available {
        return json!({"available": false, "reason": c.reason, "repos": []});
    }
    json!({"available": true, "repos": c.repos})
}

// ---- git.changed ---------------------------------------------------------------------------

/// After file activity (watch.rs): at most one status run per second, then `git.changed` if
/// the output changed. Nothing while nobody has the workspace open (auto-sync hears of it first).
pub(crate) fn on_activity(core: &Arc<Core>, w: &Arc<Workspace>) {
    crate::syncauto::on_activity(core, w);
    if core.room_size(&w.ws) == 0 {
        return;
    }
    let last = lock(&w.git).last_run;
    if let Some(last) = last {
        let wait = ACTIVITY_GAP.saturating_sub(last.elapsed());
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
    forget_misses(w);
    emit_if_changed(core, w);
}

/// Drops the cached probes that found no readable repository, so a `git init` or a repaired
/// `.git` in a terminal shows up at the next file activity instead of up to 10 s later.
fn forget_misses(w: &Workspace) {
    let mut cache = lock(&w.git);
    let probes = &mut cache.probes;
    probes.retain(|_, (_, found)| matches!(found, RepoProbe::Repo(_)));
}

/// After a mutation: no debounce.
pub(crate) fn on_activity_now(core: &Arc<Core>, w: &Arc<Workspace>) {
    crate::syncauto::on_activity(core, w);
    if core.room_size(&w.ws) == 0 {
        return;
    }
    emit_if_changed(core, w);
}

fn emit_if_changed(core: &Arc<Core>, w: &Arc<Workspace>) {
    let c = collect(w);
    let sig = hex(&sha256(&c.sig));
    let changed = {
        let mut cache = lock(&w.git);
        cache.last_run = Some(Instant::now());
        let same = cache.sig.as_deref() == Some(sig.as_str());
        cache.sig = Some(sig);
        !same
    };
    if changed {
        let payload = json!({"available": c.available, "repos": c.summary});
        core.emit_ws(&w.ws, "git.changed", payload);
    }
}

// ---- handlers ------------------------------------------------------------------------------

/// `git.status {ws}`.
pub fn status(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    Ok(status_value(&w))
}

/// `git.worktrees {ws, root?, counts?}` (C6.7) → `{repo:{top, main}, list:[{path, name, branch?,
/// head, detached, locked, prunable, main, current, changes, ahead, ws?}]}`: the worktrees of the
/// folder's repository (`main`: the main checkout's folder). `changes` stops at 999, `ahead`
/// counts the commits on no remote, `ws` is there when the folder is a known workspace. With
/// `counts:false` both counts are left out: they run git twice in every worktree.
pub fn worktrees(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let loc = pick_repo(&w, p, false)?;
    worktrees_value(core, &loc, opt_bool(p, "counts", true))
}

fn worktrees_value(core: &Core, loc: &RepoLoc, with_counts: bool) -> SvcResult {
    let listed = crate::syncgit::worktrees(&loc.top)?;
    let main = listed.iter().find(|t| t.main);
    let main_top = main.map_or_else(|| loc.top.clone(), |t| t.path.clone());
    let mut list: Vec<Value> = Vec::new();
    for t in listed.iter().filter(|t| !t.bare) {
        let name = display(Path::new(t.path.file_name().unwrap_or_default()));
        let mut v = json!({
            "path": display(&t.path), "name": name, "head": t.head, "detached": t.detached,
            "locked": t.locked, "prunable": t.prunable, "main": t.main,
            "current": same_path(&t.path, &loc.top),
        });
        if with_counts {
            let there = t.path.is_dir() && !t.prunable;
            let (changes, ahead) = if there { counts(&t.path) } else { (0, 0) };
            set_field(&mut v, "changes", Value::from(changes));
            set_field(&mut v, "ahead", Value::from(ahead));
        }
        if let Some(b) = &t.branch {
            set_field(&mut v, "branch", Value::from(b.as_str()));
        }
        let ws = crate::syncwt::ws_of(core, &t.path);
        if !ws.is_empty() {
            set_field(&mut v, "ws", Value::from(ws));
        }
        list.push(v);
    }
    let repo = json!({"top": display(&loc.top), "main": display(&main_top)});
    Ok(json!({"repo": repo, "list": list}))
}

/// The changes (at most 999) and the commits on no remote of a checkout.
fn counts(top: &Path) -> (usize, u64) {
    let changes = crate::syncgit::scan(top, "").map_or(0, |f| f.entries.len().min(999));
    let ahead = crate::syncgit::unpushed_count(top, "HEAD").unwrap_or(0);
    (changes, ahead)
}

/// `git.show {ws, path, ref?}`: HEAD by default; `~`/`:0` is the index.
pub fn show(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    show_in(&w, p)
}

/// `git.blob {ws, path, ref?, offset?, length?}` → `{path, ref, exists, size, offset, data, eof}`:
/// a part of the version git.show names, as base64 (pictures).
pub fn blob(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    blob_in(&w, p)
}

/// `git.stage {ws, paths}` = `git add -A -- <paths>`.
pub fn stage(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = stage_in(&w, p);
    on_activity_now(core, &w);
    result
}

/// `git.unstage {ws, paths}` = `git reset -q HEAD -- <paths>` (`rm --cached` before a commit).
pub fn unstage(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = unstage_in(&w, p);
    on_activity_now(core, &w);
    result
}

/// `git.discard {ws, paths}` → `{discarded, skipped}`.
pub fn discard(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = discard_in(&w, p);
    on_activity_now(core, &w);
    result
}

/// `git.commit {ws, message, all?, amend?, root?}` → `{root, commit}`.
pub fn commit(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = commit_in(&w, p);
    on_activity_now(core, &w);
    result
}

/// `git.init {ws}` → `{root}`; then `workspace.changed {reason:'info'}` and `git.changed`.
pub fn init(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = init_in(&w);
    if result.is_ok() {
        let info = crate::workspace::info_value(core, &w);
        let payload = json!({"reason": "info", "info": info});
        core.emit_ws(&w.ws, "workspace.changed", payload);
    }
    on_activity_now(core, &w);
    result
}

// ---- show, blob ----------------------------------------------------------------------------

fn valid_ref(r: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "_./~^@{}:+-".contains(c);
    !r.is_empty() && !r.starts_with('-') && r.chars().all(allowed)
}

fn is_missing(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    MISSING.iter().any(|m| lower.contains(m))
}

/// The version of a file a call asks for: where it is, its `ref`, and its name for `cat-file`.
fn version_of<'a>(w: &Workspace, p: &'a Value) -> Result<(Target, &'a str, String), SvcError> {
    let input = req_str(p, "path")?;
    let reference = opt_str(p, "ref")?.unwrap_or("HEAD");
    let index = matches!(reference, "~" | ":0");
    if !index && !valid_ref(reference) {
        let msg = format!("invalid ref: {reference}");
        return Err(SvcError::new("E_BADPARAM", msg));
    }
    require_git()?;
    let t = locate(w, input)?;
    // `:0:<rel>`, never `:<rel>`: a name like `1:x` would otherwise read as stage 1 of `x`.
    let object = if index {
        format!(":0:{}", t.rel)
    } else {
        format!("{reference}:{}", t.rel)
    };
    Ok((t, reference, object))
}

fn show_in(w: &Workspace, p: &Value) -> SvcResult {
    let (t, reference, object) = version_of(w, p)?;
    let out = git_op(&t.loc.top, &["cat-file", "blob", object.as_str()])?;
    if out.code != 0 {
        if is_missing(&out.stderr) {
            return Ok(json!({
                "path": t.shown, "ref": reference, "exists": false, "content": "",
                "binary": false, "truncated": false,
            }));
        }
        return Err(git_fail("cat-file", &out));
    }
    if text::is_binary(&out.stdout) {
        return Ok(json!({
            "path": t.shown, "ref": reference, "exists": true, "content": "",
            "binary": true, "truncated": false,
        }));
    }
    let decoded = String::from_utf8_lossy(&out.stdout);
    let body = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    let (content, truncated) = text::utf8_cut(body, SHOW_CAP);
    Ok(json!({
        "path": t.shown, "ref": reference, "exists": true, "content": content,
        "binary": false, "truncated": truncated,
    }))
}

/// The size is asked first: a version too large to be read whole is refused, never cut.
fn blob_in(w: &Workspace, p: &Value) -> SvcResult {
    let (offset, length) = blob_range(p)?;
    let (t, reference, object) = version_of(w, p)?;
    let sized = git_op(&t.loc.top, &["cat-file", "-s", object.as_str()])?;
    if sized.code != 0 {
        if is_missing(&sized.stderr) {
            return Ok(json!({
                "path": t.shown, "ref": reference, "exists": false, "size": 0,
                "offset": offset, "data": "", "eof": true,
            }));
        }
        return Err(git_fail("cat-file", &sized));
    }
    let text = String::from_utf8_lossy(&sized.stdout).trim().to_string();
    let Ok(size) = text.parse::<u64>() else {
        return Err(git_err(format!("git cat-file gave no size: {text}")));
    };
    if size > BLOB_CAP {
        return Err(SvcError::too_big(&t.shown, size, BLOB_CAP));
    }
    let out = git_op(&t.loc.top, &["cat-file", "blob", object.as_str()])?;
    if out.code != 0 {
        return Err(git_fail("cat-file", &out));
    }
    let bytes = out.stdout;
    if u64::try_from(bytes.len()).ok() != Some(size) {
        let msg = format!("{} changed while it was read", t.shown);
        return Err(git_err(msg));
    }
    let from = usize::try_from(offset).unwrap_or(usize::MAX);
    let rest = bytes.get(from..).unwrap_or_default();
    let count = usize::try_from(length).unwrap_or(usize::MAX);
    let part = rest.get(..count).unwrap_or(rest);
    let eof = part.len() == rest.len();
    Ok(json!({
        "path": t.shown, "ref": reference, "exists": true, "size": size,
        "offset": offset, "data": STANDARD.encode(part), "eof": eof,
    }))
}

// ---- stage, unstage, discard ---------------------------------------------------------------

fn stage_in(w: &Workspace, p: &Value) -> SvcResult {
    let paths = req_str_array(p, "paths", MAX_PATHS)?;
    require_git()?;
    for g in group(w, &paths)? {
        for chunk in g.items.chunks(CHUNK) {
            let mut args = vec!["--literal-pathspecs", "add", "-A", "--"];
            args.extend(chunk.iter().map(|(rel, _)| pathspec(rel)));
            let out = git_op(&g.loc.top, &args)?;
            if out.code != 0 {
                return Err(git_fail("add", &out));
            }
        }
    }
    Ok(Value::Bool(true))
}

fn unstage_in(w: &Workspace, p: &Value) -> SvcResult {
    let paths = req_str_array(p, "paths", MAX_PATHS)?;
    require_git()?;
    for g in group(w, &paths)? {
        let head = git_op(&g.loc.top, &["rev-parse", "--verify", "-q", "HEAD"])?;
        let has_head = head.code == 0;
        let base: &[&str] = if has_head { &RESET } else { &RM_CACHED };
        for chunk in g.items.chunks(CHUNK) {
            let mut args = base.to_vec();
            args.extend(chunk.iter().map(|(rel, _)| pathspec(rel)));
            let out = git_op(&g.loc.top, &args)?;
            // Old gits exit 1 from `reset` when unstaged changes remain; that is not a failure.
            let quiet_one = has_head && out.code == 1 && out.stderr.trim().is_empty();
            if out.code != 0 && !quiet_one {
                let sub = if has_head { "reset" } else { "rm" };
                return Err(git_fail(sub, &out));
            }
        }
    }
    Ok(Value::Bool(true))
}

/// Working-tree changes that discard may touch: not staged, not conflicted, not intent-to-add
/// or intent-to-rename.
fn discardable(c: &Change) -> bool {
    !c.staged && !c.conflict && !matches!(c.status, 'A' | 'R')
}

fn find_change<'a>(changes: &'a [Change], top: &Path, wanted: &Path) -> Option<&'a Change> {
    let hit = |c: &&Change| discardable(c) && same_path(&join_rel(top, &c.rel), wanted);
    changes.iter().find(hit)
}

fn discard_in(w: &Workspace, p: &Value) -> SvcResult {
    let paths = req_str_array(p, "paths", MAX_PATHS)?;
    require_git()?;
    let mut discarded: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for g in group(w, &paths)? {
        let top = &g.loc.top;
        let changes = status_changes(&g.loc)?;
        let mut tracked: Vec<String> = Vec::new();
        let mut untracked: Vec<PathBuf> = Vec::new();
        for (rel, shown) in &g.items {
            match find_change(&changes, top, &join_rel(top, rel)) {
                Some(c) if c.status == 'U' => untracked.push(join_rel(top, &c.rel)),
                Some(c) => tracked.push(c.rel.clone()),
                None => skipped.push(shown.clone()),
            }
        }
        for chunk in tracked.chunks(CHUNK) {
            let mut args = vec!["--literal-pathspecs", "checkout", "-q", "--"];
            args.extend(chunk.iter().map(String::as_str));
            let out = git_op(top, &args)?;
            if out.code != 0 {
                return Err(git_fail("checkout", &out));
            }
        }
        for rel in &tracked {
            discarded.push(display(&join_rel(top, rel)));
        }
        if !untracked.is_empty() {
            if let Err(reason) = crate::trash::move_to_trash_many(&untracked) {
                return Err(discard_trash_error(&untracked, &reason));
            }
        }
        for path in &untracked {
            discarded.push(display(path));
        }
    }
    Ok(json!({"discarded": discarded, "skipped": skipped}))
}

/// E_TRASH naming the first untracked file that is still there.
fn discard_trash_error(untracked: &[PathBuf], reason: &str) -> SvcError {
    let exists = |p: &&PathBuf| std::fs::symlink_metadata(p).is_ok();
    let left = untracked.iter().find(exists);
    let name = match left.or(untracked.first()) {
        Some(path) => display(path),
        None => String::new(),
    };
    let msg = format!("{name} cannot be moved to the trash here ({reason})");
    SvcError::new("E_TRASH", msg)
}

// ---- commit --------------------------------------------------------------------------------

fn commit_in(w: &Workspace, p: &Value) -> SvcResult {
    let message = opt_str(p, "message")?.unwrap_or_default().trim();
    if message.is_empty() {
        return Err(SvcError::bad_param("message"));
    }
    let all = opt_bool(p, "all", false);
    let amend = opt_bool(p, "amend", false);
    require_git()?;
    let loc = pick_repo(w, p, all)?;
    if amend {
        // Amend may only change the message: no staged changes needed, but a commit.
        let head = git_op(&loc.top, &["rev-parse", "-q", "--verify", "HEAD"])?;
        if head.code != 0 {
            return Err(SvcError::new("E_NOCHANGES", NO_AMEND));
        }
    } else if !has_changes(&loc, all)? {
        let msg = if all { NO_CHANGES } else { NO_STAGED };
        return Err(SvcError::new("E_NOCHANGES", msg));
    }
    let mut args = vec!["commit", "-q"];
    if amend {
        args.push("--amend");
    }
    if loc.sub.is_empty() {
        if all {
            args.push("-a");
        }
    } else {
        // The user only sees the subfolder: never commit anything outside it.
        refuse_outside(&loc)?;
        if all {
            let sub = loc.sub.as_str();
            let update = ["--literal-pathspecs", "add", "-u", "--", sub];
            let out = git_op(&loc.top, &update)?;
            if out.code != 0 {
                return Err(git_fail("add", &out));
            }
        }
    }
    args.extend(["-F", "-"]);
    let run = run_git(
        &loc.top,
        &args,
        Some(message.as_bytes()),
        COMMIT_TIMEOUT,
        OnTimeout::Leave,
    );
    let out = match run {
        Ok(out) => out,
        Err(e) if e.code == "E_TIMEOUT" => return Err(SvcError::timeout(SLOW_COMMIT)),
        Err(e) => return Err(e),
    };
    if out.code != 0 {
        return Err(git_fail("commit", &out));
    }
    let head = git_op(&loc.top, &["rev-parse", "HEAD"])?;
    let sha = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let commit = (head.code == 0 && !sha.is_empty()).then_some(sha);
    Ok(json!({"root": display(&loc.top), "commit": commit}))
}

/// Staged changes, or with `all` also tracked working-tree changes (never untracked files).
fn has_changes(loc: &RepoLoc, all: bool) -> Result<bool, SvcError> {
    let changes = status_changes(loc)?;
    let staged = changes.iter().any(|c| c.staged);
    let tracked = |c: &Change| !c.staged && !c.conflict && c.status != 'U';
    Ok(staged || (all && changes.iter().any(tracked)))
}

/// The repository to commit in: `root` when given; the only one; or the only one with changes.
pub(crate) fn pick_repo(w: &Workspace, p: &Value, all: bool) -> Result<RepoLoc, SvcError> {
    let mut repos: Vec<(PathBuf, RepoLoc)> = Vec::new();
    let mut refused: Option<String> = None;
    for root in &w.roots {
        match probe(w, root) {
            RepoProbe::Repo(loc) => {
                if !repos.iter().any(|(_, r)| same_path(&r.top, &loc.top)) {
                    repos.push((root.clone(), loc));
                }
            }
            RepoProbe::Refused(msg) => refused = Some(msg),
            RepoProbe::NotARepo => {}
        }
    }
    if let Some(wanted) = opt_str(p, "root")? {
        let path = Path::new(wanted);
        for (root, loc) in repos {
            if same_path(&loc.top, path) || same_path(&root, path) {
                return Ok(loc);
            }
        }
        let msg = format!("{wanted} is not a Git repository of this folder");
        return Err(SvcError::new("E_NOREPO", msg));
    }
    if repos.len() <= 1 {
        return match repos.pop() {
            Some((_, loc)) => Ok(loc),
            None => Err(no_repository(refused)),
        };
    }
    let mut with_changes: Vec<RepoLoc> = Vec::new();
    for (_, loc) in repos {
        if has_changes(&loc, all)? {
            with_changes.push(loc);
        }
    }
    if with_changes.len() == 1 {
        if let Some(loc) = with_changes.pop() {
            return Ok(loc);
        }
    }
    let msg = "this folder has several Git repositories: pass root";
    Err(SvcError::new("E_BADPARAM", msg))
}

fn no_repository(refused: Option<String>) -> SvcError {
    match refused {
        Some(msg) => git_err(msg),
        None => SvcError::new("E_NOREPO", "no Git repository is open in this folder"),
    }
}

/// A subfolder workspace must not commit what is staged outside the subfolder.
fn refuse_outside(loc: &RepoLoc) -> Result<(), SvcError> {
    // --no-renames: a rename into the folder must also list its old name outside it.
    let args = ["diff", "--cached", "--no-renames", "--name-only", "-z"];
    let out = git_op(&loc.top, &args)?;
    if out.code != 0 {
        return Err(git_fail("diff", &out));
    }
    let prefix = format!("{}/", loc.sub);
    for raw in out.stdout.split(|b| *b == 0) {
        let name = String::from_utf8_lossy(raw);
        if name.is_empty() || name == loc.sub.as_str() || name.starts_with(&prefix) {
            continue;
        }
        let msg = format!(
            "the repository has staged changes outside this folder ({name}): \
             commit them from the repository folder or a terminal"
        );
        return Err(SvcError::new("E_REFUSED", msg));
    }
    Ok(())
}

// ---- init ----------------------------------------------------------------------------------

/// `git init` in the first root, unless it is in a repository or has any `.git` (a broken or
/// refused repository is never re-initialised).
fn init_in(w: &Workspace) -> SvcResult {
    require_git()?;
    let root = match w.roots.first() {
        Some(root) => root,
        None => return Err(SvcError::new("E_NOWS", "this workspace has no folder")),
    };
    let shown = display(root);
    let has_dot_git = std::fs::symlink_metadata(root.join(".git")).is_ok();
    if has_dot_git || is_repo(root) {
        let msg = format!("{shown} is already a Git repository");
        return Err(SvcError::new("E_EXISTS", msg));
    }
    let out = git_op(root, &["init", "-q"])?;
    if out.code != 0 {
        return Err(git_fail("init", &out));
    }
    lock(&w.git).probes.clear();
    Ok(json!({ "root": shown }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_workspace;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = git_op(dir, args).unwrap();
        assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn write(dir: &Path, rel: &str, text: &str) {
        let path = join_rel(dir, rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A new repository with one commit of `files`.
    fn repo(name: &str, files: &[&str]) -> Option<(PathBuf, Workspace)> {
        if !test_git_env() {
            return None;
        }
        let dir = temp_root(name);
        git(&dir, &["init", "-q"]);
        for f in files {
            write(&dir, f, &format!("{f}\n"));
        }
        if !files.is_empty() {
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "first"]);
        }
        let w = test_workspace(vec![dir.clone()]);
        Some((dir, w))
    }

    fn rows(status: &Value, dir: &Path) -> Vec<(String, String, bool)> {
        let mut out = Vec::new();
        for c in status["repos"][0]["changes"].as_array().unwrap() {
            let path = c["path"].as_str().unwrap();
            let rel = rel_after(Path::new(path), dir);
            let letter = c["status"].as_str().unwrap().to_string();
            out.push((rel, letter, c["staged"].as_bool().unwrap()));
        }
        out
    }

    fn rows_of(w: &Workspace, dir: &Path) -> Vec<(String, String, bool)> {
        rows(&status_value(w), dir)
    }

    fn read_text(dir: &Path, rel: &str) -> String {
        std::fs::read_to_string(join_rel(dir, rel)).unwrap()
    }

    fn row(rel: &str, letter: &str, staged: bool) -> (String, String, bool) {
        (rel.to_string(), letter.to_string(), staged)
    }

    fn code(r: SvcResult) -> &'static str {
        match r {
            Ok(v) => panic!("expected an error, got {v}"),
            Err(e) => e.code,
        }
    }

    #[test]
    fn subcommands_and_refs() {
        let args = ["-c", "core.fsmonitor=false", "status"];
        assert_eq!(subcommand(&args), "status");
        assert_eq!(subcommand(&["--literal-pathspecs", "add"]), "add");
        assert_eq!(subcommand(&["-C", "x", "init"]), "init");
        assert!(valid_ref("HEAD~1"));
        assert!(valid_ref("origin/main"));
        assert!(!valid_ref("--output=x"));
        assert!(!valid_ref("a b"));
        assert!(!valid_ref(""));
        assert_eq!(repo_rel("", "a/b"), "a/b");
        assert_eq!(repo_rel("sub", ""), "sub");
        assert_eq!(repo_rel("sub", "a"), "sub/a");
        assert_eq!(pathspec(""), ".");
        assert!(is_missing(
            "fatal: path 'x' exists on disk, but not in 'HEAD'"
        ));
        assert!(is_missing("fatal: invalid object name 'HEAD'."));
        assert!(!is_missing("fatal: unable to read 0123"));
    }

    #[test]
    fn status_show_and_branch() {
        let files = ["staged.js", "mod.js", "gone.js", "old-name.js"];
        let Some((dir, w)) = repo("git-status", &files) else {
            return;
        };
        write(&dir, "staged.js", "s2\n");
        git(&dir, &["add", "staged.js"]);
        write(&dir, "staged.js", "s3\n");
        git(&dir, &["mv", "old-name.js", "new-name.js"]);
        write(&dir, "added.js", "a\n");
        git(&dir, &["add", "added.js"]);
        write(&dir, "mod.js", "m2\n");
        std::fs::remove_file(dir.join("gone.js")).unwrap();
        write(&dir, "untracked.txt", "u\n");

        let st = status_value(&w);
        assert_eq!(st["available"], true);
        let repo = &st["repos"][0];
        assert_eq!(repo["root"], display(&dir));
        assert_eq!(repo["branch"], "main");
        assert_eq!(repo["commit"], git(&dir, &["rev-parse", "HEAD"]));
        assert_eq!(repo["upstream"], Value::Null);
        assert_eq!(repo["ahead"], Value::Null);
        assert_eq!(repo["message"], "");
        let expected = vec![
            row("added.js", "A", true),
            row("new-name.js", "R", true),
            row("staged.js", "M", true),
            row("gone.js", "D", false),
            row("mod.js", "M", false),
            row("staged.js", "M", false),
            row("untracked.txt", "U", false),
        ];
        assert_eq!(rows(&st, &dir), expected);
        let renamed = &repo["changes"][1];
        assert_eq!(renamed["originalPath"], display(&dir.join("old-name.js")));

        let p = json!({"path": "mod.js"});
        let head = show_in(&w, &p).unwrap();
        assert_eq!(head["content"], "mod.js\n");
        assert_eq!(head["ref"], "HEAD");
        assert_eq!(head["exists"], true);
        assert_eq!(head["path"], display(&dir.join("mod.js")));
        let p = json!({"path": "staged.js", "ref": "~"});
        assert_eq!(show_in(&w, &p).unwrap()["content"], "s2\n");
        let p = json!({"path": "added.js", "ref": "HEAD"});
        let added = show_in(&w, &p).unwrap();
        assert_eq!(added["exists"], false);
        assert_eq!(added["content"], "");
        let p = json!({"path": "untracked.txt", "ref": "~"});
        assert_eq!(show_in(&w, &p).unwrap()["exists"], false);
        let p = json!({"path": "mod.js", "ref": "--output=x"});
        let e = show_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(e.message.contains("invalid ref"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn blob_bytes(r: &Value) -> Vec<u8> {
        STANDARD.decode(r["data"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn blob_reads_head_the_index_and_missing_versions() {
        let Some((dir, w)) = repo("git-blob", &["a.txt"]) else {
            return;
        };
        let picture = dir.join("p.png");
        let head: Vec<u8> = (0..=255u8).cycle().take(2500).collect();
        std::fs::write(&picture, &head).unwrap();
        git(&dir, &["add", "p.png"]);
        git(&dir, &["commit", "-q", "-m", "picture"]);
        std::fs::write(&picture, b"staged\0").unwrap();
        git(&dir, &["add", "p.png"]);
        std::fs::write(&picture, b"on disk\0").unwrap();
        std::fs::write(dir.join("new.png"), b"new\0").unwrap();

        let mut joined: Vec<u8> = Vec::new();
        let mut ends: Vec<Option<bool>> = Vec::new();
        for offset in [0, 1000, 2000] {
            let p = json!({"path": "p.png", "offset": offset, "length": 1000});
            let r = blob_in(&w, &p).unwrap();
            assert_eq!(r["path"], display(&picture));
            assert_eq!(r["ref"], "HEAD");
            assert_eq!(r["exists"], true);
            assert_eq!(r["size"], 2500);
            assert_eq!(r["offset"], offset);
            joined.extend(blob_bytes(&r));
            ends.push(r["eof"].as_bool());
        }
        assert_eq!(joined, head);
        assert_eq!(ends, [Some(false), Some(false), Some(true)]);
        for offset in [2500, u64::MAX] {
            let p = json!({"path": "p.png", "offset": offset});
            let r = blob_in(&w, &p).unwrap();
            assert_eq!(r["data"], "");
            assert_eq!(r["size"], 2500);
            assert_eq!(r["eof"], true);
        }

        for index in ["~", ":0"] {
            let r = blob_in(&w, &json!({"path": "p.png", "ref": index})).unwrap();
            assert_eq!(r["ref"], index);
            assert_eq!(r["eof"], true);
            assert_eq!(blob_bytes(&r), b"staged\0");
        }
        for reference in ["HEAD", "~"] {
            let p = json!({"path": "new.png", "ref": reference});
            let missing = json!({
                "path": display(&dir.join("new.png")), "ref": reference, "exists": false,
                "size": 0, "offset": 0, "data": "", "eof": true,
            });
            assert_eq!(blob_in(&w, &p).unwrap(), missing);
        }

        let p = json!({"path": "p.png", "ref": "--output=x"});
        let e = blob_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(e.message.contains("invalid ref"));
        let p = json!({"path": "p.png", "length": 0});
        assert_eq!(code(blob_in(&w, &p)), "E_BADPARAM");
        let p = json!({"path": "../p.png"});
        assert_eq!(code(blob_in(&w, &p)), "E_OUTSIDE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stage_and_unstage_before_the_first_commit() {
        let Some((dir, w)) = repo("git-stage", &[]) else {
            return;
        };
        write(&dir, "f.txt", "f\n");
        stage_in(&w, &json!({"paths": ["f.txt"]})).unwrap();
        assert_eq!(rows_of(&w, &dir), vec![row("f.txt", "A", true)]);
        let st = status_value(&w);
        assert_eq!(st["repos"][0]["commit"], Value::Null);
        assert_eq!(st["repos"][0]["branch"], "main");
        unstage_in(&w, &json!({"paths": ["f.txt"]})).unwrap();
        assert_eq!(rows_of(&w, &dir), vec![row("f.txt", "U", false)]);
        let p = json!({"paths": ["f.txt"]});
        stage_in(&w, &p).unwrap();
        commit_in(&w, &json!({"message": "one"})).unwrap();

        // With a HEAD: reset.
        write(&dir, "f.txt", "f2\n");
        stage_in(&w, &p).unwrap();
        assert_eq!(rows_of(&w, &dir), vec![row("f.txt", "M", true)]);
        unstage_in(&w, &p).unwrap();
        assert_eq!(rows_of(&w, &dir), vec![row("f.txt", "M", false)]);
        let outside = json!({"paths": [".."]});
        assert_eq!(code(stage_in(&w, &outside)), "E_OUTSIDE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_restores_tracked_files_and_skips_staged_ones() {
        let Some((dir, w)) = repo("git-discard", &["a.txt", "s.txt"]) else {
            return;
        };
        write(&dir, "a.txt", "changed\n");
        write(&dir, "s.txt", "staged\n");
        git(&dir, &["add", "s.txt"]);
        let p = json!({"paths": ["a.txt", "s.txt"]});
        let r = discard_in(&w, &p).unwrap();
        assert_eq!(r["discarded"], json!([display(&dir.join("a.txt"))]));
        assert_eq!(r["skipped"], json!([display(&dir.join("s.txt"))]));
        assert_eq!(read_text(&dir, "a.txt"), "a.txt\n");
        assert_eq!(read_text(&dir, "s.txt"), "staged\n");

        if cfg!(any(windows, target_os = "macos")) {
            write(&dir, "new.txt", "n\n");
            let r = discard_in(&w, &json!({"paths": ["new.txt"]})).unwrap();
            assert_eq!(r["discarded"], json!([display(&dir.join("new.txt"))]));
            assert!(!dir.join("new.txt").exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commit_rules() {
        let Some((dir, w)) = repo("git-commit", &["a.txt"]) else {
            return;
        };
        write(&dir, "a.txt", "two\n");
        write(&dir, "untracked.txt", "u\n");
        let e = commit_in(&w, &json!({"message": "x"})).unwrap_err();
        assert_eq!(e.code, "E_NOCHANGES");
        assert!(e.message.contains("no staged changes"));
        let blank = json!({"message": "  "});
        assert_eq!(code(commit_in(&w, &blank)), "E_BADPARAM");

        let p = json!({"message": " all tracked ", "all": true});
        let r = commit_in(&w, &p).unwrap();
        assert_eq!(r["root"], display(&dir));
        assert_eq!(r["commit"], git(&dir, &["rev-parse", "HEAD"]));
        assert_eq!(git(&dir, &["log", "-1", "--format=%s"]), "all tracked");
        // The untracked file was not committed.
        let st = status_value(&w);
        assert_eq!(rows(&st, &dir), vec![row("untracked.txt", "U", false)]);
        let p = json!({"message": "x", "all": true});
        assert_eq!(code(commit_in(&w, &p)), "E_NOCHANGES");

        stage_in(&w, &json!({"paths": ["untracked.txt"]})).unwrap();
        let p = json!({"message": "x", "root": display(&dir.join("elsewhere"))});
        assert_eq!(code(commit_in(&w, &p)), "E_NOREPO");
        let p = json!({"message": "add it", "root": display(&dir)});
        commit_in(&w, &p).unwrap();
        assert!(rows_of(&w, &dir).is_empty());

        // Amend: a new message with nothing staged; the number of commits stays.
        let before = git(&dir, &["rev-list", "--count", "HEAD"]);
        let p = json!({"message": "added it", "amend": true});
        let r = commit_in(&w, &p).unwrap();
        assert_eq!(r["commit"], git(&dir, &["rev-parse", "HEAD"]));
        assert_eq!(git(&dir, &["log", "-1", "--format=%s"]), "added it");
        assert_eq!(git(&dir, &["rev-list", "--count", "HEAD"]), before);
        let _ = std::fs::remove_dir_all(&dir);

        let Some((empty, we)) = repo("git-amend-empty", &[]) else {
            return;
        };
        let p = json!({"message": "x", "amend": true});
        assert_eq!(code(commit_in(&we, &p)), "E_NOCHANGES");
        let _ = std::fs::remove_dir_all(&empty);
    }

    #[test]
    fn init_and_probes() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("git-init");
        let w = test_workspace(vec![dir.clone()]);
        assert_eq!(repo_loc(&dir), RepoProbe::NotARepo);
        assert!(!is_repo(&dir));
        assert_eq!(status_value(&w), json!({"available": true, "repos": []}));
        let r = init_in(&w).unwrap();
        assert_eq!(r["root"], display(&dir));
        assert!(is_repo(&dir));
        assert_eq!(code(init_in(&w)), "E_EXISTS");

        // A `.git` file that points nowhere: refused (shown as the repo's error), never re-inited.
        let broken = temp_root("git-broken");
        std::fs::write(broken.join(".git"), "gitdir: ./nowhere\n").unwrap();
        assert!(matches!(repo_loc(&broken), RepoProbe::Refused(_)));
        let wb = test_workspace(vec![broken.clone()]);
        assert_eq!(code(init_in(&wb)), "E_EXISTS");
        let st = status_value(&wb);
        assert!(st["repos"][0]["error"].is_string());
        assert_eq!(st["repos"][0]["changes"], json!([]));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&broken);
    }

    #[test]
    fn run_git_env_passes_a_temporary_index() {
        let Some((dir, _)) = repo("git-env", &["a.txt"]) else {
            return;
        };
        let index = dir.join(".git").join("index");
        let before = std::fs::read(&index).unwrap();
        let tmp = dir.join(".git").join("tp-test-index");
        let env = [("GIT_INDEX_FILE", tmp.as_os_str())];
        let timeout = Duration::from_secs(20);
        let args = ["read-tree", "--empty"];
        let out = run_git_env(&dir, &args, None, timeout, OnTimeout::Kill, &env).unwrap();
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(tmp.is_file(), "git wrote the temporary index");
        let after = std::fs::read(&index).unwrap();
        assert_eq!(after, before, ".git/index untouched");
        let staged = git(&dir, &["ls-files"]);
        assert_eq!(staged, "a.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_tool_passes_arguments_stdin_and_environment() {
        let Ok(git) = git_path() else {
            return;
        };
        let timeout = Duration::from_secs(20);
        let out = run_tool(&git, &["--version"], None, timeout, &[], &["GIT_DIR"]).unwrap();
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));
        let args = ["hash-object", "--stdin"];
        let out = run_tool(&git, &args, Some(b"x\n"), timeout, &[], &[]).unwrap();
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_eq!(oid.len(), 40, "{oid} {}", out.stderr);
        // The environment reaches it: a malformed GIT_CONFIG_PARAMETERS makes git fail.
        let env = [("GIT_CONFIG_PARAMETERS", OsStr::new("'no-equals-sign"))];
        let out = run_tool(&git, &["config", "--list"], None, timeout, &env, &[]).unwrap();
        assert_ne!(out.code, 0);
    }

    #[test]
    fn the_common_dir_of_a_repository_and_a_linked_worktree() {
        let Some((dir, _)) = repo("git-common", &["a.txt"]) else {
            return;
        };
        let RepoProbe::Repo(loc) = repo_loc(&dir) else {
            panic!("not a repo");
        };
        let dot_git = dunce::canonicalize(dir.join(".git")).unwrap();
        assert_eq!(loc.common, dot_git);
        assert_eq!(loc.git_dir, loc.common);
        let linked = dir.with_file_name(format!("tp-svc-git-common-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&linked);
        let target = display(&linked);
        let args = ["worktree", "add", "-q", "-b", "other", target.as_str()];
        git(&dir, &args);
        let RepoProbe::Repo(wt) = repo_loc(&linked) else {
            panic!("the worktree is not a repo");
        };
        assert_eq!(wt.top, dunce::canonicalize(&linked).unwrap());
        assert_eq!(wt.common, loc.common);
        assert_ne!(wt.git_dir, wt.common);
        assert!(path_starts_with(&wt.git_dir, &loc.common));
        let _ = std::fs::remove_dir_all(&linked);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_subfolder_workspace_commits_only_its_folder() {
        let files = ["outside.txt", "sub/in.txt", "sub/other.txt"];
        let Some((dir, _)) = repo("git-sub", &files) else {
            return;
        };
        let sub = dir.join("sub");
        let w = test_workspace(vec![sub.clone()]);
        match repo_loc(&sub) {
            RepoProbe::Repo(loc) => {
                assert_eq!(loc.sub, "sub");
                assert_eq!(loc.top, dir);
            }
            other => panic!("not a repo: {other:?}"),
        }
        write(&dir, "outside.txt", "changed\n");
        write(&dir, "sub/in.txt", "changed\n");
        // Only the subfolder's changes are listed.
        let expected = vec![row("sub/in.txt", "M", false)];
        assert_eq!(rows_of(&w, &dir), expected);

        git(&dir, &["add", "outside.txt"]);
        let p = json!({"message": "x", "all": true});
        let e = commit_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.contains("outside.txt"));

        git(&dir, &["reset", "-q", "HEAD", "--", "outside.txt"]);
        commit_in(&w, &p).unwrap();
        let committed = git(&dir, &["show", "--name-only", "--format=", "HEAD"]);
        assert_eq!(committed, "sub/in.txt");
        let left = git(&dir, &["status", "--porcelain"]);
        assert_eq!(left, "M outside.txt");

        // A rename into the folder also deletes a file outside it: refused as well.
        git(&dir, &["checkout", "-q", "--", "outside.txt"]);
        git(&dir, &["mv", "outside.txt", "sub/moved.txt"]);
        let p = json!({"message": "y"});
        let e = commit_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.contains("outside.txt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktrees_list_the_checkouts_of_the_repository() {
        let Some((dir, _w)) = repo("git-wts", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("git-wts-core");
        let linked = temp_root("git-wts-feat");
        std::fs::remove_dir(&linked).unwrap();
        let linked_s = display(&linked);
        let add = ["worktree", "add", "-q", "-b", "feat", linked_s.as_str()];
        git(&dir, &add);
        write(&linked, "b.txt", "new\n");
        git(&linked, &["commit", "-q", "--allow-empty", "-m", "second"]);
        let RepoProbe::Repo(loc) = repo_loc(&linked) else {
            panic!("not a repository");
        };
        let v = worktrees_value(&core, &loc, true).unwrap();
        let path_of = |x: &Value| PathBuf::from(x.as_str().unwrap_or_default());
        assert!(same_path(&path_of(&v["repo"]["top"]), &linked));
        assert!(same_path(&path_of(&v["repo"]["main"]), &dir));
        let list = v["list"].as_array().unwrap();
        assert_eq!(list.len(), 2, "{v}");
        // The main checkout comes first.
        let main = &list[0];
        assert!(same_path(&path_of(&main["path"]), &dir));
        assert_eq!(main["main"], true);
        assert_eq!(main["current"], false);
        assert!(main["branch"].is_string());
        let main_counts = (main["changes"].as_u64(), main["ahead"].as_u64());
        assert_eq!(main_counts, (Some(0), Some(1)));
        let feat = &list[1];
        assert!(same_path(&path_of(&feat["path"]), &linked));
        let name = linked.file_name().unwrap().to_str().unwrap();
        assert_eq!(feat["name"], name);
        assert_eq!(feat["branch"], "feat");
        assert_eq!(feat["main"], false);
        assert_eq!(feat["current"], true);
        assert_eq!(feat["detached"], false);
        assert_eq!(feat["locked"], false);
        assert_eq!(feat["prunable"], false);
        assert_eq!(feat["head"].as_str().map(str::len), Some(40));
        let feat_counts = (feat["changes"].as_u64(), feat["ahead"].as_u64());
        assert_eq!(feat_counts, (Some(1), Some(2)));
        assert!(feat.get("ws").is_none());
        // Without the counts: the same entries, and git runs in no worktree.
        let quick = worktrees_value(&core, &loc, false).unwrap();
        let bare = quick["list"].as_array().unwrap();
        assert_eq!(bare.len(), 2, "{quick}");
        for (t, full) in bare.iter().zip(list) {
            assert_eq!(t["path"], full["path"]);
            assert_eq!(t["branch"], full["branch"]);
            assert!(t.get("changes").is_none());
            assert!(t.get("ahead").is_none());
        }
        let _ = std::fs::remove_dir_all(&linked);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }
}
