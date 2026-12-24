//! `git.github.*`: who is signed in to GitHub on this PC (GitHub CLI first, else a token the host
//! keeps in the OS keychain), creating a repository (POST /user/repos) and pushing to it.
//!
//! gh and curl run by absolute path with argv (no shell). The token reaches curl on its stdin
//! (a config, `-K -`) and git in its environment for one push; never a command line, a file, a
//! log, a result or an error text. The unit tests never run gh or curl.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::git::{self, git_fail, git_op, run_git_env, OnTimeout, ToolOut};
use crate::gitnew::{clean_description, valid_repo_name};
use crate::params::{opt_bool, opt_str};
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{display, lock, str_of};

/// The keychain name of the token (the host keeps it as `github:token`).
const SECRET_NAME: &str = "github";
const GH_TIMEOUT: Duration = Duration::from_secs(10);
/// `gh auth token` only reads gh's own store: a short limit keeps a publish under the engine's
/// 70 s.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(5);
const CREATE_TIMEOUT: Duration = Duration::from_secs(20);
const PUSH_TIMEOUT: Duration = Duration::from_secs(35);
/// curl's own limit (`max-time`) for GET /user and POST /user/repos; the process gets 5 s more.
const LOGIN_SECS: u64 = 10;
const CREATE_SECS: u64 = 20;
const CURL_SLACK: Duration = Duration::from_secs(5);
const TOOL_PATH_TTL: Duration = Duration::from_secs(60);
const READY_TTL: Duration = Duration::from_secs(60);
const OTHER_TTL: Duration = Duration::from_secs(10);
/// Characters of GitHub's (or a tool's) message kept in an error text.
const MAX_MESSAGE: usize = 300;
/// Git 2.31 reads GIT_CONFIG_COUNT (the push's settings, never written to a file).
const MIN_GIT: (u32, u32) = (2, 31);
/// curl's exit codes for "no network": cannot resolve, cannot connect, timed out.
const CURL_OFFLINE: [i32; 3] = [6, 7, 28];

const GITHUB: &str = "https://github.com/";
const USER_URL: &str = "https://api.github.com/user";
const REPOS_URL: &str = "https://api.github.com/user/repos";
/// GET /repos/{owner}/{repo} (an existing origin's visibility).
const REPO_URL: &str = "https://api.github.com/repos/";
/// The push's Authorization header is sent to github.com only.
const EXTRA_HEADER: &str = "http.https://github.com/.extraheader";

const NONE_TEXT: &str = "GitHub is not set up on this PC: install GitHub CLI and run gh auth \
                         login, or add a GitHub token";
const GH_AUTH_TEXT: &str =
    "GitHub CLI's sign-in is no longer valid: run gh auth login in a terminal";
const TOKEN_AUTH_TEXT: &str =
    "GitHub refused the saved token (wrong, expired or revoked): add a new token";
const SCOPE_TEXT: &str = "the GitHub sign-in cannot create repositories: a classic token needs \
                          the repo scope, a fine-grained token Administration and Contents: \
                          Read and write";
const OFFLINE_TEXT: &str = "GitHub cannot be reached from this PC: check its internet connection";
const NOSTORE_TEXT: &str = "this PC cannot save a GitHub token (no keychain): use GitHub CLI \
                            (gh auth login) instead";
const SIGNIN_TEXT: &str = "GitHub CLI is not signed in on this PC: run gh auth login in a \
                           terminal of the PC, or add a GitHub token";
/// E_GH_EXISTS before [`exists_with`] names the account and the name.
const EXISTS_TEXT: &str = "a repository with this name already exists on the GitHub account";
const RATE_TEXT: &str = "GitHub's rate limit was reached: try again in a few minutes";
const NO_CURL_TEXT: &str =
    "curl is needed to use a GitHub token on this PC: install curl, or use GitHub CLI";
const DETACHED: &str = "check out a branch before publishing (HEAD is detached)";
const NO_COMMIT: &str = "commit something before publishing: GitHub needs at least one commit";
const FOREIGN_ORIGIN: &str = "this repository already has a remote named origin";
const FOREIGN_HINT: &str = "remove or rename it, or push from a terminal";
const PUBLIC_ORIGIN: &str =
    "publish it as public to push this branch there, or push from a terminal";

/// gh's stderr phrases for "no network" (compared in lower case).
const NET_MARKERS: [&str; 6] = [
    "dial tcp",
    "no such host",
    "connection refused",
    "i/o timeout",
    "tls handshake",
    "could not resolve",
];

/// gh without prompts, colors, pagers, spinners or update checks.
const GH_ENV: [(&str, &str); 6] = [
    ("GH_PROMPT_DISABLED", "1"),
    ("GH_NO_UPDATE_NOTIFIER", "1"),
    ("NO_COLOR", "1"),
    ("CLICOLOR", "0"),
    ("GH_PAGER", ""),
    ("GH_SPINNER_DISABLED", "1"),
];

type PathCache = Mutex<Option<(Instant, Option<PathBuf>)>>;

static GH_PATH: PathCache = Mutex::new(None);

// ---- the token and the state ---------------------------------------------------------------

/// A GitHub token. `Debug` hides it; it has no Display and no Serialize.
#[derive(Clone)]
pub(crate) struct Secret(String);

impl Secret {
    /// A trimmed token of 20..=255 `[A-Za-z0-9_]` (so it can never break a header or a config
    /// line), else E_BADPARAM.
    pub(crate) fn new(raw: &str) -> Result<Secret, SvcError> {
        let token = raw.trim();
        let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        if !(20..=255).contains(&token.len()) || !token.bytes().all(allowed) {
            return Err(SvcError::bad_param("token"));
        }
        Ok(Secret(token.to_string()))
    }

    fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// The GitHub side of the services: the host's keychain, the token read from it, the last
/// status.
#[derive(Default)]
pub(crate) struct GhState {
    store: Mutex<Option<Arc<dyn crate::SecretStore>>>,
    /// `None`: not read yet; `Some(None)`: there is no token.
    token: Mutex<Option<Option<Secret>>>,
    status: Mutex<Option<Cached>>,
}

struct Cached {
    at: Instant,
    ttl: Duration,
    value: Value,
}

/// The host's keychain (lib.rs `set_secret_store`); what was read from another one is dropped.
pub(crate) fn set_store(core: &Core, store: Arc<dyn crate::SecretStore>) {
    *lock(&core.github.store) = Some(store);
    *lock(&core.github.token) = None;
    forget_status(core);
}

fn the_store(core: &Core) -> Option<Arc<dyn crate::SecretStore>> {
    lock(&core.github.store).clone()
}

/// The saved token: read from the keychain on first use (never with a lock held), then kept.
fn stored_token(core: &Core) -> Result<Option<Secret>, SvcError> {
    let known = lock(&core.github.token).clone();
    if let Some(token) = known {
        return Ok(token);
    }
    let Some(store) = the_store(core) else {
        return Ok(None);
    };
    let loaded = store.load(SECRET_NAME).map_err(keychain_error)?;
    // A damaged value reads as none: a new token replaces it.
    let token = loaded.and_then(|raw| Secret::new(&raw).ok());
    *lock(&core.github.token) = Some(token.clone());
    Ok(token)
}

fn keychain_error(why: String) -> SvcError {
    let msg = format!("the GitHub token could not be read from the keychain: {why}");
    SvcError::new("E_GH", msg)
}

// ---- errors and texts ----------------------------------------------------------------------

fn none_error() -> SvcError {
    SvcError::new("E_GH_NONE", NONE_TEXT)
}

fn offline_error() -> SvcError {
    SvcError::new("E_GH_OFFLINE", OFFLINE_TEXT)
}

fn no_curl() -> SvcError {
    SvcError::new("E_GH_NONE", NO_CURL_TEXT)
}

fn gh_error(message: String) -> SvcError {
    SvcError::new("E_GH", message)
}

fn auth_error(via: Via) -> SvcError {
    let text = match via {
        Via::Gh => GH_AUTH_TEXT,
        Via::Token => TOKEN_AUTH_TEXT,
    };
    SvcError::new("E_GH_AUTH", text)
}

fn no_backend(offline: bool) -> SvcError {
    if offline {
        offline_error()
    } else {
        none_error()
    }
}

/// E_GH_EXISTS naming the account and the name; `data: {login, name}`.
fn exists_error(login: &str, name: &str) -> SvcError {
    let msg = format!("a repository named {name} already exists on the GitHub account {login}");
    let e = SvcError::new("E_GH_EXISTS", msg);
    e.with_data(json!({"login": login, "name": name}))
}

/// At most 300 characters of the first line that is not blank.
fn short_text(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty());
    let line = line.unwrap_or_default();
    line.chars().take(MAX_MESSAGE).collect()
}

/// The text with every secret replaced by `***` (error texts may hold a tool's output).
pub(crate) fn redact(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_string();
    for &secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "***");
        }
    }
    out
}

// ---- GitHub's answers ----------------------------------------------------------------------

/// GitHub's message of an error body, then the messages of its `errors`.
fn body_message(body: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(message) = body.get("message").and_then(Value::as_str) {
        parts.push(message);
    }
    let errors = body.get("errors").and_then(Value::as_array);
    for item in errors.into_iter().flatten() {
        if let Some(message) = item.get("message").and_then(Value::as_str) {
            parts.push(message);
        }
    }
    parts.join(": ")
}

