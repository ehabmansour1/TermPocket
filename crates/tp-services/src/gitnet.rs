//! `git.fetch` / `git.pull` / `git.push` / `git.sync`: Source Control's Graph toolbar. git over
//! the network, argv only and never interactive (GIT_TERMINAL_PROMPT=0, no askpass); to an HTTPS
//! github.com remote with the token of GitHub CLI or the saved one (as `git.github.publish`), else
//! with the user's own credential helper or SSH setup. Pull only fast-forwards. A call stays under
//! the engine's 70 s for `git.*` (one deadline for all of its git runs); `git.changed` follows.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::git::{self, git_fail, git_op, run_git_env, GitOut, OnTimeout};
use crate::github::{self, redact, TokenAuth};
use crate::gitlog::{current_branch, repo_of};
use crate::params::opt_str;
use crate::svccore::{Caller, Core, Workspace};
use crate::util::display;

/// Everything one call does, the GitHub sign-in included (the `git.changed` status that follows
/// must still fit in the engine's 70 s).
const BUDGET: Duration = Duration::from_secs(55);
/// One fetch, pull or push.
const NET_TIMEOUT: Duration = Duration::from_secs(45);
/// Less than this left: the next git run does not start.
const MIN_LEFT: Duration = Duration::from_secs(3);

const DETACHED: &str = "check out a branch first (HEAD is detached)";
const NO_REMOTE: &str = "this repository has no remote: publish it first";
/// stderr phrases (lower case) of a refused sign-in: the run is tried once more without the token.
const AUTH_MARKERS: [&str; 6] = [
    "authentication failed",
    "could not read username",
    "invalid username or password",
    "repository not found",
    "permission to",
    "error: 403",
];
const DIVERGED_MARKERS: [&str; 3] = [
    "not possible to fast-forward",
    "diverging branches",
    "have diverged",
];
const REJECTED_MARKERS: [&str; 3] = ["[rejected]", "non-fast-forward", "fetch first"];
const OVERWRITE_MARKER: &str = "would be overwritten by merge";

/// The token environment for a remote URL (github.rs in the app; never a token in the tests).
pub(crate) type AuthFn<'a> = &'a dyn Fn(&str) -> Option<TokenAuth>;

/// `git.fetch {ws, root?, remote?}` → `{root, remote}`.
pub fn fetch(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    with_auth(core, p, fetch_in)
}

/// `git.pull {ws, root?}` → `{root, branch, upstream, from, to, updated}` (fast-forward only).
pub fn pull(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    with_auth(core, p, pull_in)
}

/// `git.push {ws, root?, remote?}` → `{root, branch, remote, upstream, setUpstream}`.
pub fn push(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    with_auth(core, p, push_in)
}

/// `git.sync {ws, root?, remote?}` → `{root, branch, pulled, pushed}`: pull, then push.
pub fn sync(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    with_auth(core, p, sync_in)
}

