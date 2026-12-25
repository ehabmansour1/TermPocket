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

/// A clone may take this long (large repositories over a slow line).
const CLONE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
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

/// Test hook: `file://` addresses (a local bare repository) are allowed.
#[derive(Debug, Default, Clone, Copy)]
struct Opts {
    allow_file: bool,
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
/// it, with the saved GitHub token (once more without it when it is refused). Returns the new
/// folder; `E_GIT_AUTH` when git could not sign in.
pub(crate) fn clone_for_mirror(
    core: &Core,
    parent: &Path,
    name: &str,
    url: &str,
    branch: Option<&str>,
) -> Result<PathBuf, SvcError> {
    let opts = Opts {
        allow_file: cfg!(test),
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
    let file_rule = if opts.allow_file {
        "protocol.file.allow=always"
    } else {
        "protocol.file.allow=never"
    };
    let target_s = display(target);
    let mut args: Vec<&str> = vec!["-c", "protocol.ext.allow=never", "-c", file_rule];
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
    use crate::syncgit::{test_pushed, tgit};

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
        let allow = Opts { allow_file: true };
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
        let made = clone_for_mirror(&core, &parent, "proj", &url, Some("main")).unwrap();
        assert!(made.ends_with("proj (2)"), "{}", display(&made));
        assert!(made.join("a.txt").is_file());
        assert_eq!(current_branch(&made).as_deref(), Some("main"));
        let next = clone_for_mirror(&core, &parent, "proj", &url, Some("gone")).unwrap();
        assert!(next.ends_with("proj (3)"));
        assert_eq!(current_branch(&next).as_deref(), Some("main"));
        // A remote that wants a sign-in: E_GIT_AUTH, and nothing is left behind.
        let url = refusing_server();
        let e = clone_for_mirror(&core, &parent, "private", &url, None).unwrap_err();
        assert_eq!(e.code, "E_GIT_AUTH", "{}", e.message);
        assert!(!parent.join("private").exists());
        let e = clone_for_mirror(&core, &parent, "x", "ext::sh", None).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }
}
