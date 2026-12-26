//! `git.clone` (Continue on this Mac): clones a repository into a new folder `<parent>/<name>`
//! and opens it as a workspace. The URL is checked first (no `ext::` / `fd::` transports, no
//! `file://` and no local paths), git runs with argv only and never prompts, and only the folder
//! this call created is ever removed. The mirror (`sync.mirror`) clones the same way, with the
//! saved GitHub token, into the first free folder name.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::git::{self, run_git_env, GitOut, OnTimeout};
use crate::github::{redact, TokenAuth};
use crate::params::{opt_str, req_str};
use crate::svccore::{Caller, Core};
use crate::util::{display, path_starts_with, same_path};

/// A clone may take this long (large repositories over a slow line); so may a background fetch
/// through the download proxy (C4.1).
pub(crate) const CLONE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_URL: usize = 2048;
const MAX_BRANCH: usize = 255;
const OWN_FOLDERS: &str = "TermPocket's own folders cannot hold repositories";
const BAD_URL: &str = "use the repository's https://, ssh:// or user@host:path address";
const NO_NAME: &str = "the folder name cannot be taken from the address: give a name";
/// Internal: the remote has no such branch (one more try without `--branch`).
const NO_BRANCH: &str = "E_GIT_NOBRANCH";
/// stderr (lowercased) of a clone that could not sign in.
const AUTH_SIGNS: [&str; 7] = [
    "authentication failed",
    "could not read username",
    "could not read password",
    "permission denied (publickey)",
    "terminal prompts disabled",
    "host key verification failed",
    "invalid username or password",
];

/// `git worktree add` may take this long (a large checkout).
const WT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The safety flags of every git run that may reach a remote (no `ext::` helpers, no `file://`).
const SAFE: [&str; 4] = [
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.file.allow=never",
];
/// The same in the tests (`file://` remotes are local bare repositories there).
const SAFE_TEST: [&str; 4] = [
    "-c",
    "protocol.ext.allow=never",
    "-c",
    "protocol.file.allow=always",
];

/// Test hook: `file://` addresses (a local bare repository) are allowed. `proxy`: the port of
/// the local download proxy for https remotes (C4.1).
#[derive(Debug, Default, Clone, Copy)]
struct Opts {
    allow_file: bool,
    proxy: Option<u16>,
}

/// `git.clone {parent, url, name?, branch?}` → `{ws, path, name, branch, branchMissing?}`.
pub fn clone(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    clone_with(core, p, Opts::default())
}

fn clone_with(core: &Arc<Core>, p: &Value, opts: Opts) -> SvcResult {
    let url = req_str(p, "url")?;
    check_url(url, opts.allow_file)?;
    let given = opt_str(p, "name")?.filter(|n| !n.is_empty());
    let name = match given {
        Some(n) => n.to_string(),
        None => derived_name(url)?,
    };
    crate::gitnew::valid_repo_name(&name)?;
    let branch = opt_str(p, "branch")?.filter(|b| !b.is_empty());
    if let Some(b) = branch {
        check_branch(b)?;
    }
    let parent = parent_dir(core, req_str(p, "parent")?)?;
    git::require_git()?;
    // The workspace is opened at the end: fail before anything is created.
    core.machine_id()?;
    let target = make_folder(&parent, &name)?;
    let missing = match run_clone(&parent, &target, url, branch, opts, None) {
        Ok(missing) => missing,
        Err(e) => {
            remove_new(core, &target);
            return Err(e);
        }
    };
    let head = current_branch(&target);
    let info = match crate::workspace::open_folder(core, &target) {
        Ok(info) => info,
        Err(e) => {
            remove_new(core, &target);
            return Err(e);
        }
    };
    let ws = info.get("ws").cloned().unwrap_or(Value::Null);
    let mut v = json!({"ws": ws, "path": display(&target), "name": name, "branch": head});
    if missing {
        crate::fs::set_field(&mut v, "branchMissing", Value::Bool(true));
    }
    // Never the URL: it may hold a credential.
    core.log(&format!("cloned a repository into {}", display(&target)));
    Ok(v)
}