/// The error of an answer that is not 2xx.
fn map_http(status: u16, body: &Value, via: Via) -> SvcError {
    let message = body_message(body);
    let lower = message.to_lowercase();
    match status {
        401 => auth_error(via),
        403 if lower.contains("rate limit") => SvcError::new("E_GH", RATE_TEXT),
        403 => SvcError::new("E_GH_AUTH", SCOPE_TEXT),
        429 => SvcError::new("E_GH", RATE_TEXT),
        422 if lower.contains("already exists") => SvcError::new("E_GH_EXISTS", EXISTS_TEXT),
        _ => gh_error(refused_text(status, &short_text(&message))),
    }
}

fn refused_text(status: u16, short: &str) -> String {
    if short.is_empty() {
        return format!("GitHub refused the request (HTTP {status})");
    }
    format!("GitHub refused the request (HTTP {status}): {short}")
}

/// The `login` of GET /user.
fn login_of(body: &Value) -> Result<String, SvcError> {
    let login = str_of(body, "login");
    if login.len() > 39 || !valid_owner(login) {
        let msg = "GitHub's answer did not name the signed-in account".to_string();
        return Err(gh_error(msg));
    }
    Ok(login.to_string())
}

/// The repository of a POST /user/repos answer; its clone URL must be a plain github.com one.
fn parse_created(body: &Value) -> Result<Created, SvcError> {
    let full_name = str_of(body, "full_name");
    let html_url = str_of(body, "html_url");
    let clone_url = str_of(body, "clone_url");
    let html_ok = html_url.starts_with(GITHUB);
    if full_name.is_empty() || !html_ok || !valid_clone_url(clone_url) {
        let msg = "GitHub's answer did not name the new repository".to_string();
        return Err(gh_error(msg));
    }
    Ok(Created {
        full_name: full_name.to_string(),
        html_url: html_url.to_string(),
        clone_url: clone_url.to_string(),
    })
}

/// `^https://github\.com/[A-Za-z0-9-]+/[A-Za-z0-9._-]+\.git$`.
fn valid_clone_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(GITHUB) else {
        return false;
    };
    let Some(path) = rest.strip_suffix(".git") else {
        return false;
    };
    let Some((owner, repo)) = path.split_once('/') else {
        return false;
    };
    valid_owner(owner) && valid_repo_part(repo)
}

/// `owner/repo` with the characters of [`valid_clone_url`] (safe in a URL path and a curl config).
fn valid_full_name(full_name: &str) -> bool {
    match full_name.split_once('/') {
        Some((owner, repo)) => valid_owner(owner) && valid_repo_part(repo),
        None => false,
    }
}

/// `private` of a GET /repos/{owner}/{repo} answer.
fn private_of(body: &Value, full_name: &str) -> Result<bool, SvcError> {
    match body.get("private").and_then(Value::as_bool) {
        Some(private) => Ok(private),
        None => {
            let msg = format!("GitHub's answer did not say whether {full_name} is private");
            Err(gh_error(msg))
        }
    }
}

fn valid_owner(owner: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    !owner.is_empty() && owner.bytes().all(allowed)
}

fn valid_repo_part(repo: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    !repo.is_empty() && repo.bytes().all(allowed)
}

/// A remote URL on GitHub: its owner and repository, and whether it is SSH.
#[derive(Debug, PartialEq, Eq)]
struct Remote {
    owner: String,
    repo: String,
    ssh: bool,
}

fn github_remote(url: &str) -> Option<Remote> {
    let url = url.trim();
    let (rest, ssh) = if let Some(rest) = url.strip_prefix(GITHUB) {
        (rest, false)
    } else if let Some(rest) = url.strip_prefix("git@github.com:") {
        (rest, true)
    } else {
        (url.strip_prefix("ssh://git@github.com/")?, true)
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, repo) = rest.split_once('/')?;
    if !valid_owner(owner) || !valid_repo_part(repo) {
        return None;
    }
    Some(Remote {
        owner: owner.to_string(),
        repo: repo.to_string(),
        ssh,
    })
}

/// A URL as a message shows it: any `user:password@` taken out.
fn shown_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let host_end = rest.find('/').unwrap_or(rest.len());
    let host = rest.get(..host_end).unwrap_or(rest);
    let Some(at) = host.rfind('@') else {
        return url.to_string();
    };
    let after = rest.get(at + 1..).unwrap_or_default();
    format!("{scheme}://{after}")
}

// ---- backends ------------------------------------------------------------------------------

/// How this PC reaches GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Via {
    Gh,
    Token,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Via::Gh => "gh",
            Via::Token => "token",
        }
    }
}

/// POST /user/repos.
pub(crate) struct CreateReq {
    name: String,
    private: bool,
    description: String,
}

/// The repository GitHub made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Created {
    full_name: String,
    html_url: String,
    clone_url: String,
}

/// Where GitHub calls go: GitHub CLI, or a token with curl (a fake in the tests).
pub(crate) trait GhBackend {
    fn via(&self) -> Via;
    /// GET /user: the login.
    fn login(&self) -> Result<String, SvcError>;
    /// POST /user/repos.
    fn create(&self, req: &CreateReq) -> Result<Created, SvcError>;
    /// GET /repos/{owner}/{repo}: whether it is private.
    fn is_private(&self, full_name: &str) -> Result<bool, SvcError>;
    /// The token git pushes with.
    fn push_token(&self) -> Result<Secret, SvcError>;
}

/// Runs gh or curl. Never in the unit tests: they must not reach GitHub.
fn exec(
    exe: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    env: &[(&str, &OsStr)],
    remove_env: &[&str],
) -> Result<ToolOut, SvcError> {
    if cfg!(test) {
        return Err(SvcError::new(
            "E_GH_NONE",
            "the unit tests never run gh or curl",
        ));
    }
    git::run_tool(exe, args, stdin, timeout, env, remove_env)
}

/// GitHub CLI (an absolute path; on Windows only gh.exe), cached for 60 s. None in the tests.
fn gh_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    let mut cache = lock(&GH_PATH);
    if let Some((at, found)) = cache.as_ref() {
        if at.elapsed() < TOOL_PATH_TTL {
            return found.clone();
        }
    }
    let found = find_gh();
    *cache = Some((Instant::now(), found.clone()));
    found
}