fn with_auth<F>(core: &Arc<Core>, p: &Value, op: F) -> SvcResult
where
    F: FnOnce(&Workspace, &Value, AuthFn<'_>) -> SvcResult,
{
    let w = core.workspace(p)?;
    let auth = |url: &str| github::token_auth(core, url);
    let result = op(&w, p, &auth);
    git::on_activity_now(core, &w);
    result
}

// ---- the repository's branch and remotes ---------------------------------------------------

/// A remote name git and this file accept as an argument (never an option).
fn valid_remote(name: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
    !name.is_empty() && !name.starts_with('-') && name.chars().all(allowed)
}

fn config_get(top: &Path, key: &str) -> Result<Option<String>, SvcError> {
    let out = git_op(top, &["config", "--get", key])?;
    let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.code != 0 || value.is_empty() {
        return Ok(None);
    }
    Ok(Some(value))
}

fn remotes(top: &Path) -> Result<Vec<String>, SvcError> {
    let out = git_op(top, &["remote"])?;
    if out.code != 0 {
        return Err(git_fail("remote", &out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let list = text.lines().map(str::trim).filter(|l| !l.is_empty());
    Ok(list.map(str::to_string).collect())
}

/// The checked-out branch and where it pulls from.
struct Tracking {
    branch: String,
    /// `branch.<b>.remote` and `branch.<b>.merge` (`refs/heads/x`), when both are set.
    upstream: Option<(String, String)>,
}

impl Tracking {
    /// `origin/main`.
    fn shown(&self) -> Option<String> {
        let (remote, merge) = self.upstream.as_ref()?;
        let name = merge.strip_prefix("refs/heads/").unwrap_or(merge);
        Some(format!("{remote}/{name}"))
    }
}

fn tracking(top: &Path) -> Result<Tracking, SvcError> {
    let Some(branch) = current_branch(top)? else {
        return Err(SvcError::new("E_REFUSED", DETACHED));
    };
    let remote = config_get(top, &format!("branch.{branch}.remote"))?;
    let merge = config_get(top, &format!("branch.{branch}.merge"))?;
    let upstream = match (remote, merge) {
        (Some(remote), Some(merge)) if merge.starts_with("refs/") => Some((remote, merge)),
        _ => None,
    };
    if let Some((remote, _)) = &upstream {
        if remote != "." && !valid_remote(remote) {
            let msg = format!("the remote name {remote} is not supported here: use a terminal");
            return Err(SvcError::new("E_REFUSED", msg));
        }
    }
    Ok(Tracking { branch, upstream })
}

/// `remote` when given (it must exist), else the upstream's, else origin, else the only one.
fn pick_remote(top: &Path, p: &Value, t: Option<&Tracking>) -> Result<String, SvcError> {
    let list = remotes(top)?;
    if let Some(wanted) = opt_str(p, "remote")? {
        if !valid_remote(wanted) || !list.iter().any(|r| r == wanted) {
            let msg = format!("{wanted} is not a remote of this repository");
            return Err(SvcError::new("E_BADPARAM", msg));
        }
        return Ok(wanted.to_string());
    }
    if let Some((remote, _)) = t.and_then(|t| t.upstream.as_ref()) {
        if list.iter().any(|r| r == remote) {
            return Ok(remote.clone());
        }
    }
    let usable: Vec<&String> = list.iter().filter(|r| valid_remote(r)).collect();
    if let Some(origin) = usable.iter().find(|r| r.as_str() == "origin") {
        return Ok((*origin).clone());
    }
    match usable.as_slice() {
        [only] => Ok((*only).clone()),
        [] => Err(SvcError::new("E_NOREMOTE", NO_REMOTE)),
        _ => Err(SvcError::new(
            "E_NOREMOTE",
            "this repository has several remotes and none is origin: pass remote",
        )),
    }
}

fn head(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git_op(top, &["rev-parse", "-q", "--verify", "HEAD"])?;
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ok = out.code == 0 && !sha.is_empty();
    Ok(ok.then_some(sha))
}

// ---- running git over the network ----------------------------------------------------------

/// The git runs of one call: one deadline, the token looked up once per remote URL.
struct Net<'a> {
    top: &'a Path,
    deadline: Instant,
    auth: AuthFn<'a>,
    tokens: RefCell<Vec<(String, Option<TokenAuth>)>>,
    /// The port of the download proxy (Upload/Get's quiet fetch, C4.1): an https remote is
    /// fetched through it.
    proxy: Option<u16>,
}

impl<'a> Net<'a> {
    fn new(top: &'a Path, auth: AuthFn<'a>) -> Net<'a> {
        Net {
            top,
            deadline: Instant::now() + BUDGET,
            auth,
            tokens: RefCell::new(Vec::new()),
            proxy: None,
        }
    }

    /// `http.proxy=…` for `remote` when the runs are capped and it is an https remote.
    fn proxy_flag(&self, remote: &str) -> Result<Option<String>, SvcError> {
        if self.proxy.is_none() || remote == "." {
            return Ok(None);
        }
        let Some(url) = config_get(self.top, &format!("remote.{remote}.url"))? else {
            return Ok(None);
        };
        Ok(crate::gitclone::proxy_flag(&url, self.proxy))
    }

    /// The time the next git run may take. A run through the download proxy is a background
    /// fetch at the proxy's pace: it gets a clone's time, not what is left of the call's.
    fn left(&self, sub: &str, capped: bool) -> Result<Duration, SvcError> {
        if capped {
            return Ok(crate::gitclone::CLONE_TIMEOUT);
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left < MIN_LEFT {
            let msg = format!("there was no time left for git {sub}: try again");
            return Err(SvcError::timeout(msg));
        }
        Ok(left.min(NET_TIMEOUT))
    }

    fn token_for(&self, remote: &str) -> Result<Option<TokenAuth>, SvcError> {
        if remote == "." {
            return Ok(None);
        }
        let Some(url) = config_get(self.top, &format!("remote.{remote}.url"))? else {
            return Ok(None);
        };
        if let Some((_, found)) = self.tokens.borrow().iter().find(|(u, _)| *u == url) {
            return Ok(found.clone());
        }
        let found = (self.auth)(&url);
        self.tokens.borrow_mut().push((url, found.clone()));
        Ok(found)
    }

    /// git `args` against `remote`: with the GitHub token when there is one (and once more
    /// without it when the sign-in is refused), else as the user's setup has it.
    fn run(&self, remote: &str, sub: &str, args: &[&str]) -> Result<GitOut, SvcError> {
        let flag = self.proxy_flag(remote)?;
        let capped = flag.is_some();
        let mut all: Vec<&str> = Vec::new();
        if let Some(flag) = flag.as_deref() {
            all.extend(crate::gitclone::proxy_args(flag));
        }
        all.extend_from_slice(args);
        let args = all.as_slice();
        if let Some(token) = self.token_for(remote)? {
            let env: Vec<(&str, &OsStr)> = token
                .env
                .iter()
                .map(|(k, v)| (*k, OsStr::new(v.as_str())))
                .collect();
            let secrets: Vec<&str> = token.secrets.iter().map(String::as_str).collect();
            let timeout = self.left(sub, capped)?;
            match run_git_env(self.top, args, None, timeout, OnTimeout::Kill, &env) {
                Ok(mut out) => {
                    out.stderr = redact(&out.stderr, &secrets);
                    if out.code == 0 || !auth_refused(&out.stderr) {
                        return Ok(out);
                    }
                }
                Err(e) => {
                    let message = redact(&e.message, &secrets);
                    return Err(SvcError { message, ..e });
                }
            }
        }
        let timeout = self.left(sub, capped)?;
        run_git_env(self.top, args, None, timeout, OnTimeout::Kill, &[])
    }
}

fn has_marker(stderr: &str, markers: &[&str]) -> bool {
    let lower = stderr.to_lowercase();
    markers.iter().any(|m| lower.contains(m))
}

fn auth_refused(stderr: &str) -> bool {
    has_marker(stderr, &AUTH_MARKERS)
}

// ---- the operations ------------------------------------------------------------------------

pub(crate) fn fetch_in(w: &Workspace, p: &Value, auth: AuthFn<'_>) -> SvcResult {
    fetch_capped(w, p, auth, None)
}

/// [`fetch_in`] through the download proxy at port `proxy` for an https remote (C4.1).
pub(crate) fn fetch_capped(
    w: &Workspace,
    p: &Value,
    auth: AuthFn<'_>,
    proxy: Option<u16>,
) -> SvcResult {
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let t = tracking(top).ok();
    let remote = pick_remote(top, p, t.as_ref())?;
    let mut net = Net::new(top, auth);
    net.proxy = proxy;
    let out = net.run(&remote, "fetch", &["fetch", "--prune", remote.as_str()])?;
    if out.code != 0 {
        return Err(git_fail("fetch", &out));
    }
    Ok(json!({"root": display(top), "remote": remote}))
}

pub(crate) fn pull_in(w: &Workspace, p: &Value, auth: AuthFn<'_>) -> SvcResult {
    pull_capped(w, p, auth, None)
}

/// [`pull_in`] through the download proxy at port `proxy` for an https remote (C4.1).
pub(crate) fn pull_capped(
    w: &Workspace,
    p: &Value,
    auth: AuthFn<'_>,
    proxy: Option<u16>,
) -> SvcResult {
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let t = tracking(top)?;
    let mut net = Net::new(top, auth);
    net.proxy = proxy;
    pull_with(&net, &t)
}

fn no_upstream(branch: &str) -> SvcError {
    let msg = format!("the branch {branch} has no upstream branch: push it first");
    SvcError::new("E_NOUPSTREAM", msg)
}

fn pull_with(net: &Net<'_>, t: &Tracking) -> SvcResult {
    let top = net.top;
    let Some((remote, _)) = &t.upstream else {
        return Err(no_upstream(&t.branch));
    };
    let from = head(top)?;
    let args = ["pull", "--no-rebase", "--ff-only", "--no-edit"];
    let out = net.run(remote, "pull", &args)?;
    if out.code != 0 {
        return Err(pull_failed(top, t, &out));
    }
    let to = head(top)?;
    Ok(json!({
        "root": display(top), "branch": t.branch, "upstream": t.shown(), "from": from, "to": to,
        "updated": from != to,
    }))
}

/// A pull that could not fast-forward says so (E_DIVERGED, with the counts); local changes in
/// the way are E_DIRTY; anything else is git's text.
fn pull_failed(top: &Path, t: &Tracking, out: &GitOut) -> SvcError {
    if has_marker(&out.stderr, &DIVERGED_MARKERS) {
        let (ahead, behind) = ahead_behind(top).unwrap_or((0, 0));
        let upstream = t.shown().unwrap_or_else(|| "its upstream".to_string());
        let msg = format!(
            "{} and {upstream} have diverged ({ahead} local and {behind} remote commits): \
             Pull only fast-forwards, so merge or rebase in a terminal",
            t.branch
        );
        let data = json!({"ahead": ahead, "behind": behind});
        return SvcError::new("E_DIVERGED", msg).with_data(data);
    }
    if out.stderr.contains(OVERWRITE_MARKER) {
        let msg = "the pull would overwrite local changes: commit or stash them first";
        return SvcError::new("E_DIRTY", msg);
    }
    git_fail("pull", out)
}

/// Commits only here, and only on the upstream.
fn ahead_behind(top: &Path) -> Option<(u64, u64)> {
    let args = ["rev-list", "--left-right", "--count", "HEAD...@{upstream}"];
    let out = git_op(top, &args).ok()?;
    if out.code != 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut parts = text.split_whitespace();
    let ahead = parts.next()?.parse().ok()?;
    let behind = parts.next()?.parse().ok()?;
    Some((ahead, behind))
}

pub(crate) fn push_in(w: &Workspace, p: &Value, auth: AuthFn<'_>) -> SvcResult {
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let t = tracking(top)?;
    if head(top)?.is_none() {
        let msg = "commit something before pushing";
        return Err(SvcError::new("E_NOCHANGES", msg));
    }
    let net = Net::new(top, auth);
    push_with(&net, p, &t)
}

/// To the upstream; a branch without one goes to `remote` (or origin) under its own name and
/// gets it as its upstream (`push -u`).
fn push_with(net: &Net<'_>, p: &Value, t: &Tracking) -> SvcResult {
    let top = net.top;
    let local = format!("refs/heads/{}", t.branch);
    let (remote, dest, set_upstream) = match &t.upstream {
        Some((remote, merge)) => (remote.clone(), merge.clone(), false),
        None => (pick_remote(top, p, Some(t))?, local.clone(), true),
    };
    let refspec = format!("{local}:{dest}");
    let mut args = vec!["push"];
    if set_upstream {
        args.push("-u");
    }
    args.extend([remote.as_str(), refspec.as_str()]);
    let out = net.run(&remote, "push", &args)?;
    if out.code != 0 {
        return Err(push_failed(&out));
    }
    let name = dest.strip_prefix("refs/heads/").unwrap_or(&dest);
    Ok(json!({
        "root": display(top), "branch": t.branch, "remote": remote,
        "upstream": format!("{remote}/{name}"), "setUpstream": set_upstream,
    }))
}

fn push_failed(out: &GitOut) -> SvcError {
    if has_marker(&out.stderr, &REJECTED_MARKERS) {
        let msg = "the remote has commits that are not here: pull (or sync) first";
        return SvcError::new("E_REJECTED", msg);
    }
    git_fail("push", out)
}

pub(crate) fn sync_in(w: &Workspace, p: &Value, auth: AuthFn<'_>) -> SvcResult {
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let t = tracking(top)?;
    if head(top)?.is_none() {
        let msg = "commit something before syncing";
        return Err(SvcError::new("E_NOCHANGES", msg));
    }
    let net = Net::new(top, auth);
    // Without an upstream there is nothing to pull: the push publishes the branch.
    let pulled = match t.upstream {
        Some(_) => pull_with(&net, &t)?,
        None => Value::Null,
    };
    let pushed = match push_with(&net, p, &t) {
        Ok(pushed) => pushed,
        Err(e) if pulled.is_null() => return Err(e),
        Err(e) => {
            let message = format!("the pull worked, but the push failed: {}", e.message);
            return Err(SvcError { message, ..e });
        }
    };
    Ok(json!({"root": display(top), "branch": t.branch, "pulled": pulled, "pushed": pushed}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_workspace;
    use crate::git::test_git_env;
    use std::path::PathBuf;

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

    fn commit(dir: &Path, file: &str, subject: &str) -> String {
        std::fs::write(dir.join(file), format!("{subject}\n")).unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", subject]);
        git(dir, &["rev-parse", "HEAD"])
    }

    fn no_token(_url: &str) -> Option<TokenAuth> {
        None
    }

    fn code(r: SvcResult) -> &'static str {
        match r {
            Ok(v) => panic!("expected an error, got {v}"),
            Err(e) => e.code,
        }
    }

    #[test]
    fn names_and_markers() {
        assert!(valid_remote("origin"));
        assert!(valid_remote("my-fork.2/x"));
        assert!(!valid_remote("-x"));
        assert!(!valid_remote(""));
        assert!(!valid_remote("a b"));
        let refused = "fatal: Authentication failed for 'https://github.com/a/b.git/'";
        assert!(auth_refused(refused));
        let offline = "fatal: unable to access: Could not resolve host";
        assert!(!auth_refused(offline));
        let text = "hint: Diverging branches can't be fast-forwarded\nfatal: Not possible to \
                    fast-forward, aborting.";
        assert!(has_marker(text, &DIVERGED_MARKERS));
        let text = " ! [rejected]        main -> main (fetch first)";
        assert!(has_marker(text, &REJECTED_MARKERS));
        let t = Tracking {
            branch: "dev".to_string(),
            upstream: Some(("origin".to_string(), "refs/heads/main".to_string())),
        };
        assert_eq!(t.shown().as_deref(), Some("origin/main"));
    }

    /// A bare remote and two clones of it, `a` (the first commit) and `b`.
    fn remote_and_clones(name: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
        if !test_git_env() {
            return None;
        }
        let base = temp_root(name);
        let bare = base.join("remote.git");
        let a = base.join("a");
        let b = base.join("b");
        std::fs::create_dir_all(&bare).unwrap();
        std::fs::create_dir_all(&a).unwrap();
        git(&bare, &["init", "-q", "--bare"]);
        git(&a, &["init", "-q"]);
        commit(&a, "a.txt", "first");
        let url = display(&bare);
        git(&a, &["remote", "add", "origin", url.as_str()]);
        Some((base, a, b))
    }

    #[test]
    fn push_fetch_pull_and_sync_with_a_local_remote() {
        let Some((base, a, b)) = remote_and_clones("gitnet") else {
            return;
        };
        let wa = test_workspace(vec![a.clone()]);
        let auth: AuthFn<'_> = &no_token;

        // No upstream yet: pull refuses, push publishes the branch and sets it.
        assert_eq!(code(pull_in(&wa, &json!({}), auth)), "E_NOUPSTREAM");
        let r = push_in(&wa, &json!({}), auth).unwrap();
        assert_eq!(r["setUpstream"], true);
        assert_eq!(r["remote"], "origin");
        assert_eq!(r["upstream"], "origin/main");
        let up = git(&a, &["rev-parse", "--abbrev-ref", "@{upstream}"]);
        assert_eq!(up, "origin/main");

        let url = display(&base.join("remote.git"));
        let target = display(&b);
        git(&base, &["clone", "-q", url.as_str(), target.as_str()]);
        let wb = test_workspace(vec![b.clone()]);

        // a moves on; b fetches (its log then shows origin/main ahead) and pulls.
        let second = commit(&a, "a.txt", "second");
        let r = push_in(&wa, &json!({}), auth).unwrap();
        assert_eq!(r["setUpstream"], false);
        let r = fetch_in(&wb, &json!({}), auth).unwrap();
        assert_eq!(r["remote"], "origin");
        assert_eq!(git(&b, &["rev-parse", "origin/main"]), second);
        let log = crate::gitlog::log_in(&wb, &json!({})).unwrap();
        assert_eq!(log["upstream"], "origin/main");
        assert_eq!(log["commits"][0]["hash"], second);
        let r = pull_in(&wb, &json!({}), auth).unwrap();
        assert_eq!(r["updated"], true);
        assert_eq!(r["to"], second);
        assert_eq!(r["upstream"], "origin/main");
        let r = pull_in(&wb, &json!({}), auth).unwrap();
        assert_eq!(r["updated"], false);

        // Both commit: b's pull cannot fast-forward, its push is rejected.
        commit(&a, "a.txt", "third");
        push_in(&wa, &json!({}), auth).unwrap();
        commit(&b, "b.txt", "mine");
        let e = pull_in(&wb, &json!({}), auth).unwrap_err();
        assert_eq!(e.code, "E_DIVERGED", "{}", e.message);
        let counted = e.message.contains("1 local and 1 remote");
        assert!(counted, "{}", e.message);
        assert_eq!(code(push_in(&wb, &json!({}), auth)), "E_REJECTED");

        // b drops its commit and makes another one: sync pulls nothing new, then pushes it.
        git(&b, &["reset", "-q", "--hard", "origin/main"]);
        let fourth = commit(&b, "b.txt", "fourth");
        let r = sync_in(&wb, &json!({}), auth).unwrap();
        assert_eq!(r["pulled"]["updated"], false);
        assert_eq!(r["pushed"]["upstream"], "origin/main");
        // a syncs: the pull brings fourth, the push has nothing to send.
        let r = sync_in(&wa, &json!({}), auth).unwrap();
        assert_eq!(r["pulled"]["to"], fourth);
        assert_eq!(git(&a, &["rev-parse", "HEAD"]), fourth);

        // A remote that does not exist; a detached HEAD.
        let p = json!({"remote": "nope"});
        assert_eq!(code(fetch_in(&wa, &p, auth)), "E_BADPARAM");
        git(&a, &["checkout", "-q", "--detach"]);
        assert_eq!(code(push_in(&wa, &json!({}), auth)), "E_REFUSED");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_remote() {
        let Some((base, a, _)) = remote_and_clones("gitnet-none") else {
            return;
        };
        git(&a, &["remote", "remove", "origin"]);
        let wa = test_workspace(vec![a.clone()]);
        let auth: AuthFn<'_> = &no_token;
        assert_eq!(code(fetch_in(&wa, &json!({}), auth)), "E_NOREMOTE");
        assert_eq!(code(push_in(&wa, &json!({}), auth)), "E_NOREMOTE");
        assert_eq!(code(sync_in(&wa, &json!({}), auth)), "E_NOREMOTE");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_token_is_used_and_kept_out_of_errors() {
        let Some((base, a, _)) = remote_and_clones("gitnet-token") else {
            return;
        };
        let secret = "test_secret_00000000000000000";
        // The "token" sends git to a folder that is not there, whose name git then prints.
        let missing = display(&base.join(format!("missing-{secret}")));
        let key = format!("url.{missing}.insteadOf");
        let real = display(&base.join("remote.git"));
        let calls = RefCell::new(0);
        let fake = |_url: &str| -> Option<TokenAuth> {
            *calls.borrow_mut() += 1;
            let env = vec![
                ("GIT_CONFIG_COUNT", "1".to_string()),
                ("GIT_CONFIG_KEY_0", key.clone()),
                ("GIT_CONFIG_VALUE_0", real.clone()),
            ];
            let secrets = vec![secret.to_string()];
            Some(TokenAuth { env, secrets })
        };
        let top = a.as_path();
        let net = Net::new(top, &fake);
        let out = net.run("origin", "fetch", &["fetch", "origin"]).unwrap();
        assert_ne!(out.code, 0);
        assert!(!out.stderr.contains(secret), "{}", out.stderr);
        net.run("origin", "fetch", &["fetch", "origin"]).unwrap();
        assert_eq!(*calls.borrow(), 1, "one lookup per remote URL");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// B8: Upload/Get's quiet fetch goes through the download proxy for an https remote (C4.1):
    /// here a port nothing listens on, which git then names. Other runs are not capped.
    #[test]
    fn capped_runs_go_through_the_download_proxy() {
        let Some((base, a, _)) = remote_and_clones("gitnet-proxy") else {
            return;
        };
        let auth: AuthFn<'_> = &no_token;
        let mut net = Net::new(a.as_path(), auth);
        assert_eq!(net.proxy_flag("origin").unwrap(), None, "not capped");
        net.proxy = Some(9);
        assert_eq!(net.proxy_flag("origin").unwrap(), None, "a local remote");
        let url = "https://example.invalid/r.git";
        git(&a, &["remote", "set-url", "origin", url]);
        let flag = net.proxy_flag("origin").unwrap();
        assert_eq!(flag.as_deref(), Some("http.proxy=http://127.0.0.1:9"));
        // R2A2: at the proxy's pace a fetch takes longer than a call may.
        assert!(net.left("fetch", false).unwrap() <= NET_TIMEOUT);
        let long = net.left("fetch", true).unwrap();
        assert_eq!(long, crate::gitclone::CLONE_TIMEOUT);
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let wa = test_workspace(vec![a.clone()]);
        let res = fetch_capped(&wa, &json!({}), auth, Some(port));
        let e = res.err().unwrap();
        assert!(e.message.contains("127.0.0.1"), "{}", e.message);
        let _ = std::fs::remove_dir_all(&base);
    }
}