/// The mirror's clone (`sync.mirror`): `url` into a new folder `<parent>/<name>` (`<name> (2)`,
/// … when that is taken; `parent` is made when it is missing), on `branch` when the remote has
/// it, with the saved GitHub token (once more without it when it is refused). An https clone
/// goes through the download proxy at `proxy` (C4.1). Returns the new folder; `E_GIT_AUTH` when
/// git could not sign in.
pub(crate) fn clone_for_mirror(
    core: &Core,
    parent: &Path,
    name: &str,
    url: &str,
    branch: Option<&str>,
    proxy: Option<u16>,
) -> Result<PathBuf, SvcError> {
    let opts = Opts {
        allow_file: cfg!(test),
        proxy,
    };
    check_url(url, opts.allow_file)?;
    let branch = branch.filter(|b| check_branch(b).is_ok());
    git::require_git()?;
    if let Err(e) = std::fs::create_dir_all(parent) {
        return Err(SvcError::io("create", &display(parent), &e));
    }
    let parent = parent_dir(core, &display(parent))?;
    let target = free_folder(&parent, name)?;
    let auth = crate::github::token_auth(core, url);
    let mut result = run_clone(&parent, &target, url, branch, opts, auth.as_ref());
    let refused = result.as_ref().is_err_and(|e| e.code == "E_GIT_AUTH");
    if auth.is_some() && refused {
        let again = reset_folder(&target);
        result = again.and_then(|()| run_clone(&parent, &target, url, branch, opts, None));
    }
    if let Err(e) = result {
        remove_new(core, &target);
        return Err(e);
    }
    core.log(&format!("cloned a repository into {}", display(&target)));
    Ok(target)
}

// ---- checks ----------------------------------------------------------------------------------

/// https / http / ssh / git URLs, or scp-like `user@host:path`. Never an option (`-…`), a
/// transport helper (`ext::`, `fd::`), `file://` (unless `allow_file`) or a local path.
fn check_url(url: &str, allow_file: bool) -> Result<(), SvcError> {
    let bad = || SvcError::new("E_BADPARAM", BAD_URL);
    let odd = |c: char| c.is_control() || c.is_whitespace();
    if url.is_empty() || url.len() > MAX_URL || url.starts_with('-') || url.chars().any(odd) {
        return Err(bad());
    }
    let lower = url.to_ascii_lowercase();
    if allow_file && lower.starts_with("file://") {
        return Ok(());
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        let Some(rest) = lower.strip_prefix(scheme) else {
            continue;
        };
        let authority = rest.split('/').next().unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        if host.is_empty() || host.starts_with('-') {
            return Err(bad());
        }
        return Ok(());
    }
    if url.contains("::") || url.contains("://") || url.contains('\\') || !scp_like(url) {
        return Err(bad());
    }
    Ok(())
}

/// `[user@]host:path` with no '/' before the ':' and a host of 2+ characters (so `C:/x` is not
/// one).
fn scp_like(url: &str) -> bool {
    let Some((before, path)) = url.split_once(':') else {
        return false;
    };
    if path.is_empty() || before.contains('/') {
        return false;
    }
    let (user, host) = before.rsplit_once('@').unwrap_or(("", before));
    let user_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~');
    let host_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    let host_ok = host.len() >= 2 && !host.starts_with('-') && host.bytes().all(host_byte);
    host_ok && user.bytes().all(user_byte)
}

/// The last part of the address without `.git`: `https://h/o/my-repo.git` → `my-repo`.
fn name_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim_end_matches('/');
    let last = trimmed.rsplit(['/', ':']).next()?;
    let base = if last.to_ascii_lowercase().ends_with(".git") {
        last.get(..last.len() - 4)?
    } else {
        last
    };
    (!base.is_empty()).then(|| base.to_string())
}

/// [`name_from_url`], or E_BADPARAM.
fn derived_name(url: &str) -> Result<String, SvcError> {
    match name_from_url(url) {
        Some(name) => Ok(name),
        None => Err(SvcError::new("E_BADPARAM", NO_NAME)),
    }
}

/// A branch name passed to `--branch`: no option, no whitespace or control characters.
fn check_branch(b: &str) -> Result<(), SvcError> {
    let odd = |c: char| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c);
    if b.len() > MAX_BRANCH || b.starts_with('-') || b.contains("..") || b.chars().any(odd) {
        return Err(SvcError::bad_param("branch"));
    }
    Ok(())
}