#[cfg(windows)]
fn find_gh() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in git::path_dirs() {
        candidates.push(dir.join("gh.exe"));
    }
    if let Some(dir) = std::env::var_os("ProgramFiles") {
        candidates.push(Path::new(&dir).join(r"GitHub CLI\gh.exe"));
    }
    if let Some(dir) = std::env::var_os("LOCALAPPDATA") {
        let dir = Path::new(&dir);
        candidates.push(dir.join(r"Programs\GitHub CLI\gh.exe"));
        // winget's per-user links: installed after this app started, so not on its PATH yet.
        candidates.push(dir.join(r"Microsoft\WinGet\Links\gh.exe"));
    }
    if let Some(dir) = std::env::var_os("USERPROFILE") {
        candidates.push(Path::new(&dir).join(r"scoop\shims\gh.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// A Mac app started from the Dock or Finder gets PATH=/usr/bin:/bin:/usr/sbin:/sbin: Homebrew's
/// and MacPorts' folders are looked at by name.
#[cfg(target_os = "macos")]
fn find_gh() -> Option<PathBuf> {
    let mut candidates = vec![
        PathBuf::from("/opt/homebrew/bin/gh"),
        PathBuf::from("/usr/local/bin/gh"),
        PathBuf::from("/opt/local/bin/gh"),
    ];
    for dir in git::path_dirs() {
        candidates.push(dir.join("gh"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn find_gh() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in git::path_dirs() {
        candidates.push(dir.join("gh"));
    }
    candidates.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin/gh"));
    candidates.into_iter().find(|p| p.is_file())
}

/// curl: Windows' own first, then PATH; macOS's own; PATH elsewhere. None in the tests.
fn curl_path() -> Option<PathBuf> {
    if cfg!(test) {
        return None;
    }
    find_curl()
}

#[cfg(windows)]
fn find_curl() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(root) = std::env::var_os("SystemRoot") {
        candidates.push(Path::new(&root).join(r"System32\curl.exe"));
    }
    for dir in git::path_dirs() {
        candidates.push(dir.join("curl.exe"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn find_curl() -> Option<PathBuf> {
    let curl = PathBuf::from("/usr/bin/curl");
    curl.is_file().then_some(curl)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn find_curl() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    for dir in git::path_dirs() {
        candidates.push(dir.join("curl"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// GitHub CLI: it signs in, creates and hands out its token itself.
struct GhCli {
    path: PathBuf,
}

impl GhCli {
    fn run(&self, args: &[&str], timeout: Duration) -> Result<ToolOut, SvcError> {
        let pairs = GH_ENV.iter().map(|&(k, v)| (k, OsStr::new(v)));
        let env: Vec<(&str, &OsStr)> = pairs.collect();
        exec(&self.path, args, None, timeout, &env, &["GH_HOST"])
    }

    /// The JSON body of a call that succeeded, else what its failure means.
    fn api(&self, args: &[&str], timeout: Duration) -> Result<Value, SvcError> {
        let out = self.run(args, timeout)?;
        if out.code != 0 {
            return Err(gh_failure(&out));
        }
        serde_json::from_slice(&out.stdout).map_err(|_| not_json())
    }
}

impl GhBackend for GhCli {
    fn via(&self) -> Via {
        Via::Gh
    }

    fn login(&self) -> Result<String, SvcError> {
        let args = ["api", "--hostname", "github.com", "user"];
        login_of(&self.api(&args, GH_TIMEOUT)?)
    }

    fn create(&self, req: &CreateReq) -> Result<Created, SvcError> {
        let args = gh_create_args(req);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        parse_created(&self.api(&args, CREATE_TIMEOUT)?)
    }

    fn is_private(&self, full_name: &str) -> Result<bool, SvcError> {
        if !valid_full_name(full_name) {
            return Err(gh_error(format!(
                "{full_name} is not a GitHub repository name"
            )));
        }
        let endpoint = format!("repos/{full_name}");
        let args = ["api", "--hostname", "github.com", endpoint.as_str()];
        private_of(&self.api(&args, GH_TIMEOUT)?, full_name)
    }

    fn push_token(&self) -> Result<Secret, SvcError> {
        let args = ["auth", "token", "--hostname", "github.com"];
        let out = self.run(&args, TOKEN_TIMEOUT)?;
        if out.code != 0 {
            return Err(gh_failure(&out));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Secret::new(&text).map_err(|_| auth_error(Via::Gh))
    }
}

fn not_json() -> SvcError {
    gh_error("GitHub CLI's answer was not JSON".to_string())
}

/// `gh api` arguments of POST /user/repos. `-f` keeps a value a plain string (a description
/// that starts with `@` is not read as a file); `-F private` is a boolean.
fn gh_create_args(req: &CreateReq) -> Vec<String> {
    let base = ["api", "--hostname", "github.com", "--method", "POST"];
    let mut args: Vec<String> = base.iter().map(|a| a.to_string()).collect();
    args.push("user/repos".to_string());
    args.push("-f".to_string());
    args.push(format!("name={}", req.name));
    args.push("-F".to_string());
    args.push(format!("private={}", req.private));
    if !req.description.is_empty() {
        args.push("-f".to_string());
        args.push(format!("description={}", req.description));
    }
    args
}

/// What a failed gh run means.
fn gh_failure(out: &ToolOut) -> SvcError {
    let lower = out.stderr.to_lowercase();
    if NET_MARKERS.iter().any(|&m| lower.contains(m)) {
        return offline_error();
    }
    if let Some(status) = http_status(&out.stderr) {
        let body = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        return map_http(status, &body, Via::Gh);
    }
    if out.code == 4 || lower.contains("gh auth login") {
        return auth_error(Via::Gh);
    }
    let why = short_text(&out.stderr);
    gh_error(format!("GitHub CLI failed: {why}"))
}

/// The status in gh's `(HTTP 404)`.
fn http_status(text: &str) -> Option<u16> {
    let at = text.find("(HTTP ")?;
    let rest = text.get(at + 6..)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// A token from the keychain, sent with curl.
struct RestToken {
    token: Secret,
    curl: PathBuf,
}

/// The three calls a token makes. `Repo` holds an `owner/repo` that [`valid_full_name`] passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Api<'a> {
    User,
    CreateRepo,
    Repo(&'a str),
}

impl Api<'_> {
    fn url(self) -> String {
        match self {
            Api::User => USER_URL.to_string(),
            Api::CreateRepo => REPOS_URL.to_string(),
            Api::Repo(full_name) => format!("{REPO_URL}{full_name}"),
        }
    }

    fn method(self) -> &'static str {
        match self {
            Api::User | Api::Repo(_) => "GET",
            Api::CreateRepo => "POST",
        }
    }

    fn max_time(self) -> u64 {
        match self {
            Api::User | Api::Repo(_) => LOGIN_SECS,
            Api::CreateRepo => CREATE_SECS,
        }
    }
}

impl RestToken {
    /// `(status, body)`. The argv is always `-q -K -`: everything else is on stdin.
    fn call(&self, api: Api<'_>, body: Option<&str>) -> Result<(u16, Value), SvcError> {
        let config = curl_config(api, &self.token, body)?;
        let limit = Duration::from_secs(api.max_time()) + CURL_SLACK;
        let args = ["-q", "-K", "-"];
        let input = Some(config.as_bytes());
        let run = exec(&self.curl, &args, input, limit, &[], &[]);
        let out = run.map_err(|e| self.hide(e))?;
        curl_answer(&out).map_err(|e| self.hide(e))
    }

    /// The error with the token taken out of its text, should curl ever print it.
    fn hide(&self, e: SvcError) -> SvcError {
        let message = redact(&e.message, &[self.token.expose()]);
        SvcError { message, ..e }
    }
}

impl GhBackend for RestToken {
    fn via(&self) -> Via {
        Via::Token
    }

    fn login(&self) -> Result<String, SvcError> {
        let (status, body) = self.call(Api::User, None)?;
        if !(200..300).contains(&status) {
            return Err(map_http(status, &body, Via::Token));
        }
        login_of(&body)
    }

    fn create(&self, req: &CreateReq) -> Result<Created, SvcError> {
        let body = create_body(req).to_string();
        let (status, answer) = self.call(Api::CreateRepo, Some(&body))?;
        if !(200..300).contains(&status) {
            return Err(map_http(status, &answer, Via::Token));
        }
        parse_created(&answer)
    }

    fn is_private(&self, full_name: &str) -> Result<bool, SvcError> {
        if !valid_full_name(full_name) {
            return Err(gh_error(format!(
                "{full_name} is not a GitHub repository name"
            )));
        }
        let (status, body) = self.call(Api::Repo(full_name), None)?;
        if !(200..300).contains(&status) {
            return Err(map_http(status, &body, Via::Token));
        }
        private_of(&body, full_name)
    }

    fn push_token(&self) -> Result<Secret, SvcError> {
        Ok(self.token.clone())
    }
}

/// The JSON of POST /user/repos (no description key without one).
fn create_body(req: &CreateReq) -> Value {
    let mut body = json!({"name": req.name, "private": req.private});
    if !req.description.is_empty() {
        body["description"] = Value::from(req.description.as_str());
    }
    body
}

/// curl's config for one call. Only the token, a checked `owner/repo` and the JSON body come from
/// outside: the token is `[A-Za-z0-9_]` (Secret), `owner/repo` `[A-Za-z0-9._/-]`, the body is
/// escaped for a quoted config string.
fn curl_config(api: Api<'_>, token: &Secret, body: Option<&str>) -> Result<String, SvcError> {
    let mut lines = vec![
        format!("url = \"{}\"", api.url()),
        format!("request = \"{}\"", api.method()),
        "silent".to_string(),
        "show-error".to_string(),
        format!("max-time = {}", api.max_time()),
        "proto = \"=https\"".to_string(),
        "header = \"Accept: application/vnd.github+json\"".to_string(),
        "header = \"X-GitHub-Api-Version: 2022-11-28\"".to_string(),
        "header = \"User-Agent: TermPocket\"".to_string(),
        format!("header = \"Authorization: Bearer {}\"", token.expose()),
    ];
    if let Some(body) = body {
        lines.push("header = \"Content-Type: application/json\"".to_string());
        lines.push(format!("data-binary = \"{}\"", curl_escape(body)?));
    }
    lines.push("write-out = \"\\n%{http_code}\"".to_string());
    let mut text = lines.join("\n");
    text.push('\n');
    Ok(text)
}

/// A value for a double-quoted curl config string: `\` and `"` escaped, line breaks refused.
fn curl_escape(value: &str) -> Result<String, SvcError> {
    if value.contains(['\n', '\r']) {
        return Err(gh_error("a value for curl has a line break".to_string()));
    }
    Ok(value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// curl's output: the body, then the status on a line of its own (`write-out`).
fn curl_answer(out: &ToolOut) -> Result<(u16, Value), SvcError> {
    if CURL_OFFLINE.contains(&out.code) {
        return Err(offline_error());
    }
    if out.code != 0 {
        let code = out.code;
        let why = short_text(&out.stderr);
        return Err(gh_error(format!("curl failed (exit {code}): {why}")));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let text: &str = &raw;
    let (body, status) = text.rsplit_once('\n').unwrap_or(("", text));
    let status: u16 = status.trim().parse().unwrap_or(0);
    if status == 0 {
        return Err(offline_error());
    }
    let body = serde_json::from_str(body).unwrap_or(Value::Null);
    Ok((status, body))
}

fn gh_box(path: PathBuf) -> Box<dyn GhBackend> {
    Box::new(GhCli { path })
}

fn rest_box(rest: RestToken) -> Box<dyn GhBackend> {
    Box::new(rest)
}

/// The saved token with curl; `None` without a token, E_GH_NONE when curl is missing.
fn rest_token(core: &Core) -> Result<Option<RestToken>, SvcError> {
    let Some(token) = stored_token(core)? else {
        return Ok(None);
    };
    let curl = curl_path().ok_or_else(no_curl)?;
    Ok(Some(RestToken { token, curl }))
}

/// What to publish with, and its login: GitHub CLI when it is signed in, else the saved token,
/// else E_GH_NONE (E_GH_OFFLINE when gh could not reach GitHub). Never a real one in the tests.
pub(crate) fn backend(core: &Core) -> Result<(Box<dyn GhBackend>, String), SvcError> {
    if cfg!(test) {
        return Err(none_error());
    }
    // A fresh "ready" status already knows the login: no second round trip.
    let cached = cached_ready(core);
    if let Some((via, login)) = cached {
        let found = known_backend(core, via)?;
        if let Some(found) = found {
            return Ok((found, login));
        }
    }
    let mut offline = false;
    if let Some(path) = gh_path() {
        let gh = gh_box(path);
        match gh.login() {
            Ok(login) => return Ok((gh, login)),
            Err(e) if e.code == "E_GH_OFFLINE" => offline = true,
            Err(_) => {}
        }
    }
    let found = rest_token(core)?.map(rest_box);
    let Some(rest) = found else {
        return Err(no_backend(offline));
    };
    let login = rest.login()?;
    Ok((rest, login))
}

fn known_backend(core: &Core, via: Via) -> Result<Option<Box<dyn GhBackend>>, SvcError> {
    match via {
        Via::Gh => Ok(gh_path().map(gh_box)),
        Via::Token => Ok(rest_token(core)?.map(rest_box)),
    }
}

// ---- git.github.status ---------------------------------------------------------------------

/// What `git.github.status` reports.
struct Status {
    state: &'static str,
    via: Option<Via>,
    login: Option<String>,
    gh_installed: bool,
    gh_signed_in: bool,
    token_stored: bool,
    can_store: bool,
    message: String,
}

impl Status {
    fn ready(mut self, via: Via, login: String) -> Status {
        self.state = "ready";
        self.gh_signed_in = self.gh_signed_in || via == Via::Gh;
        self.via = Some(via);
        self.login = Some(login);
        self
    }

    fn with(mut self, state: &'static str, message: &str) -> Status {
        self.state = state;
        self.message = message.to_string();
        self
    }

    fn value(&self) -> Value {
        json!({
            "state": self.state,
            "via": self.via.map(Via::name),
            "login": self.login,
            "gh": {"installed": self.gh_installed, "signedIn": self.gh_signed_in},
            "token": {"stored": self.token_stored, "canStore": self.can_store},
            "message": self.message,
        })
    }
}

/// gh when it is signed in, else the token when GitHub takes it, else why neither works.
fn resolve_status(
    gh: Option<&dyn GhBackend>,
    token: Result<Option<&dyn GhBackend>, SvcError>,
    token_stored: bool,
    can_store: bool,
) -> Status {
    let status = Status {
        state: "none",
        via: None,
        login: None,
        gh_installed: gh.is_some(),
        gh_signed_in: false,
        token_stored,
        can_store,
        message: String::new(),
    };
    let mut offline = false;
    let mut problem: Option<String> = None;
    if let Some(gh) = gh {
        match gh.login() {
            Ok(login) => return status.ready(gh.via(), login),
            Err(e) if e.code == "E_GH_OFFLINE" => offline = true,
            Err(e) if e.code == "E_GH_AUTH" => {}
            Err(e) => problem = Some(e.message),
        }
    }
    match token {
        Ok(Some(t)) => match t.login() {
            Ok(login) => return status.ready(t.via(), login),
            Err(e) if e.code == "E_GH_OFFLINE" => offline = true,
            Err(e) => return status.with("error", &e.message),
        },
        Ok(None) => {}
        Err(e) => return status.with("error", &e.message),
    }
    if offline {
        return status.with("offline", OFFLINE_TEXT);
    }
    if let Some(problem) = problem {
        return status.with("error", &problem);
    }
    if status.gh_installed {
        return status.with("signin", SIGNIN_TEXT);
    }
    status.with("none", NONE_TEXT)
}

fn fresh_status(core: &Core) -> Status {
    let gh = gh_path().map(|path| GhCli { path });
    let can_store = the_store(core).is_some();
    let token_stored = matches!(stored_token(core), Ok(Some(_)));
    let rest = rest_token(core);
    let token = match &rest {
        Ok(found) => Ok(found.as_ref().map(|t| t as &dyn GhBackend)),
        Err(e) => Err(e.clone()),
    };
    let gh = gh.as_ref().map(|g| g as &dyn GhBackend);
    resolve_status(gh, token, token_stored, can_store)
}

fn cached_status(core: &Core) -> Option<Value> {
    let cache = lock(&core.github.status);
    let cached = cache.as_ref()?;
    (cached.at.elapsed() < cached.ttl).then(|| cached.value.clone())
}

fn remember_status(core: &Core, value: &Value) {
    let ready = value["state"] == "ready";
    let ttl = if ready { READY_TTL } else { OTHER_TTL };
    let cached = Cached {
        at: Instant::now(),
        ttl,
        value: value.clone(),
    };
    *lock(&core.github.status) = Some(cached);
}

fn forget_status(core: &Core) {
    *lock(&core.github.status) = None;
}

/// The backend and login of a fresh "ready" status.
fn cached_ready(core: &Core) -> Option<(Via, String)> {
    let status = cached_status(core)?;
    if status["state"] != "ready" {
        return None;
    }
    let login = status["login"].as_str()?.to_string();
    let via = match status["via"].as_str()? {
        "gh" => Via::Gh,
        _ => Via::Token,
    };
    Some((via, login))
}

/// `git.github.status {refresh?}` → `{state, via, login, gh, token, message}`. Cached for 60 s
/// when ready, 10 s otherwise; `refresh: true` asks again.
pub fn status(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    if !opt_bool(p, "refresh", false) {
        let cached = cached_status(core);
        if let Some(value) = cached {
            return Ok(value);
        }
    }
    let value = fresh_status(core).value();
    remember_status(core, &value);
    Ok(value)
}

// ---- git.github.setToken / clearToken ------------------------------------------------------

/// `git.github.setToken {token}` → `{login}`: checked with GET /user, then saved in the
/// keychain. The token is never returned or logged.
pub fn set_token(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let token = Secret::new(opt_str(p, "token")?.unwrap_or_default())?;
    let Some(store) = the_store(core) else {
        return Err(SvcError::new("E_GH_NOSTORE", NOSTORE_TEXT));
    };
    let curl = curl_path().ok_or_else(no_curl)?;
    let check = RestToken {
        token: token.clone(),
        curl,
    };
    save_token(core, &*store, &check, &token)
}

fn save_token(
    core: &Core,
    store: &dyn crate::SecretStore,
    check: &dyn GhBackend,
    token: &Secret,
) -> SvcResult {
    let login = check.login()?;
    if let Err(why) = store.store(SECRET_NAME, token.expose()) {
        let msg = format!("the GitHub token could not be saved in the keychain: {why}");
        return Err(SvcError::new("E_GH", msg));
    }
    *lock(&core.github.token) = Some(Some(token.clone()));
    forget_status(core);
    core.log(&format!("GitHub token saved for {login}"));
    Ok(json!({ "login": login }))
}

/// `git.github.clearToken {}` → `{removed}`: forgotten in the keychain and in memory.
pub fn clear_token(core: &Arc<Core>, _p: &Value, _caller: &Caller) -> SvcResult {
    let had = matches!(stored_token(core), Ok(Some(_)));
    if let Some(store) = the_store(core) {
        if let Err(why) = store.forget(SECRET_NAME) {
            let msg = format!("the GitHub token could not be removed from the keychain: {why}");
            return Err(SvcError::new("E_GH", msg));
        }
    }
    *lock(&core.github.token) = Some(None);
    forget_status(core);
    if had {
        core.log("GitHub token removed");
    }
    Ok(json!({ "removed": had }))
}

// ---- git.github.publish --------------------------------------------------------------------

/// The local side of a publish, checked before GitHub is asked anything.
struct Local {
    top: PathBuf,
    name: String,
    private: bool,
    description: String,
    branch: String,
}

/// Where the push goes.
struct Target {
    full_name: String,
    url: String,
    /// origin's URL (it never holds a token).
    remote: String,
    created: bool,
    ssh: bool,
}

/// `git.github.publish {ws, root?, name?, private?=true, description?}` → `{fullName, url,
/// remote, branch, created, pushed:true}`; then `git.changed`.
pub fn publish(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = publish_with(&w, p, || backend(core));
    match &result {
        Ok(done) => core.log(&format!("published {} to GitHub", str_of(done, "fullName"))),
        Err(e) if e.code == "E_GH_AUTH" => forget_status(core),
        Err(_) => {}
    }
    git::on_activity_now(core, &w);
    result
}

fn publish_with<F>(w: &Workspace, p: &Value, pick: F) -> SvcResult
where
    F: FnOnce() -> Result<(Box<dyn GhBackend>, String), SvcError>,
{
    let local = prepare(w, p)?;
    let (gh, login) = pick()?;
    push_to_github(&local, gh.as_ref(), &login)
}

/// The repository (its top folder), the name, the description, git 2.31, a branch, a commit.
fn prepare(w: &Workspace, p: &Value) -> Result<Local, SvcError> {
    git::require_git()?;
    let loc = git::pick_repo(w, p, false)?;
    let top = loc.top;
    if !loc.sub.is_empty() {
        let shown = display(&top);
        let msg = format!("open the repository's top folder ({shown}) to publish it");
        return Err(SvcError::new("E_REFUSED", msg));
    }
    let name = match opt_str(p, "name")? {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => folder_name(&top),
    };
    valid_repo_name(&name)?;
    let raw = opt_str(p, "description")?.unwrap_or_default();
    let description = clean_description(raw)?;
    check_git_version(&top)?;
    let branch = current_branch(&top)?;
    let head = git_op(&top, &["rev-parse", "-q", "--verify", "HEAD"])?;
    if head.code != 0 {
        return Err(SvcError::new("E_NOCHANGES", NO_COMMIT));
    }
    Ok(Local {
        top,
        name,
        private: opt_bool(p, "private", true),
        description,
        branch,
    })
}

fn folder_name(top: &Path) -> String {
    match top.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => String::new(),
    }
}

/// The push passes its settings in GIT_CONFIG_COUNT (git 2.31).
fn check_git_version(top: &Path) -> Result<(), SvcError> {
    let out = git_op(top, &["--version"])?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if git_version(&text).is_some_and(|v| v >= MIN_GIT) {
        return Ok(());
    }
    let msg = format!("publishing needs Git 2.31 or newer (this PC has {text})");
    Err(SvcError::new("E_GIT", msg))
}

/// `(major, minor)` of "git version 2.47.1.windows.1".
fn git_version(text: &str) -> Option<(u32, u32)> {
    let number = text.strip_prefix("git version ")?;
    let mut parts = number.split('.');
    let major = leading_number(parts.next()?)?;
    let minor = leading_number(parts.next()?)?;
    Some((major, minor))
}

fn leading_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

fn current_branch(top: &Path) -> Result<String, SvcError> {
    let out = git_op(top, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let branch = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.code != 0 || branch.is_empty() || branch.starts_with('-') {
        return Err(SvcError::new("E_REFUSED", DETACHED));
    }
    Ok(branch)
}

/// origin (made on GitHub when there is none), then the push.
fn push_to_github(local: &Local, gh: &dyn GhBackend, login: &str) -> SvcResult {
    let origin = origin_url(&local.top)?;
    let target = match origin {
        Some(url) => existing_origin(&url, login)?,
        None => create_origin(local, gh, login)?,
    };
    // An origin that was already there may be public: a "private" publish never pushes to it.
    if !target.created && local.private && !gh.is_private(&target.full_name)? {
        let full = &target.full_name;
        let msg = format!("{full} is public on GitHub: {PUBLIC_ORIGIN}");
        return Err(SvcError::new("E_REFUSED", msg));
    }
    if let Err(e) = push(local, gh, login, &target) {
        return Err(push_failed(e, &target));
    }
    Ok(json!({
        "fullName": target.full_name, "url": target.url, "remote": target.remote,
        "branch": local.branch, "created": target.created, "pushed": true,
    }))
}

/// `remote.origin.url` as configured (`remote get-url` would apply insteadOf).
fn origin_url(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git_op(top, &["config", "--get", "remote.origin.url"])?;
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.code != 0 || url.is_empty() {
        return Ok(None);
    }
    Ok(Some(url))
}

/// An origin that is already there: ours on GitHub (a retry after a failed push), else refused.
fn existing_origin(url: &str, login: &str) -> Result<Target, SvcError> {
    let ours = github_remote(url).filter(|r| r.owner.eq_ignore_ascii_case(login));
    let Some(remote) = ours else {
        let shown = shown_url(url);
        let msg = format!("{FOREIGN_ORIGIN} ({shown}): {FOREIGN_HINT}");
        return Err(SvcError::new("E_REFUSED", msg));
    };
    let full_name = format!("{}/{}", remote.owner, remote.repo);
    Ok(Target {
        url: format!("{GITHUB}{full_name}"),
        full_name,
        remote: url.to_string(),
        created: false,
        ssh: remote.ssh,
    })
}

/// No origin yet: GitHub makes the repository, and its clone URL becomes origin.
fn create_origin(local: &Local, gh: &dyn GhBackend, login: &str) -> Result<Target, SvcError> {
    let req = CreateReq {
        name: local.name.clone(),
        private: local.private,
        description: local.description.clone(),
    };
    let made = gh.create(&req);
    let made = made.map_err(|e| exists_with(e, login, &req.name))?;
    let target = Target {
        full_name: made.full_name,
        url: made.html_url,
        remote: made.clone_url,
        created: true,
        ssh: false,
    };
    let args = ["remote", "add", "origin", target.remote.as_str()];
    if let Err(e) = run_ok(&local.top, &args, "remote") {
        return Err(after_create(&target, "adding the remote", &e));
    }
    Ok(target)
}

/// E_GH_EXISTS names the account and the name (the backend knows neither).
fn exists_with(e: SvcError, login: &str, name: &str) -> SvcError {
    if e.code == "E_GH_EXISTS" {
        return exists_error(login, name);
    }
    e
}

fn run_ok(top: &Path, args: &[&str], sub: &str) -> Result<(), SvcError> {
    let out = git_op(top, args)?;
    if out.code != 0 {
        return Err(git_fail(sub, &out));
    }
    Ok(())
}

/// `push -u origin <branch>`. Over HTTPS the token is in git's environment for this push only,
/// with credential helpers and askpass programs off (nothing prompts for it or stores it) and any
/// extra header from the user's config dropped first (two Authorization headers would fail);
/// over SSH, the user's own setup.
fn push(local: &Local, gh: &dyn GhBackend, login: &str, target: &Target) -> Result<(), SvcError> {
    let args = ["push", "-u", "origin", local.branch.as_str()];
    if target.ssh {
        return run_push(&local.top, &args, &[], &[]);
    }
    let token = gh.push_token()?;
    let pair = format!("{login}:{}", token.expose());
    let basic = STANDARD.encode(pair.as_bytes());
    let header = format!("AUTHORIZATION: basic {basic}");
    let env = [
        ("GIT_CONFIG_COUNT", OsStr::new("3")),
        ("GIT_CONFIG_KEY_0", OsStr::new("credential.helper")),
        ("GIT_CONFIG_VALUE_0", OsStr::new("")),
        ("GIT_CONFIG_KEY_1", OsStr::new(EXTRA_HEADER)),
        ("GIT_CONFIG_VALUE_1", OsStr::new("")),
        ("GIT_CONFIG_KEY_2", OsStr::new(EXTRA_HEADER)),
        ("GIT_CONFIG_VALUE_2", OsStr::new(&header)),
        ("GIT_ASKPASS", OsStr::new("")),
    ];
    run_push(&local.top, &args, &env, &[token.expose(), basic.as_str()])
}

fn run_push(
    top: &Path,
    args: &[&str],
    env: &[(&str, &OsStr)],
    secrets: &[&str],
) -> Result<(), SvcError> {
    let run = run_git_env(top, args, None, PUSH_TIMEOUT, OnTimeout::Kill, env);
    let failed = match run {
        Ok(out) if out.code == 0 => return Ok(()),
        Ok(out) => git_fail("push", &out),
        Err(e) => e,
    };
    let message = redact(&failed.message, secrets);
    Err(SvcError { message, ..failed })
}

/// git's environment for one network command to a github.com HTTPS remote, with the token of
/// GitHub CLI or the saved one (as [`push`] passes it), and the texts to take out of its errors.
#[derive(Clone)]
pub(crate) struct TokenAuth {
    pub env: Vec<(&'static str, String)>,
    pub secrets: Vec<String>,
}

impl std::fmt::Debug for TokenAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TokenAuth(***)")
    }
}

/// The token environment for `url` when it is an HTTPS github.com remote and GitHub CLI or a
/// saved token is ready; `None` otherwise (git then uses the user's credential helper or SSH
/// setup). Never a token in the unit tests.
pub(crate) fn token_auth(core: &Core, url: &str) -> Option<TokenAuth> {
    let remote = github_remote(url)?;
    if remote.ssh {
        return None;
    }
    let (gh, login) = backend(core).ok()?;
    let token = gh.push_token().ok()?;
    Some(token_env(&login, &token))
}

fn token_env(login: &str, token: &Secret) -> TokenAuth {
    let pair = format!("{login}:{}", token.expose());
    let basic = STANDARD.encode(pair.as_bytes());
    let header = format!("AUTHORIZATION: basic {basic}");
    let env = vec![
        ("GIT_CONFIG_COUNT", "3".to_string()),
        ("GIT_CONFIG_KEY_0", "credential.helper".to_string()),
        ("GIT_CONFIG_VALUE_0", String::new()),
        ("GIT_CONFIG_KEY_1", EXTRA_HEADER.to_string()),
        ("GIT_CONFIG_VALUE_1", String::new()),
        ("GIT_CONFIG_KEY_2", EXTRA_HEADER.to_string()),
        ("GIT_CONFIG_VALUE_2", header),
        ("GIT_ASKPASS", String::new()),
    ];
    let secrets = vec![token.expose().to_string(), basic];
    TokenAuth { env, secrets }
}

fn push_failed(e: SvcError, target: &Target) -> SvcError {
    if target.created {
        return after_create(target, "the push", &e);
    }
    e
}

/// A failure after GitHub made the repository says so; `data: {created, url, fullName}`.
fn after_create(target: &Target, step: &str, e: &SvcError) -> SvcError {
    let full = &target.full_name;
    let why = &e.message;
    let msg = format!("Created {full} on GitHub, but {step} failed: {why}");
    let data = json!({"created": true, "url": target.url, "fullName": full});
    SvcError::new("E_GIT", msg).with_data(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_workspace;
    use crate::git::test_git_env;
    use crate::svccore::test_core;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const FAKE_TOKEN: &str = "test_token_00000000000000000000";
    const TESTER: &str = "https://github.com/tester/";
    const FOREIGN: &str = "https://example.com/x/y.git";

    type Calls = Rc<RefCell<Vec<&'static str>>>;

    /// GitHub in the tests: it records its calls; `create` fails with `fail` when it is set; an
    /// existing repository is public when `public` is.
    struct FakeGh {
        calls: Calls,
        fail: Option<&'static str>,
        public: bool,
    }

    impl GhBackend for FakeGh {
        fn via(&self) -> Via {
            Via::Token
        }

        fn login(&self) -> Result<String, SvcError> {
            self.calls.borrow_mut().push("login");
            Ok("tester".to_string())
        }

        fn create(&self, req: &CreateReq) -> Result<Created, SvcError> {
            self.calls.borrow_mut().push("create");
            if let Some(code) = self.fail {
                return Err(SvcError::new(code, "refused by the fake"));
            }
            let full_name = format!("tester/{}", req.name);
            Ok(Created {
                html_url: format!("{GITHUB}{full_name}"),
                clone_url: format!("{GITHUB}{full_name}.git"),
                full_name,
            })
        }

        fn is_private(&self, full_name: &str) -> Result<bool, SvcError> {
            assert!(valid_full_name(full_name), "{full_name}");
            self.calls.borrow_mut().push("visibility");
            Ok(!self.public)
        }

        fn push_token(&self) -> Result<Secret, SvcError> {
            self.calls.borrow_mut().push("token");
            Secret::new(FAKE_TOKEN)
        }
    }

    /// A backend whose login answers with error `.0` ("" = signed in as "someone").
    struct Probe(&'static str, Via);

    impl GhBackend for Probe {
        fn via(&self) -> Via {
            self.1
        }

        fn login(&self) -> Result<String, SvcError> {
            if self.0.is_empty() {
                return Ok("someone".to_string());
            }
            Err(SvcError::new(self.0, "probe"))
        }

        fn create(&self, _req: &CreateReq) -> Result<Created, SvcError> {
            Err(none_error())
        }

        fn is_private(&self, _full_name: &str) -> Result<bool, SvcError> {
            Err(none_error())
        }

        fn push_token(&self) -> Result<Secret, SvcError> {
            Err(none_error())
        }
    }

    #[derive(Default)]
    struct FakeStore {
        value: Mutex<Option<String>>,
        loads: AtomicUsize,
    }

    impl crate::SecretStore for FakeStore {
        fn load(&self, name: &str) -> Result<Option<String>, String> {
            assert_eq!(name, SECRET_NAME);
            self.loads.fetch_add(1, Ordering::SeqCst);
            Ok(lock(&self.value).clone())
        }

        fn store(&self, name: &str, value: &str) -> Result<(), String> {
            assert_eq!(name, SECRET_NAME);
            *lock(&self.value) = Some(value.to_string());
            Ok(())
        }

        fn forget(&self, name: &str) -> Result<(), String> {
            assert_eq!(name, SECRET_NAME);
            *lock(&self.value) = None;
            Ok(())
        }
    }

    fn tool(code: i32, stdout: &str, stderr: &str) -> ToolOut {
        ToolOut {
            code,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.to_string(),
        }
    }

    fn gh(code: &'static str) -> Option<Probe> {
        Some(Probe(code, Via::Gh))
    }

    fn tok(code: &'static str) -> Option<Probe> {
        Some(Probe(code, Via::Token))
    }

    fn state_of(gh: Option<Probe>, token: Option<Probe>) -> Value {
        let gh = gh.as_ref().map(|g| g as &dyn GhBackend);
        let token = token.as_ref().map(|t| t as &dyn GhBackend);
        resolve_status(gh, Ok(token), token.is_some(), true).value()
    }

    fn git_ok(dir: &Path, args: &[&str]) -> String {
        let out = git_op(dir, args).unwrap();
        assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn fake(fail: Option<&'static str>) -> (FakeGh, Calls) {
        let calls = Calls::default();
        let gh = FakeGh {
            calls: Rc::clone(&calls),
            fail,
            public: false,
        };
        (gh, calls)
    }

    fn run(w: &Workspace, p: &Value, gh: FakeGh) -> SvcResult {
        publish_with(w, p, move || {
            let found: Box<dyn GhBackend> = Box::new(gh);
            Ok((found, "tester".to_string()))
        })
    }

    /// `<base>/proj` with one commit on main, and `<base>/remotes/demo.git` (bare), where
    /// `https://github.com/tester/` leads (insteadOf), as GitHub would be. → (base, proj, bare)
    fn publish_setup(tag: &str) -> Option<(PathBuf, PathBuf, PathBuf)> {
        if !test_git_env() {
            return None;
        }
        let (_core, base) = test_core(tag);
        let dir = base.join("proj");
        let remotes = base.join("remotes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&remotes).unwrap();
        git_ok(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), "a\n").unwrap();
        git_ok(&dir, &["add", "-A"]);
        git_ok(&dir, &["commit", "-q", "-m", "first"]);
        git_ok(&remotes, &["init", "-q", "--bare", "demo.git"]);
        let prefix = format!("{}/", display(&remotes).replace('\\', "/"));
        let key = format!("url.{prefix}.insteadOf");
        git_ok(&dir, &["config", key.as_str(), TESTER]);
        Some((base, dir, remotes.join("demo.git")))
    }

    #[test]
    fn tokens_are_checked_and_never_printed() {
        let token = Secret::new(&format!("  {FAKE_TOKEN}\n")).unwrap();
        assert_eq!(token.expose(), FAKE_TOKEN);
        assert_eq!(format!("{token:?}"), "Secret(***)");
        assert!(Secret::new(&"A1_".repeat(30)).is_ok());
        let bad = [
            "short_123",
            "test_with space 0000000000000",
            "test_new\nline000000000000000000",
            "test_quote\"000000000000000000",
        ];
        for raw in bad {
            assert_eq!(Secret::new(raw).unwrap_err().code, "E_BADPARAM");
        }
        assert!(Secret::new(&"a".repeat(256)).is_err());
        let text = format!("fatal: {FAKE_TOKEN} and dGVzdA== again {FAKE_TOKEN}");
        let clean = redact(&text, &[FAKE_TOKEN, "dGVzdA==", ""]);
        assert_eq!(clean, "fatal: *** and *** again ***");
    }

    #[test]
    fn token_auth_is_only_for_github_https_and_hides_the_token() {
        let token = Secret::new(FAKE_TOKEN).unwrap();
        let auth = token_env("octo", &token);
        assert_eq!(auth.env.len(), 8);
        assert_eq!(auth.env[0], ("GIT_CONFIG_COUNT", "3".to_string()));
        let header = &auth.env[6];
        assert_eq!(header.0, "GIT_CONFIG_VALUE_2");
        assert!(header.1.starts_with("AUTHORIZATION: basic "));
        assert!(auth.secrets.iter().any(|s| s == FAKE_TOKEN));
        assert_eq!(format!("{auth:?}"), "TokenAuth(***)");
        // No token in the tests, and never for SSH or other hosts.
        let (core, base) = test_core("gh-token-auth");
        let https = "https://github.com/octo/demo.git";
        assert!(token_auth(&core, https).is_none());
        let ssh = "git@github.com:octo/demo.git";
        assert!(token_auth(&core, ssh).is_none());
        assert!(token_auth(&core, FOREIGN).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn curl_gets_everything_on_stdin() {
        assert_eq!(curl_escape(r#"a "q" \ b"#).unwrap(), r#"a \"q\" \\ b"#);
        assert!(curl_escape("a\nb").is_err());
        assert!(curl_escape("a\rb").is_err());
        let token = Secret::new(FAKE_TOKEN).unwrap();
        let req = CreateReq {
            name: "demo".to_string(),
            private: true,
            description: "say \"hi\" \\o/".to_string(),
        };
        let body = create_body(&req).to_string();
        let text = curl_config(Api::CreateRepo, &token, Some(&body)).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "url = \"https://api.github.com/user/repos\"");
        assert_eq!(lines[1], "request = \"POST\"");
        let auth = format!("header = \"Authorization: Bearer {FAKE_TOKEN}\"");
        let carrying: Vec<&str> = text.lines().filter(|l| l.contains(FAKE_TOKEN)).collect();
        assert_eq!(carrying, [auth.as_str()]);
        let data = format!("data-binary = \"{}\"", curl_escape(&body).unwrap());
        assert!(lines.contains(&data.as_str()));
        assert!(lines.contains(&"proto = \"=https\""));
        assert_eq!(lines.last(), Some(&"write-out = \"\\n%{http_code}\""));
        let get = curl_config(Api::User, &token, None).unwrap();
        assert!(get.contains("url = \"https://api.github.com/user\"\n"));
        assert!(get.contains("max-time = 10\n"));
        assert!(!get.contains("data-binary") && !get.contains("Content-Type"));
        let plain = CreateReq {
            name: "demo".to_string(),
            private: false,
            description: String::new(),
        };
        let expected = json!({"name": "demo", "private": false});
        assert_eq!(create_body(&plain), expected);
        let args = gh_create_args(&req);
        assert_eq!(args[5..9], ["user/repos", "-f", "name=demo", "-F"]);
        let tail = ["private=true", "-f", "description=say \"hi\" \\o/"];
        assert_eq!(args[9..], tail);
        let plain_args = gh_create_args(&plain);
        assert!(!plain_args.iter().any(|a| a.starts_with("description")));
    }

    #[test]
    fn curl_answers() {
        let (status, body) = curl_answer(&tool(0, "{\"login\":\"x\"}\n200", "")).unwrap();
        assert_eq!((status, str_of(&body, "login")), (200, "x"));
        let (status, body) = curl_answer(&tool(0, "\n404", "")).unwrap();
        assert_eq!((status, body), (404, Value::Null));
        for code in CURL_OFFLINE {
            let e = curl_answer(&tool(code, "", "")).unwrap_err();
            assert_eq!(e.code, "E_GH_OFFLINE");
        }
        let e = curl_answer(&tool(0, "\n000", "")).unwrap_err();
        assert_eq!(e.code, "E_GH_OFFLINE");
        let e = curl_answer(&tool(35, "", "curl: (35) schannel: oops\n")).unwrap_err();
        let expected = "curl failed (exit 35): curl: (35) schannel: oops";
        assert_eq!(e.message, expected);
    }

    #[test]
    fn gh_failures() {
        let offline = tool(1, "", "dial tcp: lookup api.github.com: no such host");
        assert_eq!(gh_failure(&offline).code, "E_GH_OFFLINE");
        let signed_out = tool(4, "", "please run:  gh auth login");
        let e = gh_failure(&signed_out);
        assert_eq!((e.code, e.message.as_str()), ("E_GH_AUTH", GH_AUTH_TEXT));
        let errors = json!([{"message": "name already exists on this account"}]);
        let body = json!({"message": "Repository creation failed.", "errors": errors});
        let text = body.to_string();
        let e = gh_failure(&tool(
            1,
            &text,
            "gh: Repository creation failed. (HTTP 422)",
        ));
        assert_eq!(e.code, "E_GH_EXISTS");
        let e = gh_failure(&tool(
            1,
            "{\"message\":\"Bad credentials\"}",
            "gh: (HTTP 401)",
        ));
        assert_eq!((e.code, e.message.as_str()), ("E_GH_AUTH", GH_AUTH_TEXT));
        let e = gh_failure(&tool(1, "", "gh: Not Found (HTTP 404)"));
        assert_eq!(e.message, "GitHub refused the request (HTTP 404)");
        let e = gh_failure(&tool(1, "", "unknown flag: --hostname\n"));
        assert_eq!(e.message, "GitHub CLI failed: unknown flag: --hostname");
        assert_eq!(http_status("x (HTTP 503)"), Some(503));
        assert_eq!(http_status("(HTTP )"), None);
    }

    #[test]
    fn http_answers() {
        let none = Value::Null;
        assert_eq!(map_http(401, &none, Via::Token).message, TOKEN_AUTH_TEXT);
        assert_eq!(map_http(401, &none, Via::Gh).message, GH_AUTH_TEXT);
        let denied = json!({"message": "Resource not accessible"});
        let scope = map_http(403, &denied, Via::Gh);
        assert_eq!(scope.code, "E_GH_AUTH");
        assert_eq!(scope.message, SCOPE_TEXT);
        let limited = json!({"message": "API rate limit exceeded for user ID 1."});
        assert_eq!(map_http(403, &limited, Via::Token).message, RATE_TEXT);
        assert_eq!(map_http(429, &none, Via::Token).message, RATE_TEXT);
        let gone = json!({"message": "Not Found", "errors": [{"message": "x"}]});
        let e = map_http(404, &gone, Via::Token);
        assert_eq!(e.code, "E_GH");
        let expected = "GitHub refused the request (HTTP 404): Not Found: x";
        assert_eq!(e.message, expected);
        let long = json!({"message": "m".repeat(400)});
        let cut = map_http(500, &long, Via::Gh).message;
        let prefix = "GitHub refused the request (HTTP 500): ";
        assert_eq!(cut.len(), prefix.len() + 300);
        let exists = json!({"errors": [{"message": "name already exists on this account"}]});
        assert_eq!(map_http(422, &exists, Via::Token).code, "E_GH_EXISTS");
        let other = json!({"message": "Validation Failed"});
        assert_eq!(map_http(422, &other, Via::Token).code, "E_GH");
        assert_eq!(login_of(&json!({"login": "a-b"})).unwrap(), "a-b");
        assert!(login_of(&json!({"login": "a b"})).is_err());
        assert!(login_of(&json!({})).is_err());
    }

    #[test]
    fn created_repositories_and_remotes() {
        let body = json!({
            "full_name": "o/demo",
            "html_url": "https://github.com/o/demo",
            "clone_url": "https://github.com/o/demo.git",
        });
        let made = parse_created(&body).unwrap();
        assert_eq!(made.clone_url, "https://github.com/o/demo.git");
        let mut bad = body.clone();
        bad["clone_url"] = json!("https://evil.example/o/demo.git");
        assert_eq!(parse_created(&bad).unwrap_err().code, "E_GH");
        assert!(valid_clone_url("https://github.com/a-b/c.d_e-f.git"));
        assert!(valid_full_name("a-b/c.d_e-f"));
        for bad in ["a", "a/", "/r", "a/b/c", "a b/r", "o/r\"", "o_x/r"] {
            assert!(!valid_full_name(bad), "{bad}");
        }
        assert!(private_of(&json!({"private": true}), "o/r").unwrap());
        assert!(!private_of(&json!({"private": false}), "o/r").unwrap());
        assert_eq!(private_of(&json!({}), "o/r").unwrap_err().code, "E_GH");
        let token = Secret::new(FAKE_TOKEN).unwrap();
        let get = curl_config(Api::Repo("o/r"), &token, None).unwrap();
        assert!(get.starts_with("url = \"https://api.github.com/repos/o/r\"\nrequest = \"GET\"\n"));
        let bad_urls = [
            "https://github.com/o/r",
            "https://github.com/o/r/x.git",
            "https://github.com/o_x/r.git",
            "http://github.com/o/r.git",
            "https://github.com//r.git",
            "https://github.com.evil/o/r.git",
            "https://github.com/o/.git",
        ];
        for url in bad_urls {
            assert!(!valid_clone_url(url), "{url}");
        }
        let expected = Remote {
            owner: "Tester".to_string(),
            repo: "demo".to_string(),
            ssh: false,
        };
        let found = github_remote("https://github.com/Tester/demo.git");
        assert_eq!(found, Some(expected));
        let ssh = github_remote("git@github.com:Tester/demo.git").unwrap();
        assert!(ssh.ssh && ssh.owner == "Tester" && ssh.repo == "demo");
        let ssh = github_remote("ssh://git@github.com/Tester/demo").unwrap();
        assert!(ssh.ssh && ssh.repo == "demo");
        let slash = github_remote("https://github.com/o/r/").unwrap();
        assert_eq!(slash.repo, "r");
        for other in "https://gitlab.com/o/r.git https://github.com/o /srv/r.git".split(' ') {
            assert_eq!(github_remote(other), None, "{other}");
        }
        let shown = shown_url("https://u:pw@host.example/r.git");
        assert_eq!(shown, "https://host.example/r.git");
        assert_eq!(shown_url("git@host:o/r.git"), "git@host:o/r.git");
        assert_eq!(git_version("git version 2.47.1.windows.1"), Some((2, 47)));
        assert_eq!(git_version("git version 2.30.0"), Some((2, 30)));
        assert_eq!(git_version("git version 3.0rc1 (x)"), Some((3, 0)));
        assert_eq!(git_version("nope"), None);
    }

    /// `(state, via)` and `(state, message)` of a status.
    fn route(v: &Value) -> (&str, &str) {
        (str_of(v, "state"), str_of(v, "via"))
    }

    fn said(v: &Value) -> (&str, &str) {
        (str_of(v, "state"), str_of(v, "message"))
    }

    #[test]
    fn status_prefers_gh_then_the_token() {
        let v = state_of(gh(""), tok(""));
        assert_eq!(route(&v), ("ready", "gh"));
        assert_eq!(v["login"], "someone");
        assert_eq!(v["gh"], json!({"installed": true, "signedIn": true}));
        assert_eq!(v["token"], json!({"stored": true, "canStore": true}));
        assert_eq!(v["message"], "");
        let v = state_of(gh("E_GH_AUTH"), tok(""));
        assert_eq!(route(&v), ("ready", "token"));
        assert_eq!(v["gh"], json!({"installed": true, "signedIn": false}));
        let v = state_of(gh("E_GH_OFFLINE"), tok(""));
        assert_eq!(route(&v), ("ready", "token"));
        let v = state_of(gh("E_GH_AUTH"), None);
        assert_eq!(said(&v), ("signin", SIGNIN_TEXT));
        let v = state_of(None, None);
        assert_eq!(said(&v), ("none", NONE_TEXT));
        assert_eq!(v["via"], Value::Null);
        assert_eq!(v["login"], Value::Null);
        let v = state_of(gh("E_GH_OFFLINE"), None);
        assert_eq!(said(&v), ("offline", OFFLINE_TEXT));
        let v = state_of(None, tok("E_GH_OFFLINE"));
        assert_eq!(said(&v), ("offline", OFFLINE_TEXT));
        let v = state_of(None, tok("E_GH_AUTH"));
        assert_eq!(said(&v), ("error", "probe"));
        let v = state_of(gh("E_GH"), None);
        assert_eq!(said(&v), ("error", "probe"));
        let v = resolve_status(None, Err(no_curl()), true, true).value();
        assert_eq!(said(&v), ("error", NO_CURL_TEXT));
    }

    #[test]
    fn status_and_tokens_through_the_services() {
        let (core, base) = test_core("github-status");
        let me = Caller::test(1, "c1");
        let v = status(&core, &json!({}), &me).unwrap();
        assert_eq!(v["state"], "none");
        assert_eq!(v["token"], json!({"stored": false, "canStore": false}));
        // No keychain (the tp-door binary): a token cannot be saved.
        let p = json!({"token": FAKE_TOKEN});
        let e = set_token(&core, &p, &me).unwrap_err();
        assert_eq!(e.code, "E_GH_NOSTORE");
        assert_eq!(e.message, NOSTORE_TEXT);
        let bad = json!({"token": "x y"});
        let e = set_token(&core, &bad, &me).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        // With a keychain: read once, on first use.
        let store = Arc::new(FakeStore::default());
        *lock(&store.value) = Some(FAKE_TOKEN.to_string());
        set_store(&core, store.clone());
        assert_eq!(store.loads.load(Ordering::SeqCst), 0);
        let v = status(&core, &json!({"refresh": true}), &me).unwrap();
        // curl never runs in the tests: the saved token cannot be used here.
        assert_eq!(v["state"], "error");
        assert_eq!(v["message"], NO_CURL_TEXT);
        assert_eq!(v["token"], json!({"stored": true, "canStore": true}));
        status(&core, &json!({"refresh": true}), &me).unwrap();
        assert_eq!(store.loads.load(Ordering::SeqCst), 1);
        // Saved after GitHub took it; never when GitHub refuses it.
        let check = Probe("", Via::Token);
        let token = Secret::new("test_another_0000000000000000").unwrap();
        let r = save_token(&core, &*store, &check, &token).unwrap();
        assert_eq!(r, json!({"login": "someone"}));
        let saved = lock(&store.value).clone();
        assert_eq!(saved.as_deref(), Some("test_another_0000000000000000"));
        let refused = Probe("E_GH_AUTH", Via::Token);
        let other = Secret::new("test_refused_0000000000000000").unwrap();
        let e = save_token(&core, &*store, &refused, &other).unwrap_err();
        assert_eq!(e.code, "E_GH_AUTH");
        let saved = lock(&store.value).clone();
        assert_eq!(saved.as_deref(), Some("test_another_0000000000000000"));
        let r = clear_token(&core, &json!({}), &me).unwrap();
        assert_eq!(r, json!({"removed": true}));
        assert_eq!(*lock(&store.value), None);
        let r = clear_token(&core, &json!({}), &me).unwrap();
        assert_eq!(r, json!({"removed": false}));
        // Publishing never reaches GitHub in the tests.
        assert_eq!(backend(&core).err().unwrap().code, "E_GH_NONE");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn publish_creates_pushes_and_retries() {
        let Some((base, dir, bare)) = publish_setup("github-publish") else {
            return;
        };
        let w = test_workspace(vec![dir.clone()]);
        let (gh, calls) = fake(None);
        let p = json!({"name": "demo", "description": "A demo"});
        let r = run(&w, &p, gh).unwrap();
        assert_eq!(r["fullName"], "tester/demo");
        assert_eq!(r["url"], "https://github.com/tester/demo");
        assert_eq!(r["remote"], "https://github.com/tester/demo.git");
        assert_eq!(r["branch"], "main");
        assert_eq!(r["created"], true);
        assert_eq!(r["pushed"], true);
        assert_eq!(*calls.borrow(), ["create", "token"]);
        let head = git_ok(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(git_ok(&bare, &["rev-parse", "main"]), head);
        let upstream = git_ok(&dir, &["rev-parse", "--abbrev-ref", "main@{upstream}"]);
        assert_eq!(upstream, "origin/main");
        // The token is in no file of the repository.
        let config = std::fs::read_to_string(dir.join(".git").join("config")).unwrap();
        assert!(!config.contains(FAKE_TOKEN));
        // Again, as after a failed push: origin is ours, nothing is created.
        std::fs::write(dir.join("b.txt"), "b\n").unwrap();
        git_ok(&dir, &["add", "-A"]);
        git_ok(&dir, &["commit", "-q", "-m", "second"]);
        let (gh, calls) = fake(None);
        let r = run(&w, &json!({}), gh).unwrap();
        assert_eq!(r["created"], false);
        assert_eq!(r["fullName"], "tester/demo");
        assert_eq!(*calls.borrow(), ["visibility", "token"]);
        let head = git_ok(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(git_ok(&bare, &["rev-parse", "main"]), head);
        // That repository is public on GitHub: a private publish never pushes there.
        std::fs::write(dir.join("c.txt"), "c\n").unwrap();
        git_ok(&dir, &["add", "-A"]);
        git_ok(&dir, &["commit", "-q", "-m", "third"]);
        let (mut gh, calls) = fake(None);
        gh.public = true;
        let e = run(&w, &json!({}), gh).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        let public = "tester/demo is public on GitHub: ";
        assert!(e.message.starts_with(public), "{}", e.message);
        assert_eq!(*calls.borrow(), ["visibility"]);
        assert_eq!(git_ok(&bare, &["rev-parse", "main"]), head);
        // Published as public, it is pushed.
        let (mut gh, calls) = fake(None);
        gh.public = true;
        let r = run(&w, &json!({"private": false}), gh).unwrap();
        assert_eq!(r["created"], false);
        assert_eq!(*calls.borrow(), ["token"]);
        let head = git_ok(&dir, &["rev-parse", "HEAD"]);
        assert_eq!(git_ok(&bare, &["rev-parse", "main"]), head);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn publish_refusals_and_failures() {
        let Some((base, dir, _bare)) = publish_setup("github-refusals") else {
            return;
        };
        let w = test_workspace(vec![dir.clone()]);
        // GitHub says the name is taken: the error names the account and the name.
        let (gh, _) = fake(Some("E_GH_EXISTS"));
        let e = run(&w, &json!({"name": "taken"}), gh).unwrap_err();
        assert_eq!(e.code, "E_GH_EXISTS");
        assert_eq!(e.data, Some(json!({"login": "tester", "name": "taken"})));
        let expected = "a repository named taken already exists on the GitHub account tester";
        assert_eq!(e.message, expected);
        // A bad name: GitHub is never asked.
        let (gh, calls) = fake(None);
        let e = run(&w, &json!({"name": "a b"}), gh).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(calls.borrow().is_empty());
        // The push fails after GitHub made the repository: the error says so.
        let (gh, _) = fake(None);
        let e = run(&w, &json!({"name": "missing"}), gh).unwrap_err();
        assert_eq!(e.code, "E_GIT");
        let start = "Created tester/missing on GitHub, but the push failed: ";
        assert!(e.message.starts_with(start));
        assert!(!e.message.contains(FAKE_TOKEN));
        let data = e.data.unwrap();
        assert_eq!(data["created"], true);
        assert_eq!(data["fullName"], "tester/missing");
        git_ok(&dir, &["remote", "remove", "origin"]);
        // Somebody else's origin.
        git_ok(&dir, &["remote", "add", "origin", FOREIGN]);
        let (gh, _) = fake(None);
        let e = run(&w, &json!({}), gh).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.starts_with(FOREIGN_ORIGIN));
        git_ok(&dir, &["remote", "remove", "origin"]);
        // HEAD detached.
        git_ok(&dir, &["checkout", "-q", "--detach"]);
        let (gh, _) = fake(None);
        let e = run(&w, &json!({}), gh).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("E_REFUSED", DETACHED));
        // No commit yet.
        let fresh = base.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        git_ok(&fresh, &["init", "-q"]);
        let wf = test_workspace(vec![fresh.clone()]);
        let (gh, calls) = fake(None);
        let e = run(&wf, &json!({}), gh).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("E_NOCHANGES", NO_COMMIT));
        assert!(calls.borrow().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