/// The parent folder: absolute, existing, canonical, a folder, and not under TermPocket's own
/// config or data folders (as `git.createRepo`).
fn parent_dir(core: &Core, input: &str) -> Result<PathBuf, SvcError> {
    let raw = Path::new(input);
    if input.trim().is_empty() || input.contains('\0') || !raw.is_absolute() {
        return Err(SvcError::bad_param("parent"));
    }
    let canon = dunce::canonicalize(raw).map_err(|e| SvcError::io("open", input, &e))?;
    if !canon.is_dir() {
        let msg = format!("{input} is not a folder");
        return Err(SvcError::new("E_NOTDIR", msg));
    }
    for own in core.data_paths() {
        let own = dunce::canonicalize(own).unwrap_or_else(|_| own.to_path_buf());
        if path_starts_with(&canon, &own) {
            return Err(SvcError::new("E_REFUSED", OWN_FOLDERS));
        }
    }
    Ok(canon)
}

// ---- the folder ------------------------------------------------------------------------------

/// Creates `<parent>/<name>` (never an existing one, E_EXISTS) and checks that it is where it
/// was meant to be.
fn make_folder(parent: &Path, name: &str) -> Result<PathBuf, SvcError> {
    let target = parent.join(name);
    let shown = display(&target);
    if let Err(e) = std::fs::create_dir(&target) {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(SvcError::exists(&shown));
        }
        return Err(SvcError::io("create", &shown, &e));
    }
    let canon = dunce::canonicalize(&target).ok();
    let up = canon.as_deref().and_then(Path::parent);
    let in_place = up.is_some_and(|up| same_path(up, parent));
    match canon {
        Some(canon) if in_place => Ok(canon),
        _ => {
            // Still empty: remove_dir never takes anything else with it.
            let _ = std::fs::remove_dir(&target);
            let msg = format!("{shown} changed while it was being created");
            Err(SvcError::new("E_REFUSED", msg))
        }
    }
}

/// [`make_folder`] with the first free name: `name`, then `name (2)`, `name (3)`, … (99 at most).
fn free_folder(parent: &Path, name: &str) -> Result<PathBuf, SvcError> {
    let mut last = SvcError::exists(&display(&parent.join(name)));
    for n in 1..100 {
        let candidate = if n == 1 {
            name.to_string()
        } else {
            format!("{name} ({n})")
        };
        match make_folder(parent, &candidate) {
            Err(e) if e.code == "E_EXISTS" => last = e,
            other => return other,
        }
    }
    Err(last)
}

/// Removes the folder this call created, after a failure.
fn remove_new(core: &Core, target: &Path) {
    if let Err(why) = std::fs::remove_dir_all(target) {
        let shown = display(target);
        core.log(&format!(
            "could not remove {shown} after a failed clone: {why}"
        ));
    }
}

/// Empties the folder this call created (before the second try).
fn reset_folder(target: &Path) -> Result<(), SvcError> {
    let shown = display(target);
    if let Err(e) = std::fs::remove_dir_all(target) {
        return Err(SvcError::io("clean", &shown, &e));
    }
    if let Err(e) = std::fs::create_dir(target) {
        return Err(SvcError::io("create", &shown, &e));
    }
    Ok(())
}

// ---- git -------------------------------------------------------------------------------------

/// The clone; one more try without `--branch` when the remote does not have the branch. True
/// when the branch was missing. `auth`: the GitHub token's environment.
fn run_clone(
    parent: &Path,
    target: &Path,
    url: &str,
    branch: Option<&str>,
    opts: Opts,
    auth: Option<&TokenAuth>,
) -> Result<bool, SvcError> {
    match clone_once(parent, target, url, branch, opts, auth) {
        Ok(()) => Ok(false),
        Err(e) if branch.is_some() && e.code == NO_BRANCH => {
            reset_folder(target)?;
            clone_once(parent, target, url, None, opts, auth)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}

fn clone_once(
    parent: &Path,
    target: &Path,
    url: &str,
    branch: Option<&str>,
    opts: Opts,
    auth: Option<&TokenAuth>,
) -> Result<(), SvcError> {
    let target_s = display(target);
    let proxy = proxy_flag(url, opts.proxy);
    let mut args: Vec<&str> = safe_flags(opts.allow_file).to_vec();
    if let Some(flag) = proxy.as_deref() {
        args.extend(["-c", flag]);
    }
    args.extend(["clone", "-q", "--origin", "origin"]);
    if let Some(b) = branch {
        args.extend(["--branch", b]);
    }
    args.extend(["--", url, target_s.as_str()]);
    let out = match auth {
        Some(token) => clone_with_token(parent, &args, token)?,
        None => run_git_env(parent, &args, None, CLONE_TIMEOUT, OnTimeout::Kill, &[])?,
    };
    if out.code != 0 {
        return Err(clone_error(&out));
    }
    Ok(())
}

/// git with the token's environment; the token never shows in what git printed.
fn clone_with_token(parent: &Path, args: &[&str], token: &TokenAuth) -> Result<GitOut, SvcError> {
    let env: Vec<(&str, &OsStr)> = token
        .env
        .iter()
        .map(|(k, v)| (*k, OsStr::new(v.as_str())))
        .collect();
    let secrets: Vec<&str> = token.secrets.iter().map(String::as_str).collect();
    match run_git_env(parent, args, None, CLONE_TIMEOUT, OnTimeout::Kill, &env) {
        Ok(mut out) => {
            out.stderr = redact(&out.stderr, &secrets);
            Ok(out)
        }
        Err(e) => {
            let message = redact(&e.message, &secrets);
            Err(SvcError { message, ..e })
        }
    }
}

/// E_GIT_NOBRANCH (internal), E_GIT_AUTH or E_GIT with the last line git printed.
fn clone_error(out: &GitOut) -> SvcError {
    let lower = out.stderr.to_lowercase();
    let last = last_line(&out.stderr);
    if lower.contains("remote branch") && lower.contains("not found") {
        return SvcError::new(NO_BRANCH, last);
    }
    if AUTH_SIGNS.iter().any(|sign| lower.contains(sign)) {
        let msg = format!("git could not sign in to the remote: {last}");
        return SvcError::new("E_GIT_AUTH", msg);
    }
    git::git_err(format!("git clone failed: {last}"))
}

/// The last non-empty line, at most 500 characters.
fn last_line(text: &str) -> String {
    let line = text.lines().map(str::trim).rfind(|l| !l.is_empty());
    line.unwrap_or("no details").chars().take(500).collect()
}

/// The checked-out branch of the new clone (`None` when HEAD is detached or unborn).
fn current_branch(target: &Path) -> Option<String> {
    let args = ["symbolic-ref", "--short", "-q", "HEAD"];
    let out = git::git_op(target, &args).ok()?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.code == 0 && !name.is_empty()).then_some(name)
}

/// [`SAFE`], or [`SAFE_TEST`] where `file://` remotes are allowed.
fn safe_flags(allow_file: bool) -> [&'static str; 4] {
    if allow_file {
        SAFE_TEST
    } else {
        SAFE
    }
}

/// The `-c` options of a background fetch through the download proxy (`flag`, [`proxy_flag`]):
/// it gets a clone's time, so a stalled transfer (under 1 KB/s for a minute) ends it instead
/// (R3A4).
pub(crate) fn proxy_args(flag: &str) -> [&str; 6] {
    let slow = ["http.lowSpeedLimit=1000", "http.lowSpeedTime=60"];
    ["-c", flag, "-c", slow[0], "-c", slow[1]]
}

/// `http.proxy=http://127.0.0.1:<port>` for an https remote on port 443: the download proxy
/// tunnels only there (C4.1). Other remotes (ssh, another port) are not capped.
pub(crate) fn proxy_flag(url: &str, port: Option<u16>) -> Option<String> {
    let port = port?;
    let scheme = url.get(..8)?;
    if !scheme.eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = url.get(8..)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    let given = match host.strip_prefix('[') {
        Some(v6) => v6.split_once("]:").map(|(_, p)| p),
        None => host.split_once(':').map(|(_, p)| p),
    };
    if host.is_empty() || given.is_some_and(|p| p != "443") {
        return None;
    }
    Some(format!("http.proxy=http://127.0.0.1:{port}"))
}

/// git in `cwd` with the token's environment when there is one.
fn run_auth(cwd: &Path, args: &[&str], auth: Option<&TokenAuth>) -> Result<GitOut, SvcError> {
    match auth {
        Some(token) => clone_with_token(cwd, args, token),
        None => run_git_env(cwd, args, None, CLONE_TIMEOUT, OnTimeout::Kill, &[]),
    }
}

// ---- worktrees (C6.6) ------------------------------------------------------------------------

/// How [`worktree_add`] makes a worktree like the peer's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WtSpec {
    /// `git worktree add <path> <branch>`: the branch is here already.
    Local(String),
    /// `git worktree add --track -b <branch> <path> origin/<branch>`.
    Track(String),
    /// `git worktree add -b <branch> <path> <base>`: a branch on no remote (Get brings its
    /// commits).
    FromBase { branch: String, base: String },
    /// `git worktree add --detach <path> <commit>`.
    Detached(String),
}

/// A quiet fetch of `branch` from `origin` into `refs/remotes/origin/<branch>`, with the saved
/// GitHub token and, for an https remote, the download proxy at `proxy`. False when the remote
/// has no such branch.
pub(crate) fn fetch_quiet(
    core: &Core,
    top: &Path,
    branch: &str,
    proxy: Option<u16>,
) -> Result<bool, SvcError> {
    check_branch(branch)?;
    let got = git::git_op(top, &["remote", "get-url", "origin"])?;
    let url = String::from_utf8_lossy(&got.stdout).trim().to_string();
    if got.code != 0 || url.is_empty() {
        return Err(SvcError::new("E_GIT_NOREMOTE", "the copy has no remote"));
    }
    check_url(&url, cfg!(test))?;
    let refspec = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let proxy = proxy_flag(&url, proxy);
    let mut args: Vec<&str> = safe_flags(cfg!(test)).to_vec();
    if let Some(flag) = proxy.as_deref() {
        args.extend(["-c", flag]);
    }
    args.extend(["fetch", "-q", "--no-tags", "--no-recurse-submodules"]);
    args.extend(["origin", refspec.as_str()]);
    let auth = crate::github::token_auth(core, &url);
    let mut out = run_auth(top, &args, auth.as_ref())?;
    let lower = out.stderr.to_lowercase();
    let refused = AUTH_SIGNS.iter().any(|sign| lower.contains(sign));
    if out.code != 0 && auth.is_some() && refused {
        out = run_auth(top, &args, None)?;
    }
    if out.code == 0 {
        return Ok(true);
    }
    let lower = out.stderr.to_lowercase();
    if lower.contains("couldn't find remote ref") {
        return Ok(false);
    }
    let last = last_line(&out.stderr);
    if AUTH_SIGNS.iter().any(|sign| lower.contains(sign)) {
        let msg = format!("git could not sign in to the remote: {last}");
        return Err(SvcError::new("E_GIT_AUTH", msg));
    }
    Err(git::git_err(format!("git fetch failed: {last}")))
}

/// `git worktree add` in the repository of `main_top`, with the safety flags of a clone. The
/// parent folders of `path` are made.
pub(crate) fn worktree_add(main_top: &Path, path: &Path, spec: &WtSpec) -> Result<(), SvcError> {
    let oid = crate::syncgit::valid_oid;
    let names_ok = match spec {
        WtSpec::Local(b) | WtSpec::Track(b) => check_branch(b).is_ok(),
        WtSpec::FromBase { branch, base } => check_branch(branch).is_ok() && oid(base),
        WtSpec::Detached(head) => oid(head),
    };
    if !names_ok || !path.is_absolute() {
        return Err(SvcError::bad_param("worktree"));
    }
    let parent = path.parent().unwrap_or(main_top);
    if let Err(e) = std::fs::create_dir_all(parent) {
        return Err(SvcError::io("create", &display(parent), &e));
    }
    let shown = display(path);
    let path_s = shown.as_str();
    let tracked = match spec {
        WtSpec::Track(b) => format!("origin/{b}"),
        _ => String::new(),
    };
    let mut args: Vec<&str> = SAFE.to_vec();
    args.extend(["worktree", "add", "-q"]);
    match spec {
        WtSpec::Local(b) => args.extend(["--", path_s, b.as_str()]),
        WtSpec::Track(b) => {
            args.extend(["--track", "-b", b.as_str(), "--", path_s]);
            args.push(tracked.as_str());
        }
        WtSpec::FromBase { branch, base } => {
            args.extend(["-b", branch.as_str(), "--", path_s, base.as_str()]);
        }
        WtSpec::Detached(head) => args.extend(["--detach", "--", path_s, head.as_str()]),
    }
    let out = run_git_env(main_top, &args, None, WT_TIMEOUT, OnTimeout::Kill, &[])?;
    if out.code != 0 {
        let last = last_line(&out.stderr);
        return Err(git::git_err(format!("git worktree add failed: {last}")));
    }
    Ok(())
}

/// `git worktree remove <path>` from the repository of `main_top`: never `--force` (git keeps a
/// worktree with changes or untracked files). The branch is kept.
pub(crate) fn worktree_remove(main_top: &Path, path: &Path) -> Result<(), SvcError> {
    let path_s = display(path);
    let args = ["worktree", "remove", "--", path_s.as_str()];
    let out = git::git_op(main_top, &args)?;
    if out.code != 0 {
        let last = last_line(&out.stderr);
        return Err(git::git_err(format!("git worktree remove failed: {last}")));
    }
    Ok(())
}

/// `git worktree remove --force <path>` from the repository of `main_top`: only for [Remove
/// here], the user's explicit choice (its changes and untracked files go). The branch is kept.
pub(crate) fn worktree_remove_force(main_top: &Path, path: &Path) -> Result<(), SvcError> {
    let path_s = display(path);
    let args = ["worktree", "remove", "--force", "--", path_s.as_str()];
    let out = git::git_op(main_top, &args)?;
    if out.code != 0 {
        let last = last_line(&out.stderr);
        return Err(git::git_err(format!("git worktree remove failed: {last}")));
    }
    Ok(())
}

/// A local HTTP server that answers every request with 401 (a remote that wants a sign-in);
/// returns a repository address on it.
#[cfg(test)]
pub(crate) fn refusing_server() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().take(16) {
            let Ok(mut s) = stream else {
                continue;
            };
            let mut buf = [0u8; 8192];
            let _ = s.read(&mut buf);
            let answer = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"git\"\r\n\
                          Content-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = s.write_all(answer.as_bytes());
        }
    });
    format!("http://127.0.0.1:{port}/o/private.git")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use crate::syncgit::{test_pushed, tgit, twrite};

    fn code(r: SvcResult) -> &'static str {
        match r {
            Ok(v) => panic!("expected an error, got {v}"),
            Err(e) => e.code,
        }
    }

    fn file_url(dir: &Path) -> String {
        let text = display(dir).replace('\\', "/");
        if text.starts_with('/') {
            return format!("file://{text}");
        }
        format!("file:///{text}")
    }

    #[test]
    fn addresses_are_checked() {
        for ok in [
            "https://github.com/o/r.git",
            "http://host:8080/r",
            "ssh://git@host.example.com/o/r.git",
            "git://host/r",
            "git@github.com:o/r.git",
            "host.example.com:o/r",
        ] {
            assert!(check_url(ok, false).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "-x",
            "--upload-pack=x",
            "ext::sh -c touch% /tmp/x",
            "ext::sh",
            "fd::17",
            "file:///tmp/x",
            "FILE:///tmp/x",
            "C:\\x",
            "C:/x",
            "/abs/path",
            "./rel:x",
            "https://",
            "https://-host/x",
            "https://h/a b",
            "a:b",
            "host:",
        ] {
            let e = check_url(bad, false).unwrap_err();
            assert_eq!(e.code, "E_BADPARAM", "{bad}");
        }
        assert!(check_url("file:///tmp/x", true).is_ok());
    }

    #[test]
    fn names_from_addresses() {
        let cases = [
            ("https://github.com/o/my-repo.git", Some("my-repo")),
            ("https://github.com/o/my-repo/", Some("my-repo")),
            ("git@github.com:o/Repo.GIT", Some("Repo")),
            ("host:repo", Some("repo")),
            ("https://h/o/.git", None),
        ];
        for (url, want) in cases {
            assert_eq!(name_from_url(url).as_deref(), want, "{url}");
        }
        assert!(check_branch("feature/x-1").is_ok());
        for bad in ["-x", "a b", "a..b", "a:b", &"b".repeat(300)] {
            assert!(check_branch(bad).is_err(), "{bad}");
        }
        let out = GitOut {
            code: 128,
            stdout: Vec::new(),
            stderr: "Cloning…\nfatal: Authentication failed for 'https://h/r'\n".to_string(),
        };
        assert_eq!(clone_error(&out).code, "E_GIT_AUTH");
        let out = GitOut {
            code: 128,
            stdout: Vec::new(),
            stderr: "warning: x\nfatal: Remote branch nope not found in upstream origin\n"
                .to_string(),
        };
        assert_eq!(clone_error(&out).code, NO_BRANCH);
        let out = GitOut {
            code: 128,
            stdout: Vec::new(),
            stderr: "fatal: repository not found\n\n".to_string(),
        };
        let e = clone_error(&out);
        assert_eq!(e.code, "E_GIT");
        assert_eq!(e.message, "git clone failed: fatal: repository not found");
    }

    #[test]
    fn clone_from_a_local_bare_repository() {
        let Some((bare, src)) = test_pushed("gitclone") else {
            return;
        };
        let (core, base) = test_core("gitclone-core");
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let url = file_url(&bare);
        let allow = Opts {
            allow_file: true,
            proxy: None,
        };
        let caller = Caller::test(1, "c1");
        // file:// is refused outside the tests' allowance.
        let p = json!({"parent": display(&work), "url": url});
        assert_eq!(code(clone(&core, &p, &caller)), "E_BADPARAM");
        let p = json!({"parent": display(&work), "url": url, "name": "copy", "branch": "main"});
        let v = clone_with(&core, &p, allow).unwrap();
        assert_eq!(v["name"], "copy");
        assert_eq!(v["branch"], "main");
        assert!(v.get("branchMissing").is_none());
        assert_eq!(v["ws"].as_str().unwrap().len(), 16);
        let target = work.join("copy");
        assert!(target.join("a.txt").is_file());
        assert_eq!(tgit(&target, &["remote"]), "origin");
        // The target exists now.
        assert_eq!(code(clone_with(&core, &p, allow)), "E_EXISTS");
        assert!(target.join("a.txt").is_file(), "an existing folder is kept");
        // A branch the remote does not have: one more try without it.
        let p = json!({"parent": display(&work), "url": url, "name": "other", "branch": "nope"});
        let v = clone_with(&core, &p, allow).unwrap();
        assert_eq!(v["branchMissing"], true);
        assert_eq!(v["branch"], "main");
        // A failed clone removes only the folder it created.
        let gone = file_url(&base.join("no-such-repo"));
        let p = json!({"parent": display(&work), "url": gone, "name": "broken"});
        assert_eq!(code(clone_with(&core, &p, allow)), "E_GIT");
        assert!(!work.join("broken").exists());
        // TermPocket's own folders are refused.
        let p = json!({"parent": display(&core.data_dir), "url": url, "name": "x"});
        std::fs::create_dir_all(&core.data_dir).unwrap();
        assert_eq!(code(clone_with(&core, &p, allow)), "E_REFUSED");
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn mirror_clones_take_a_free_name_and_report_sign_in() {
        let Some((bare, src)) = test_pushed("gitclone-mirror") else {
            return;
        };
        let (core, base) = test_core("gitclone-mirror-core");
        let parent = base.join("TermPocket Projects").join("WINDOWS-PC");
        std::fs::create_dir_all(parent.join("proj")).unwrap();
        let url = file_url(&bare);
        let made = clone_for_mirror(&core, &parent, "proj", &url, Some("main"), None).unwrap();
        assert!(made.ends_with("proj (2)"), "{}", display(&made));
        assert!(made.join("a.txt").is_file());
        assert_eq!(current_branch(&made).as_deref(), Some("main"));
        let next = clone_for_mirror(&core, &parent, "proj", &url, Some("gone"), None).unwrap();
        assert!(next.ends_with("proj (3)"));
        assert_eq!(current_branch(&next).as_deref(), Some("main"));
        // A remote that wants a sign-in: E_GIT_AUTH, and nothing is left behind.
        let url = refusing_server();
        let e = clone_for_mirror(&core, &parent, "private", &url, None, None).unwrap_err();
        assert_eq!(e.code, "E_GIT_AUTH", "{}", e.message);
        assert!(!parent.join("private").exists());
        let e = clone_for_mirror(&core, &parent, "x", "ext::sh", None, None).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn https_remotes_on_443_go_through_the_proxy() {
        let flag = Some("http.proxy=http://127.0.0.1:9000".to_string());
        for url in [
            "https://github.com/o/r.git",
            "HTTPS://github.com/o/r",
            "https://user@github.com:443/o/r",
            "https://[::1]/r",
        ] {
            assert_eq!(proxy_flag(url, Some(9000)), flag, "{url}");
        }
        for url in [
            "http://host/r",
            "ssh://git@host/r",
            "git@github.com:o/r.git",
            "https://host:8443/r",
            "https://[::1]:8443/r",
            "https:///r",
        ] {
            assert_eq!(proxy_flag(url, Some(9000)), None, "{url}");
        }
        assert_eq!(proxy_flag("https://github.com/o/r", None), None);
    }

    /// R3A4: a fetch through the download proxy ends on a stalled transfer.
    #[test]
    fn a_proxied_fetch_ends_on_a_stall() {
        let flag = "http.proxy=http://127.0.0.1:9000";
        let args = proxy_args(flag);
        assert_eq!(args[..2], ["-c", flag]);
        assert!(args.contains(&"http.lowSpeedLimit=1000"));
        assert!(args.contains(&"http.lowSpeedTime=60"));
        assert_eq!(args.iter().filter(|a| **a == "-c").count(), 3);
    }

    #[test]
    fn worktrees_are_made_like_the_peers_and_removed() {
        let Some((bare, src)) = test_pushed("gitclone-wt") else {
            return;
        };
        let (core, base) = test_core("gitclone-wt-core");
        let parent = base.join("copies");
        let url = file_url(&bare);
        let copy = clone_for_mirror(&core, &parent, "proj", &url, None, None).unwrap();
        // The peer pushes branch "feat"; "solo" stays on the peer only.
        tgit(&src, &["checkout", "-q", "-b", "feat"]);
        twrite(&src, "f.txt", b"f\n");
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "feat"]);
        tgit(&src, &["push", "-q", "origin", "feat"]);
        let base_oid = tgit(&copy, &["rev-parse", "HEAD"]);
        assert!(fetch_quiet(&core, &copy, "feat", None).unwrap());
        assert!(!fetch_quiet(&core, &copy, "solo", None).unwrap());
        assert!(fetch_quiet(&core, &copy, "-x", None).is_err());
        let feat_oid = tgit(&copy, &["rev-parse", "refs/remotes/origin/feat"]);
        // On the remote: a tracking branch.
        let tracked = copy.join(".claude").join("worktrees").join("feat");
        let spec = WtSpec::Track("feat".to_string());
        worktree_add(&copy, &tracked, &spec).unwrap();
        assert_eq!(current_branch(&tracked).as_deref(), Some("feat"));
        assert!(tracked.join("f.txt").is_file());
        let up = tgit(&tracked, &["rev-parse", "--abbrev-ref", "@{u}"]);
        assert_eq!(up, "origin/feat");
        // On no remote: a new branch at the base.
        let solo = parent.join("solo");
        let spec = WtSpec::FromBase {
            branch: "solo".to_string(),
            base: base_oid.clone(),
        };
        worktree_add(&copy, &solo, &spec).unwrap();
        assert_eq!(current_branch(&solo).as_deref(), Some("solo"));
        assert_eq!(tgit(&solo, &["rev-parse", "HEAD"]), base_oid);
        // Detached, and a branch that is here already.
        let detached = parent.join("detached");
        worktree_add(&copy, &detached, &WtSpec::Detached(feat_oid)).unwrap();
        assert_eq!(current_branch(&detached), None);
        tgit(&copy, &["branch", "-q", "local", base_oid.as_str()]);
        let local = parent.join("local");
        worktree_add(&copy, &local, &WtSpec::Local("local".to_string())).unwrap();
        assert_eq!(current_branch(&local).as_deref(), Some("local"));
        // Checks before git.
        let bad = WtSpec::Local("-x".to_string());
        assert!(worktree_add(&copy, &parent.join("bad"), &bad).is_err());
        let bad = WtSpec::Detached("xyz".to_string());
        assert!(worktree_add(&copy, &parent.join("bad"), &bad).is_err());
        // A worktree with changes is kept; a clean one goes, its branch stays.
        twrite(&solo, "new.txt", b"n\n");
        assert!(worktree_remove(&copy, &solo).is_err());
        assert!(solo.join("new.txt").is_file());
        worktree_remove(&copy, &local).unwrap();
        assert!(!local.exists());
        let branches = tgit(&copy, &["branch", "--list", "local"]);
        assert!(branches.contains("local"));
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }
}
