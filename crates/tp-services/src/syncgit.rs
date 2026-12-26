//! Git for Upload/Get (M4 §10.2). Every run passes the sync flags (no fsmonitor, no safecrlf, no
//! LFS filter, §5.1 step 5): normalised blobs (`hash-object`), `cat-file` batches, the temporary
//! index for rename detection, `merge-file`, smudge filters, bundles, the repository's identity
//! (tags, worktree id, repoKey) and the per-repository caches of tags and working-file oids.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::error::SvcError;
use crate::git::{self, git_err, git_fail, GitOut, OnTimeout, RepoLoc, RepoProbe};
use crate::gitparse::{self, BranchInfo, Entry};
use crate::search::join_rel;
use crate::svccore::{Core, Workspace};
use crate::synckey::{self, SyncKey};
use crate::util::{display, hex, lock, random_bytes, same_path, sha256};

/// `-c` flags of every sync git run: no fsmonitor hook, no safecrlf failure, and git-lfs never
/// runs (LFS paths are excluded before anything is hashed).
const SYNC_FLAGS: [&str; 12] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.safecrlf=false",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.required=false",
];

const SHORT: Duration = Duration::from_secs(20);
pub(crate) const LONG: Duration = Duration::from_secs(60);
const BUNDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Paths per `hash-object --stdin-paths` run.
const HASH_BATCH: usize = 500;
/// Bytes per `cat-file --batch` run (below git.rs's 64 MiB stdout cap).
const CAT_BATCH: u64 = 48 * 1024 * 1024;
/// Paths per command line (`ls-files`).
const ARG_CHUNK: usize = 200;
/// A bundle larger than this is not uploaded.
pub(crate) const BUNDLE_CAP: u64 = 32 * 1024 * 1024;
const TAG_TTL: Duration = Duration::from_secs(60);
/// Temporary files older than this are removed at the start of every sync operation.
const TMP_AGE: Duration = Duration::from_secs(3600);
/// The working-file oid cache is cleared above this many entries.
const OID_CACHE_CAP: usize = 50_000;
/// A checkout (`switch`, `merge --ff-only`, `reset --keep`) may take this long: a large tree on
/// a slow disk. One that is cut off can leave `index.lock` and a half-written tree behind.
const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Tests: the checkouts in this folder fail as git that ran past its time does (E_TIMEOUT).
#[cfg(test)]
pub(crate) static CUT_CHECKOUTS: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Tags, root commit and remote of a repository (60 s; the root also across HEAD changes).
struct TagEntry {
    at: Instant,
    kid: String,
    head: Option<String>,
    branch: Option<String>,
    root: Option<String>,
    tags: Vec<String>,
}

static TAGS: Mutex<BTreeMap<String, TagEntry>> = Mutex::new(BTreeMap::new());
/// `<repoKey>\0<rel>` → (size, mtime, normalised oid) of working files (D25).
static OIDS: Mutex<BTreeMap<String, OidEntry>> = Mutex::new(BTreeMap::new());
/// (size, mtime, normalised oid) of one working file.
type OidEntry = (u64, Option<SystemTime>, String);

/// One repository as sync sees it (M4 §10.3).
#[derive(Debug, Clone)]
pub(crate) struct RepoRef {
    pub top: PathBuf,
    /// The common git dir: `termpocket/` (apply log, undo, tmp) lives there.
    pub common: PathBuf,
    /// The workspace root relative to `top` ("" = the whole repository).
    pub sub: String,
    /// `None` when HEAD is detached.
    pub branch: Option<String>,
    /// `None` before the first commit.
    pub head: Option<String>,
    pub upstream: Option<String>,
    pub upstream_oid: Option<String>,
    /// Commits ahead of the upstream (`None` without one).
    pub ahead: Option<i64>,
    /// "sha1" or "sha256".
    pub hash: String,
    /// `[rootTag?, remoteTag?]`; empty without the sync key.
    pub tags: Vec<String>,
    pub repo_key: String,
    pub wt: String,
}

impl RepoRef {
    /// HEAD is pushed: an upstream and nothing ahead of it.
    pub(crate) fn pushed(&self) -> bool {
        self.upstream.is_some() && self.ahead == Some(0)
    }

    /// The branch name for record bodies ("(detached)" without one).
    pub(crate) fn branch_label(&self) -> String {
        match &self.branch {
            Some(b) => b.clone(),
            None => "(detached)".to_string(),
        }
    }

    /// `rel` is inside the workspace's sub-folder.
    pub(crate) fn inside(&self, rel: &str) -> bool {
        in_sub(&self.sub, rel)
    }

    /// The absolute native path of a top-relative path.
    pub(crate) fn abs(&self, rel: &str) -> PathBuf {
        join_rel(&self.top, rel)
    }
}

/// `rel` is `sub` or below it ("" = everything).
pub(crate) fn in_sub(sub: &str, rel: &str) -> bool {
    if sub.is_empty() || rel == sub {
        return true;
    }
    let rest = rel.strip_prefix(sub);
    rest.is_some_and(|r| r.starts_with('/'))
}

/// `git status` of the repository (the sub-folder only): branch headers and entries.
pub(crate) struct Scan {
    pub info: BranchInfo,
    pub entries: Vec<Entry>,
}

// ---- running git -----------------------------------------------------------------------------

/// git with the sync flags, in `top`.
pub(crate) fn sgit(
    top: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<GitOut, SvcError> {
    sgit_env(top, args, stdin, timeout, &[])
}

fn sgit_env(
    top: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
    env: &[(&str, &OsStr)],
) -> Result<GitOut, SvcError> {
    let mut all: Vec<&str> = SYNC_FLAGS.to_vec();
    all.extend_from_slice(args);
    git::run_git_env(top, &all, stdin, timeout, OnTimeout::Kill, env)
}

/// [`sgit`] that must exit 0 (else E_GIT `git <name> failed: …`); returns stdout.
pub(crate) fn sgit_ok(
    top: &Path,
    name: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Result<Vec<u8>, SvcError> {
    let out = sgit(top, args, stdin, timeout)?;
    if out.code != 0 {
        return Err(git_fail(name, &out));
    }
    Ok(out.stdout)
}

/// git that writes the work tree from commits (`switch`, `merge --ff-only`, `reset --keep`), in
/// `top`: no fsmonitor hook, but the repository's own filters run (git-lfs writes its files, not
/// their pointers). An LFS object that cannot be downloaded (commits from a bundle) leaves its
/// pointer instead of stopping the checkout halfway. Never [`sgit`]: its flags are for hashing.
pub(crate) fn checkout_git(top: &Path, args: &[&str]) -> Result<GitOut, SvcError> {
    cut_off(top, args)?;
    let mut all: Vec<&str> = vec!["-c", "core.fsmonitor=false"];
    all.extend(["-c", "filter.lfs.required=false"]);
    all.extend_from_slice(args);
    git::run_git_env(top, &all, None, CHECKOUT_TIMEOUT, OnTimeout::Kill, &[])
}

/// Tests: a checkout in the folder of [`CUT_CHECKOUTS`] ran past its time (E_TIMEOUT).
#[cfg(test)]
fn cut_off(top: &Path, args: &[&str]) -> Result<(), SvcError> {
    let cut = lock(&CUT_CHECKOUTS).clone();
    if cut.is_some_and(|p| same_path(&p, top)) {
        let sub = args.first().copied().unwrap_or("git");
        let secs = CHECKOUT_TIMEOUT.as_secs();
        return Err(SvcError::timeout(format!(
            "git {sub} took longer than {secs} s"
        )));
    }
    Ok(())
}

#[cfg(not(test))]
fn cut_off(_top: &Path, _args: &[&str]) -> Result<(), SvcError> {
    Ok(())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

// ---- repositories ----------------------------------------------------------------------------

/// The repositories of a workspace's roots (one per top, in root order).
pub(crate) fn repos_of(w: &Workspace) -> Result<Vec<RepoLoc>, SvcError> {
    let mut out: Vec<RepoLoc> = Vec::new();
    let mut refused: Option<String> = None;
    for root in &w.roots {
        match git::probe(w, root) {
            RepoProbe::Repo(loc) => {
                if !out.iter().any(|l| same_path(&l.top, &loc.top)) {
                    out.push(loc);
                }
            }
            RepoProbe::Refused(msg) => refused = Some(msg),
            RepoProbe::NotARepo => {}
        }
    }
    if out.is_empty() {
        if let Some(msg) = refused {
            return Err(git_err(msg));
        }
    }
    Ok(out)
}

/// `path` is the repository's top or the workspace folder inside it.
fn names_repo(l: &RepoLoc, path: &Path) -> bool {
    same_path(&l.top, path) || same_path(&join_rel(&l.top, &l.sub), path)
}

/// The repository to work on: the one whose top or root is `root` when given, else the first.
pub(crate) fn pick_repo(w: &Workspace, root: Option<&str>) -> Result<RepoLoc, SvcError> {
    let repos = repos_of(w)?;
    if let Some(wanted) = root {
        let path = Path::new(wanted);
        let hit = repos.into_iter().find(|l| names_repo(l, path));
        let msg = format!("{wanted} is not a Git repository of this folder");
        return hit.ok_or_else(|| SvcError::new("E_NOREPO", msg));
    }
    let first = repos.into_iter().next();
    let msg = "no Git repository is open in this folder";
    first.ok_or_else(|| SvcError::new("E_NOREPO", msg))
}

/// `git status --porcelain=v2` of the repository at `top`, limited to `sub` (M4 §5.2).
pub(crate) fn scan(top: &Path, sub: &str) -> Result<Scan, SvcError> {
    let mut args = vec!["--literal-pathspecs", "status", "-z", "--porcelain=v2"];
    args.extend(["--branch", "--untracked-files=all"]);
    if !sub.is_empty() {
        args.push("--");
        args.push(sub);
    }
    let raw = sgit_ok(top, "status", &args, None, LONG)?;
    let (info, entries) = gitparse::parse_status_v2(&raw);
    Ok(Scan { info, entries })
}

/// The [`RepoRef`] of a workspace's repository (tags only when the sync key is loaded).
pub(crate) fn repo_ref(core: &Core, w: &Workspace, loc: &RepoLoc) -> Result<RepoRef, SvcError> {
    let found = scan(&loc.top, &loc.sub)?;
    let key = crate::syncstore::key(core).ok();
    repo_from(&w.machine_id, loc, &found.info, key.as_deref())
}

/// The [`RepoRef`] from a scan's branch headers.
pub(crate) fn repo_from(
    machine: &str,
    loc: &RepoLoc,
    info: &BranchInfo,
    key: Option<&SyncKey>,
) -> Result<RepoRef, SvcError> {
    let head = info.oid.clone();
    let branch = if info.detached {
        None
    } else {
        info.head.clone()
    };
    let upstream = info.upstream.clone();
    let ahead = if upstream.is_some() { info.ahead } else { None };
    let upstream_oid = match &upstream {
        Some(_) => rev_parse(&loc.top, "@{u}")?,
        None => None,
    };
    let hash = object_format(&loc.top, head.as_deref())?;
    let repo_key = repo_key(&loc.common);
    let wt = synckey::worktree_id(machine, &loc.git_dir);
    let tags = match key {
        Some(key) => tags_for(key, loc, &repo_key, head.as_deref(), branch.as_deref())?,
        None => Vec::new(),
    };
    Ok(RepoRef {
        top: loc.top.clone(),
        common: loc.common.clone(),
        sub: loc.sub.clone(),
        branch,
        head,
        upstream,
        upstream_oid,
        ahead,
        hash,
        tags,
        repo_key,
        wt,
    })
}

/// 16 hex of sha256 of the canonical common dir (lowercased on Windows).
pub(crate) fn repo_key(common: &Path) -> String {
    let mut text = display(common);
    if cfg!(windows) {
        text = text.to_lowercase();
    }
    let digest = hex(&sha256(text.as_bytes()));
    digest.get(..16).unwrap_or_default().to_string()
}

/// "sha1" or "sha256": from the length of HEAD, else `rev-parse --show-object-format`.
fn object_format(top: &Path, head: Option<&str>) -> Result<String, SvcError> {
    match head.map(str::len) {
        Some(40) => return Ok("sha1".to_string()),
        Some(64) => return Ok("sha256".to_string()),
        _ => {}
    }
    let out = sgit(top, &["rev-parse", "--show-object-format"], None, SHORT)?;
    let found = text(&out.stdout);
    if out.code == 0 && found == "sha256" {
        return Ok(found);
    }
    Ok("sha1".to_string())
}

/// The all-zero oid of the repository's hash.
pub(crate) fn zero_oid(hash: &str) -> String {
    let len = if hash == "sha256" { 64 } else { 40 };
    "0".repeat(len)
}

/// `^[0-9a-f]{40}$` or `^[0-9a-f]{64}$`.
pub(crate) fn valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.bytes().all(crate::util::is_lower_hex)
}

/// Records the repository in `repos.json` (WP3) so fetches and live exports know it; `ws` is
/// the workspace that showed it.
pub(crate) fn remember(core: &Core, repo: &RepoRef, ws: &str) {
    if repo.tags.is_empty() {
        return;
    }
    let root = lock(&TAGS).get(&repo.repo_key).and_then(|e| e.root.clone());
    let entry = crate::syncstore::RepoEntry {
        tags: repo.tags.clone(),
        top: display(&repo.top),
        common: display(&repo.common),
        branch: repo.branch.clone(),
        hash: repo.hash.clone(),
        wt: repo.wt.clone(),
        ws: ws.to_string(),
        root,
        last_seen: 0,
    };
    crate::syncstore::note_repo(core, &repo.repo_key, entry);
    crate::syncwt::note_ref(core, repo, ws);
    let (branch, head) = (repo.branch.as_deref(), repo.head.as_deref());
    crate::syncmirror::note_head(core, &display(&repo.top), branch, head);
}

// ---- tags (M4 §2.2, RV20) --------------------------------------------------------------------

fn tags_for(
    key: &SyncKey,
    loc: &RepoLoc,
    repo_key: &str,
    head: Option<&str>,
    branch: Option<&str>,
) -> Result<Vec<String>, SvcError> {
    let kid = key.kid_hex();
    let head_s = head.map(str::to_string);
    let branch_s = branch.map(str::to_string);
    let previous = {
        let cache = lock(&TAGS);
        match cache.get(repo_key) {
            Some(e) => {
                let fresh = e.at.elapsed() < TAG_TTL && e.kid == kid;
                if fresh && e.head == head_s && e.branch == branch_s {
                    return Ok(e.tags.clone());
                }
                Some((e.head.clone(), e.root.clone()))
            }
            None => None,
        }
    };
    let root = root_commit(&loc.top, head, previous)?;
    let remote = remote_url(&loc.top, branch)?;
    let mut tags = Vec::new();
    if let Some(r) = &root {
        tags.push(key.root_tag(r));
    }
    if let Some(n) = remote.as_deref().and_then(synckey::norm_remote) {
        tags.push(key.remote_tag(&n));
    }
    let entry = TagEntry {
        at: Instant::now(),
        kid,
        head: head_s,
        branch: branch_s,
        root,
        tags: tags.clone(),
    };
    lock(&TAGS).insert(repo_key.to_string(), entry);
    Ok(tags)
}

/// The root commits kept in `repos.json` (RV20), once after a start: the next tag computation of
/// these repositories checks them with `merge-base --is-ancestor` instead of walking the history.
pub(crate) fn seed_roots(roots: Vec<(String, String)>) {
    let mut cache = lock(&TAGS);
    for (repo_key, root) in roots {
        cache.entry(repo_key).or_insert_with(|| TagEntry {
            at: Instant::now(),
            // No kid: never fresh, so the tags are computed (with this root) on first use.
            kid: String::new(),
            head: None,
            branch: None,
            root: Some(root),
            tags: Vec::new(),
        });
    }
}

/// R: the smallest root commit of HEAD; none without HEAD or in a shallow clone. A root found
/// before is kept while it is still an ancestor of HEAD (no full history walk, RV20).
fn root_commit(
    top: &Path,
    head: Option<&str>,
    previous: Option<(Option<String>, Option<String>)>,
) -> Result<Option<String>, SvcError> {
    let Some(head) = head else {
        return Ok(None);
    };
    if let Some((old_head, Some(old_root))) = previous {
        let same = old_head.as_deref() == Some(head);
        // A root that is gone (history rewritten, a new clone at the same path) is looked up
        // again rather than failing every tag computation.
        if same || is_ancestor(top, &old_root, head).unwrap_or(false) {
            return Ok(Some(old_root));
        }
    }
    let args = ["rev-parse", "--is-shallow-repository"];
    let shallow = sgit(top, &args, None, SHORT)?;
    if text(&shallow.stdout) == "true" {
        return Ok(None);
    }
    let args = ["rev-list", "--max-parents=0", "HEAD"];
    let out = sgit_ok(top, "rev-list", &args, None, LONG)?;
    let listed = String::from_utf8_lossy(&out).into_owned();
    let roots = listed.lines().map(str::trim).filter(|l| valid_oid(l));
    Ok(roots.min().map(str::to_string))
}

/// The URL of the current branch's remote, else of `origin` (never logged: it may hold a
/// credential).
pub(crate) fn remote_url(top: &Path, branch: Option<&str>) -> Result<Option<String>, SvcError> {
    let pattern = r"^(branch|remote)\..*\.(remote|url)$";
    let args = ["config", "-z", "--get-regexp", pattern];
    let out = sgit(top, &args, None, SHORT)?;
    if out.code != 0 {
        return Ok(None);
    }
    Ok(pick_remote_url(&out.stdout, branch))
}

/// The current branch's remote (else `origin`) as `(name, url)`, the URL without a user name or
/// password (`sync.status`: `SyncRepo.remote`). `None` without one.
pub(crate) fn remote_info(top: &Path, branch: Option<&str>) -> Option<(String, String)> {
    let pattern = r"^(branch|remote)\..*\.(remote|url)$";
    let args = ["config", "-z", "--get-regexp", pattern];
    let out = sgit(top, &args, None, SHORT).ok()?;
    if out.code != 0 {
        return None;
    }
    let (name, url) = pick_remote(&out.stdout, branch)?;
    Some((name, strip_userinfo(&url)))
}

/// `scheme://user:secret@host/…` → `scheme://host/…`; other forms (`user@host:path`, a local
/// path) are returned as they are.
pub(crate) fn strip_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let authority = rest.get(..end).unwrap_or_default();
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let host = rest.get(at + 1..).unwrap_or_default();
    format!("{scheme}://{host}")
}

/// `remote.<name>.url` → `<name>`.
fn remote_of(key: &str) -> Option<&str> {
    key.strip_prefix("remote.")?.strip_suffix(".url")
}

/// From `config -z --get-regexp` output (`key\nvalue\0`…): the branch's remote's URL, else
/// origin's.
pub(crate) fn pick_remote_url(raw: &[u8], branch: Option<&str>) -> Option<String> {
    pick_remote(raw, branch).map(|(_, url)| url)
}

/// [`pick_remote_url`] with the remote's name.
fn pick_remote(raw: &[u8], branch: Option<&str>) -> Option<(String, String)> {
    let mut branch_remote: Option<String> = None;
    let mut urls: HashMap<String, String> = HashMap::new();
    for record in raw.split(|b| *b == 0) {
        let record = String::from_utf8_lossy(record);
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        if let Some(name) = remote_of(key) {
            let name = name.to_string();
            urls.entry(name).or_insert_with(|| value.to_string());
            continue;
        }
        let Some(b) = branch else {
            continue;
        };
        let wanted = format!("branch.{b}.remote");
        if key == wanted {
            branch_remote = Some(value.to_string());
        }
    }
    let remote = branch_remote.unwrap_or_else(|| "origin".to_string());
    let url = urls.get(&remote).cloned()?;
    Some((remote, url))
}

// ---- simple queries --------------------------------------------------------------------------

/// `rev-parse --verify -q <spec>`: the oid, or `None`.
pub(crate) fn rev_parse(top: &Path, spec: &str) -> Result<Option<String>, SvcError> {
    let out = sgit(top, &["rev-parse", "--verify", "-q", spec], None, SHORT)?;
    let oid = text(&out.stdout);
    Ok((out.code == 0 && valid_oid(&oid)).then_some(oid))
}

/// `merge-base --is-ancestor a b`.
pub(crate) fn is_ancestor(top: &Path, a: &str, b: &str) -> Result<bool, SvcError> {
    let out = sgit(top, &["merge-base", "--is-ancestor", a, b], None, LONG)?;
    match out.code {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(git_fail("merge-base", &out)),
    }
}

/// `merge-base a b`, or `None`.
pub(crate) fn merge_base(top: &Path, a: &str, b: &str) -> Result<Option<String>, SvcError> {
    let out = sgit(top, &["merge-base", a, b], None, LONG)?;
    let oid = text(&out.stdout);
    Ok((out.code == 0 && valid_oid(&oid)).then_some(oid))
}

/// The base of a branch's own commits (C6.4 `base`, "Upload with commits"): the merge-base of
/// HEAD with its upstream, else with `origin/HEAD`; else (a new branch without an upstream in a
/// repository that was not cloned) the parent of the oldest commit of HEAD that is on no
/// remote. `None` for a root commit, or when nothing fits.
pub(crate) fn commits_base(top: &Path) -> Result<Option<String>, SvcError> {
    for other in ["@{u}", "refs/remotes/origin/HEAD"] {
        if let Some(oid) = merge_base(top, "HEAD", other)? {
            return Ok(Some(oid));
        }
    }
    let mut args = vec!["rev-list", "--topo-order", "--reverse", "HEAD"];
    args.extend(["--not", "--remotes"]);
    let out = sgit(top, &args, None, LONG)?;
    let listed = text(&out.stdout);
    let first = listed.lines().next().map(str::trim).unwrap_or_default();
    if out.code != 0 || !valid_oid(first) {
        return Ok(None);
    }
    rev_parse(top, &format!("{first}^"))
}

/// `rev-list --count <range>`.
pub(crate) fn rev_count(top: &Path, range: &str) -> Result<u64, SvcError> {
    let args = ["rev-list", "--count", range];
    let out = sgit_ok(top, "rev-list", &args, None, LONG)?;
    let count = text(&out).parse::<u64>();
    count.map_err(|_| git_err("git rev-list printed no count".into()))
}

/// `check-ref-format <name>`.
pub(crate) fn ref_format_ok(top: &Path, name: &str) -> Result<bool, SvcError> {
    let out = sgit(top, &["check-ref-format", name], None, SHORT)?;
    Ok(out.code == 0)
}

/// `update-ref <name> <new> <old>` (old = the zero oid to create only).
pub(crate) fn update_ref(top: &Path, name: &str, new: &str, old: &str) -> Result<(), SvcError> {
    let args = ["update-ref", "-m", "TermPocket Get", name, new, old];
    sgit_ok(top, "update-ref", &args, None, SHORT).map(|_| ())
}

/// `update-ref -d <name> <old>`.
pub(crate) fn delete_ref(top: &Path, name: &str, old: &str) -> Result<(), SvcError> {
    let args = ["update-ref", "-d", name, old];
    sgit_ok(top, "update-ref", &args, None, SHORT).map(|_| ())
}

/// The branches checked out in the repository's worktrees: (worktree folder, `refs/heads/…`).
pub(crate) fn worktree_branches(top: &Path) -> Result<Vec<(PathBuf, String)>, SvcError> {
    let listed = worktrees(top)?;
    Ok(listed.into_iter().filter_map(branch_ref).collect())
}

/// (folder, `refs/heads/<branch>`) of a worktree on a branch.
fn branch_ref(w: Wt) -> Option<(PathBuf, String)> {
    let branch = w.branch?;
    if branch.starts_with("refs/") {
        return Some((w.path, branch));
    }
    Some((w.path, format!("refs/heads/{branch}")))
}

/// One entry of `git worktree list --porcelain -z` (2.4, C6.1); `main` = the first entry.
/// `branch` is the short name (`refs/heads/` taken off).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wt {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub locked: bool,
    pub prunable: bool,
    pub bare: bool,
    pub main: bool,
}

/// The worktrees of the repository at `top` (C6.1): `git worktree list --porcelain -z`, or the
/// line form on git before 2.36 (it has no `-z` there). The main worktree comes first.
pub(crate) fn worktrees(top: &Path) -> Result<Vec<Wt>, SvcError> {
    let args = ["worktree", "list", "--porcelain", "-z"];
    let out = sgit(top, &args, None, SHORT)?;
    if out.code == 0 {
        return Ok(parse_worktree_list(&out.stdout, true));
    }
    let args = ["worktree", "list", "--porcelain"];
    let raw = sgit_ok(top, "worktree", &args, None, SHORT)?;
    Ok(parse_worktree_list(&raw, false))
}

/// The records of `worktree list --porcelain` (`z`: NUL-separated fields, else lines); a record
/// ends at an empty field. Unknown attributes are skipped.
fn parse_worktree_list(raw: &[u8], z: bool) -> Vec<Wt> {
    let sep = if z { 0u8 } else { b'\n' };
    let mut out: Vec<Wt> = Vec::new();
    let mut current: Option<Wt> = None;
    for field in raw.split(|b| *b == sep) {
        let field = String::from_utf8_lossy(field);
        let line: &str = if z {
            &field
        } else {
            field.trim_end_matches('\r')
        };
        if line.is_empty() {
            out.extend(current.take());
            continue;
        }
        let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
        if word == "worktree" {
            out.extend(current.take());
            current = Some(Wt {
                path: listed_path(rest),
                ..Wt::default()
            });
            continue;
        }
        let Some(w) = current.as_mut() else {
            continue;
        };
        match word {
            "HEAD" => w.head = Some(rest.to_string()).filter(|o| real_oid(o)),
            "branch" => {
                let short = rest.strip_prefix("refs/heads/").unwrap_or(rest);
                w.branch = Some(short.to_string()).filter(|b| !b.is_empty());
            }
            "detached" => w.detached = true,
            "bare" => w.bare = true,
            "locked" => w.locked = true,
            "prunable" => w.prunable = true,
            _ => {}
        }
    }
    out.extend(current.take());
    if let Some(first) = out.first_mut() {
        first.main = true;
    }
    out
}

/// A valid oid that is not all zeros (an unborn HEAD lists the zero oid).
fn real_oid(oid: &str) -> bool {
    valid_oid(oid) && oid.bytes().any(|b| b != b'0')
}

/// git prints '/'-separated paths (also on Windows): native separators.
fn listed_path(text: &str) -> PathBuf {
    if cfg!(windows) {
        return PathBuf::from(text.replace('/', "\\"));
    }
    PathBuf::from(text)
}

/// Commits of `rev` that are on no remote (`rev-list --count <rev> --not --remotes`); 0 when
/// `rev` does not resolve (no commit yet).
pub(crate) fn unpushed_count(top: &Path, rev: &str) -> Result<u64, SvcError> {
    let args = ["rev-list", "--count", rev, "--not", "--remotes"];
    let out = sgit(top, &args, None, LONG)?;
    if out.code != 0 {
        return Ok(0);
    }
    Ok(text(&out.stdout).parse::<u64>().unwrap_or(0))
}

// ---- blobs -----------------------------------------------------------------------------------

/// Normalised oids of working files, as `git add` would compute them (clean filters, autocrlf),
/// in order; `write` stores the blobs (`-w`). Batches of 500 paths.
pub(crate) fn hash_paths(
    top: &Path,
    rels: &[String],
    write: bool,
) -> Result<Vec<String>, SvcError> {
    let mut oids = Vec::with_capacity(rels.len());
    for chunk in rels.chunks(HASH_BATCH) {
        let mut input = String::new();
        for rel in chunk {
            input.push_str(rel);
            input.push('\n');
        }
        let mut args = vec!["hash-object"];
        if write {
            args.push("-w");
        }
        args.push("--stdin-paths");
        let out = sgit_ok(top, "hash-object", &args, Some(input.as_bytes()), LONG)?;
        let listed = String::from_utf8_lossy(&out).into_owned();
        let found: Vec<String> = listed.lines().map(|l| l.trim().to_string()).collect();
        if found.len() != chunk.len() || !found.iter().all(|o| valid_oid(o)) {
            return Err(git_err("git hash-object did not hash every file".into()));
        }
        oids.extend(found);
    }
    Ok(oids)
}

/// How to hash bytes given on stdin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HashMode<'a> {
    /// As the working file at this path (clean filters), not stored.
    AsPath(&'a str),
    /// As the working file at this path, stored in the object database.
    StorePath(&'a str),
    /// Exactly these bytes (no filters), stored in the object database.
    Store,
    /// Exactly these bytes (no filters), not stored (an unsaved buffer's oid).
    Exact,
}

/// `hash-object [--path=<rel> | -w --no-filters] --stdin`.
pub(crate) fn hash_bytes(top: &Path, bytes: &[u8], mode: HashMode) -> Result<String, SvcError> {
    let path_arg;
    let mut args = vec!["hash-object"];
    match mode {
        HashMode::AsPath(rel) => {
            path_arg = format!("--path={rel}");
            args.push(path_arg.as_str());
        }
        HashMode::StorePath(rel) => {
            path_arg = format!("--path={rel}");
            args.extend(["-w", path_arg.as_str()]);
        }
        HashMode::Store => args.extend(["-w", "--no-filters"]),
        HashMode::Exact => args.push("--no-filters"),
    }
    args.push("--stdin");
    let out = sgit_ok(top, "hash-object", &args, Some(bytes), LONG)?;
    let oid = text(&out);
    if !valid_oid(&oid) {
        return Err(git_err("git hash-object printed no object name".into()));
    }
    Ok(oid)
}

/// Sizes of the blobs that exist (`cat-file --batch-check`); missing ones are absent.
pub(crate) fn blob_sizes(top: &Path, oids: &[String]) -> Result<HashMap<String, u64>, SvcError> {
    let mut sizes = HashMap::new();
    if oids.is_empty() {
        return Ok(sizes);
    }
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    let args = ["cat-file", "--batch-check"];
    let out = sgit_ok(top, "cat-file", &args, Some(input.as_bytes()), LONG)?;
    for line in String::from_utf8_lossy(&out).lines() {
        let mut parts = line.split(' ');
        let (Some(oid), Some(kind), Some(size)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if kind != "blob" {
            continue;
        }
        if let Ok(size) = size.parse::<u64>() {
            sizes.insert(oid.to_string(), size);
        }
    }
    Ok(sizes)
}

/// One entry of [`ls_tree_long`]: `kind` is `blob` or `commit` (a submodule); `size` is None
/// for a submodule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TreeItem {
    pub mode: String,
    pub kind: String,
    pub oid: String,
    pub size: Option<u64>,
    pub path: String,
}

/// Every file of `commit` (`git ls-tree -r -l -z --full-tree <commit>`), top-relative paths in
/// git's order (the server copy's manifest, PROTOCOL.md §10.15.2).
pub(crate) fn ls_tree_long(top: &Path, commit: &str) -> Result<Vec<TreeItem>, SvcError> {
    if !valid_oid(commit) {
        return Err(SvcError::bad_param("commit"));
    }
    let args = ["ls-tree", "-r", "-l", "-z", "--full-tree", commit];
    let out = sgit_ok(top, "ls-tree", &args, None, LONG)?;
    Ok(parse_ls_tree(&out))
}

/// `<mode> SP <type> SP <oid> SP+ <size>\t<path>\0` records; a record that does not parse is
/// left out.
pub(crate) fn parse_ls_tree(raw: &[u8]) -> Vec<TreeItem> {
    let mut items = Vec::new();
    for record in raw.split(|b| *b == 0) {
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let (Some(head), Some(path)) = (record.get(..tab), record.get(tab + 1..)) else {
            continue;
        };
        let (Ok(head), Ok(path)) = (std::str::from_utf8(head), std::str::from_utf8(path)) else {
            continue;
        };
        let mut parts = head.split_whitespace();
        let (Some(mode), Some(kind), Some(oid), Some(size)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if path.is_empty() || !valid_oid(oid) || !matches!(kind, "blob" | "commit") {
            continue;
        }
        items.push(TreeItem {
            mode: mode.to_string(),
            kind: kind.to_string(),
            oid: oid.to_string(),
            size: size.parse::<u64>().ok(),
            path: path.to_string(),
        });
    }
    items
}

/// Blob contents (`cat-file --batch`, ≤ 48 MiB per run). Every oid must exist (else E_GIT).
pub(crate) fn read_blobs(
    top: &Path,
    oids: &[String],
) -> Result<HashMap<String, Vec<u8>>, SvcError> {
    let mut unique: Vec<String> = Vec::new();
    for oid in oids {
        if !unique.contains(oid) {
            unique.push(oid.clone());
        }
    }
    let sizes = blob_sizes(top, &unique)?;
    let mut out = HashMap::new();
    let mut batch: Vec<&String> = Vec::new();
    let mut total: u64 = 0;
    for oid in &unique {
        let Some(size) = sizes.get(oid).copied() else {
            return Err(git_err(format!("git cat-file: {oid} is missing")));
        };
        if !batch.is_empty() && total + size > CAT_BATCH {
            cat_batch(top, &batch, &mut out)?;
            batch.clear();
            total = 0;
        }
        batch.push(oid);
        total += size;
    }
    if !batch.is_empty() {
        cat_batch(top, &batch, &mut out)?;
    }
    Ok(out)
}

fn cat_batch(
    top: &Path,
    oids: &[&String],
    into: &mut HashMap<String, Vec<u8>>,
) -> Result<(), SvcError> {
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    let args = ["cat-file", "--batch"];
    let out = sgit_ok(top, "cat-file", &args, Some(input.as_bytes()), LONG)?;
    let parsed = parse_batch(&out).ok_or_else(|| git_err("git cat-file output was cut".into()))?;
    for (oid, bytes) in parsed {
        into.insert(oid, bytes);
    }
    Ok(())
}

/// `<oid> <type> <size>\n<bytes>\n` records (`<oid> missing\n` is skipped).
pub(crate) fn parse_batch(raw: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < raw.len() {
        let rest = raw.get(at..)?;
        let nl = rest.iter().position(|b| *b == b'\n')?;
        let header = String::from_utf8_lossy(rest.get(..nl)?).into_owned();
        at += nl + 1;
        let parts: Vec<&str> = header.split(' ').collect();
        let (Some(oid), Some(size)) = (parts.first(), parts.get(2)) else {
            continue;
        };
        let size: usize = size.parse().ok()?;
        let bytes = raw.get(at..at + size)?.to_vec();
        at += size + 1;
        out.push((oid.to_string(), bytes));
    }
    Some(out)
}

/// One blob, `None` when it is not in this repository.
pub(crate) fn read_blob(top: &Path, oid: &str) -> Result<Option<Vec<u8>>, SvcError> {
    let wanted = [oid.to_string()];
    if !blob_sizes(top, &wanted)?.contains_key(oid) {
        return Ok(None);
    }
    let mut found = read_blobs(top, &wanted)?;
    Ok(found.remove(oid))
}

/// A blob in OS form for `rel` (`cat-file --filters`: autocrlf, eol, smudge; never LFS).
pub(crate) fn os_form(top: &Path, rel: &str, oid: &str) -> Result<Vec<u8>, SvcError> {
    let path_arg = format!("--path={rel}");
    let args = ["cat-file", "--filters", path_arg.as_str(), oid];
    sgit_ok(top, "cat-file", &args, None, LONG)
}

/// Paths whose `filter` attribute is `lfs` (`check-attr -z --stdin filter`).
pub(crate) fn lfs_paths(top: &Path, rels: &[String]) -> Result<HashSet<String>, SvcError> {
    let mut found = HashSet::new();
    if rels.is_empty() {
        return Ok(found);
    }
    let mut input: Vec<u8> = Vec::new();
    for rel in rels {
        input.extend_from_slice(rel.as_bytes());
        input.push(0);
    }
    let args = ["check-attr", "-z", "--stdin", "filter"];
    let out = sgit_ok(top, "check-attr", &args, Some(&input), LONG)?;
    let fields: Vec<&[u8]> = out.split(|b| *b == 0).collect();
    for triple in fields.chunks(3) {
        if let [path, _attr, value] = triple {
            if *value == b"lfs" {
                found.insert(String::from_utf8_lossy(path).into_owned());
            }
        }
    }
    Ok(found)
}

/// Paths marked skip-worktree in a sparse checkout (`ls-files -t`, tag `S`).
pub(crate) fn skip_worktree(top: &Path, rels: &[String]) -> Result<HashSet<String>, SvcError> {
    let mut found = HashSet::new();
    for chunk in rels.chunks(ARG_CHUNK) {
        let mut args = vec!["--literal-pathspecs", "ls-files", "-t", "-z", "--"];
        args.extend(chunk.iter().map(String::as_str));
        let out = sgit_ok(top, "ls-files", &args, None, LONG)?;
        for record in out.split(|b| *b == 0) {
            let record = String::from_utf8_lossy(record);
            if let Some(path) = record.strip_prefix("S ") {
                found.insert(path.to_string());
            }
        }
    }
    Ok(found)
}

/// Normalised oids of working files now (`None`: no regular file there), through the cache by
/// `(size, mtime)` (D25). Never used to decide a write (RV12).
pub(crate) fn local_oids(
    repo: &RepoRef,
    rels: &[String],
) -> Result<HashMap<String, Option<String>>, SvcError> {
    let mut out: HashMap<String, Option<String>> = HashMap::new();
    let mut misses: Vec<(String, u64, Option<SystemTime>)> = Vec::new();
    {
        let cache = lock(&OIDS);
        for rel in rels {
            let meta = std::fs::symlink_metadata(repo.abs(rel));
            let Some(meta) = meta.ok().filter(std::fs::Metadata::is_file) else {
                out.insert(rel.clone(), None);
                continue;
            };
            let (size, mtime) = (meta.len(), meta.modified().ok());
            let key = format!("{}\0{rel}", repo.repo_key);
            match cache.get(&key) {
                Some((s, m, oid)) if *s == size && *m == mtime => {
                    out.insert(rel.clone(), Some(oid.clone()));
                }
                _ => misses.push((rel.clone(), size, mtime)),
            }
        }
    }
    if misses.is_empty() {
        return Ok(out);
    }
    let names: Vec<String> = misses.iter().map(|m| m.0.clone()).collect();
    let oids = hash_paths(&repo.top, &names, false)?;
    let mut cache = lock(&OIDS);
    if cache.len() > OID_CACHE_CAP {
        cache.clear();
    }
    for ((rel, size, mtime), oid) in misses.into_iter().zip(oids) {
        let key = format!("{}\0{rel}", repo.repo_key);
        cache.insert(key, (size, mtime, oid.clone()));
        out.insert(rel, Some(oid));
    }
    Ok(out)
}

// ---- temporary files -------------------------------------------------------------------------

/// `<common>/termpocket/tmp`.
pub(crate) fn tmp_dir(common: &Path) -> PathBuf {
    common.join("termpocket").join("tmp")
}

/// `<prefix><16 hex>`.
pub(crate) fn tmp_name(prefix: &str) -> Result<String, SvcError> {
    let tag = random_bytes::<8>().map_err(|e| SvcError::new("E_IO", e))?;
    Ok(format!("{prefix}{}", hex(&tag)))
}

/// Removes leftovers older than an hour from `<common>/termpocket/tmp`.
pub(crate) fn clean_tmp(common: &Path) {
    let Ok(entries) = std::fs::read_dir(tmp_dir(common)) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > TMP_AGE);
        if !old {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn io_err(what: &str, path: &Path, e: &std::io::Error) -> SvcError {
    SvcError::new("E_IO", format!("{what} {} failed: {e}", display(path)))
}

// ---- renames (M4 §5.4) -----------------------------------------------------------------------

/// A working-tree change for the temporary index: `(rel, mode, oid)`; a delete has no oid.
pub(crate) struct IndexChange {
    pub rel: String,
    pub mode: String,
    pub oid: Option<String>,
}

/// Renames git finds between HEAD and the working tree: `(old, new)` pairs. The changes go into a
/// temporary index (`read-tree HEAD`, `update-index --index-info`), never `.git/index`.
pub(crate) fn find_renames(
    repo: &RepoRef,
    changes: &[IndexChange],
) -> Result<Vec<(String, String)>, SvcError> {
    let dir = tmp_dir(&repo.common);
    std::fs::create_dir_all(&dir).map_err(|e| io_err("create", &dir, &e))?;
    let index = dir.join(tmp_name("index-")?);
    let result = renames_with(repo, changes, &index);
    let _ = std::fs::remove_file(&index);
    let mut lock_file = index.clone().into_os_string();
    lock_file.push(".lock");
    let _ = std::fs::remove_file(PathBuf::from(lock_file));
    result
}

fn renames_with(
    repo: &RepoRef,
    changes: &[IndexChange],
    index: &Path,
) -> Result<Vec<(String, String)>, SvcError> {
    let env = [("GIT_INDEX_FILE", index.as_os_str())];
    let top = repo.top.as_path();
    let run = |name: &str, args: &[&str], stdin: Option<&[u8]>| -> Result<Vec<u8>, SvcError> {
        let out = sgit_env(top, args, stdin, LONG, &env)?;
        if out.code != 0 {
            return Err(git_fail(name, &out));
        }
        Ok(out.stdout)
    };
    run("read-tree", &["read-tree", "HEAD"], None)?;
    let zero = zero_oid(&repo.hash);
    let mut info: Vec<u8> = Vec::new();
    for c in changes {
        let line = match &c.oid {
            Some(oid) => format!("{} {oid}\t{}", c.mode, c.rel),
            None => format!("0 {zero}\t{}", c.rel),
        };
        info.extend_from_slice(line.as_bytes());
        info.push(0);
    }
    let args = ["update-index", "-z", "--index-info"];
    run("update-index", &args, Some(&info))?;
    let spec = if repo.sub.is_empty() {
        "."
    } else {
        repo.sub.as_str()
    };
    let mut args = vec!["--literal-pathspecs", "diff", "--cached", "-M", "-z"];
    args.extend(["--name-status", "HEAD", "--", spec]);
    let out = run("diff", &args, None)?;
    Ok(parse_name_status(&out))
}

/// The renames of `diff --name-status -z` (`R<score>\0old\0new\0`; other records skipped).
pub(crate) fn parse_name_status(raw: &[u8]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut fields = raw.split(|b| *b == 0);
    while let Some(status) = fields.next() {
        let status = String::from_utf8_lossy(status);
        if status.is_empty() {
            continue;
        }
        if status.starts_with('R') || status.starts_with('C') {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            if status.starts_with('R') {
                let old = String::from_utf8_lossy(old).into_owned();
                out.push((old, String::from_utf8_lossy(new).into_owned()));
            }
        } else if fields.next().is_none() {
            break;
        }
    }
    out
}

// ---- merge (M4 §6.4) -------------------------------------------------------------------------

/// The three versions of a merge (normalised bytes) and the labels of the two sides.
pub(crate) struct MergeInput<'a> {
    pub mine: &'a [u8],
    pub base: &'a [u8],
    pub theirs: &'a [u8],
    pub mine_name: &'a str,
    pub their_name: &'a str,
}

/// `merge-file -p --diff3`: the merged bytes and the number of conflicts (0 = clean). Temp files
/// live in `<common>/termpocket/tmp/m-<16 hex>/` (outside the work tree).
pub(crate) fn merge_file(
    repo: &RepoRef,
    input: &MergeInput<'_>,
) -> Result<(Vec<u8>, u32), SvcError> {
    let dir = tmp_dir(&repo.common).join(tmp_name("m-")?);
    std::fs::create_dir_all(&dir).map_err(|e| io_err("create", &dir, &e))?;
    let result = merge_in(repo, input, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn merge_in(
    repo: &RepoRef,
    input: &MergeInput<'_>,
    dir: &Path,
) -> Result<(Vec<u8>, u32), SvcError> {
    let files = [
        ("mine", input.mine),
        ("base", input.base),
        ("theirs", input.theirs),
    ];
    let mut paths: Vec<String> = Vec::new();
    for (name, bytes) in files {
        let path = dir.join(name);
        std::fs::write(&path, bytes).map_err(|e| io_err("write", &path, &e))?;
        paths.push(display(&path));
    }
    let mine = clean_label(input.mine_name, "this computer");
    let theirs = clean_label(input.their_name, "other computer");
    let mut args = vec!["merge-file", "-p", "--diff3"];
    args.extend(["-L", mine.as_str(), "-L", "original"]);
    args.extend(["-L", theirs.as_str()]);
    args.extend(paths.iter().map(String::as_str));
    let out = sgit(&repo.top, &args, None, LONG)?;
    match out.code {
        0 => Ok((out.stdout, 0)),
        n @ 1..=127 => Ok((out.stdout, n.unsigned_abs())),
        _ => Err(git_fail("merge-file", &out)),
    }
}

/// A conflict-marker label: no control characters, at most 64 characters.
pub(crate) fn clean_label(name: &str, fallback: &str) -> String {
    let kept: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let kept = kept.trim().to_string();
    if kept.is_empty() {
        return fallback.to_string();
    }
    kept
}

/// A branch-name part from a PC name: lowercase ASCII letters, digits and `-`, at most 32.
pub(crate) fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let trimmed: String = out.trim_matches('-').chars().take(32).collect();
    let trimmed = trimmed.trim_end_matches('-').to_string();
    if trimmed.is_empty() {
        return "pc".to_string();
    }
    trimmed
}

// ---- bundles (M4 §5.7, §6.6) -----------------------------------------------------------------

/// `bundle create <tmp> refs/heads/<branch> ^<base>`, read back (≤ 32 MiB, else E_TOOBIG) and
/// deleted. Never through stdout (git.rs cuts stdout at 64 MiB without a word).
pub(crate) fn bundle_create(
    repo: &RepoRef,
    branch: &str,
    exclude: &str,
) -> Result<Vec<u8>, SvcError> {
    let dir = tmp_dir(&repo.common);
    std::fs::create_dir_all(&dir).map_err(|e| io_err("create", &dir, &e))?;
    let file = dir.join(format!("{}.bundle", tmp_name("b-")?));
    let result = bundle_into(repo, branch, exclude, &file);
    let _ = std::fs::remove_file(&file);
    result
}

fn bundle_into(
    repo: &RepoRef,
    branch: &str,
    exclude: &str,
    file: &Path,
) -> Result<Vec<u8>, SvcError> {
    let target = display(file);
    let tip = format!("refs/heads/{branch}");
    let not = format!("^{exclude}");
    let args = [
        "bundle",
        "create",
        target.as_str(),
        tip.as_str(),
        not.as_str(),
    ];
    sgit_ok(&repo.top, "bundle", &args, None, BUNDLE_TIMEOUT)?;
    let meta = std::fs::metadata(file).map_err(|e| io_err("read", file, &e))?;
    let size = meta.len();
    if size > BUNDLE_CAP {
        let mb = size.div_ceil(1024 * 1024);
        let msg = format!("the commits are too large to upload ({mb} MB; limit 32 MB)");
        return Err(SvcError::new("E_TOOBIG", msg));
    }
    std::fs::read(file).map_err(|e| io_err("read", file, &e))
}

/// Writes a received bundle to a temp file, checks its prerequisites (`bundle verify`) and adds
/// its objects (`bundle unbundle`). `Ok(false)`: a prerequisite commit is missing here.
pub(crate) fn bundle_apply(repo: &RepoRef, bytes: &[u8]) -> Result<bool, SvcError> {
    let dir = tmp_dir(&repo.common);
    std::fs::create_dir_all(&dir).map_err(|e| io_err("create", &dir, &e))?;
    let file = dir.join(format!("{}.bundle", tmp_name("b-")?));
    std::fs::write(&file, bytes).map_err(|e| io_err("write", &file, &e))?;
    let result = unbundle(repo, &file);
    let _ = std::fs::remove_file(&file);
    result
}

fn unbundle(repo: &RepoRef, file: &Path) -> Result<bool, SvcError> {
    let target = display(file);
    let args = ["bundle", "verify", "-q", target.as_str()];
    let verify = sgit(&repo.top, &args, None, LONG)?;
    if verify.code != 0 {
        return Ok(false);
    }
    let args = ["bundle", "unbundle", target.as_str()];
    sgit_ok(&repo.top, "bundle", &args, None, BUNDLE_TIMEOUT)?;
    Ok(true)
}

// ---- tests -----------------------------------------------------------------------------------

/// A new repository `tp-svc-<name>-<pid>` with one commit of `files` (each with its own name as
/// content); `None` when git is missing.
#[cfg(test)]
pub(crate) fn test_repo(name: &str, files: &[&str]) -> Option<PathBuf> {
    if !git::test_git_env() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dunce::canonicalize(&dir).unwrap();
    tgit(&dir, &["init", "-q"]);
    for f in files {
        twrite(&dir, f, format!("{f}\n").as_bytes());
    }
    if !files.is_empty() {
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "first"]);
    }
    Some(dir)
}

/// git in a test repository; must succeed; trimmed stdout.
#[cfg(test)]
pub(crate) fn tgit(dir: &Path, args: &[&str]) -> String {
    let out = git::git_op(dir, args).unwrap();
    assert_eq!(out.code, 0, "git {args:?}: {}", out.stderr);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Writes a test file (parents created).
#[cfg(test)]
pub(crate) fn twrite(dir: &Path, rel: &str, bytes: &[u8]) {
    let path = join_rel(dir, rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The [`RepoLoc`] of a test repository.
#[cfg(test)]
pub(crate) fn test_loc(dir: &Path) -> RepoLoc {
    match git::repo_loc(dir) {
        RepoProbe::Repo(loc) => loc,
        other => panic!("not a repository: {other:?}"),
    }
}

/// A [`RepoRef`] of a test repository without a key (no tags).
#[cfg(test)]
pub(crate) fn test_ref(dir: &Path) -> RepoRef {
    let loc = test_loc(dir);
    let found = scan(&loc.top, &loc.sub).unwrap();
    repo_from(crate::svccore::TEST_MACHINE, &loc, &found.info, None).unwrap()
}

/// A bare remote and a clone with `main` pushed (`push -u`): (bare, clone).
#[cfg(test)]
pub(crate) fn test_pushed(name: &str) -> Option<(PathBuf, PathBuf)> {
    let src = test_repo(&format!("{name}-src"), &["a.txt"])?;
    let bare = src.with_file_name(format!("tp-svc-{name}-bare-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bare);
    let bare_s = bare.to_string_lossy().into_owned();
    tgit(&src, &["init", "-q", "--bare", bare_s.as_str()]);
    tgit(&src, &["remote", "add", "origin", bare_s.as_str()]);
    tgit(&src, &["push", "-q", "-u", "origin", "main"]);
    Some((bare, src))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ls_tree_records() {
        let a = "ce013625030ba8dba906f756967f9e9ca394464a";
        let m = "1111111111111111111111111111111111111111";
        let raw = format!(
            "100644 blob {a}       6\tsrc/a b.txt\x00160000 commit {m}       -\tlib\x00\
             100755 blob {a} 6\tbad\x00junk\x00"
        );
        let items = parse_ls_tree(raw.as_bytes());
        assert_eq!(items.len(), 3, "{items:?}");
        assert_eq!(items[0].path, "src/a b.txt");
        assert_eq!(items[0].size, Some(6));
        assert_eq!(items[0].mode, "100644");
        assert_eq!(items[1].kind, "commit");
        assert_eq!(items[1].size, None);
        assert_eq!(items[2].mode, "100755");
        let Some(dir) = test_repo("ls-tree", &["a.txt", "d/b.txt"]) else {
            return;
        };
        let head = rev_parse(&dir, "HEAD").unwrap().unwrap();
        let items = ls_tree_long(&dir, &head).unwrap();
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "d/b.txt"]);
        assert_eq!(items[0].oid, oid_of_text(&dir, "a.txt\n"));
        assert_eq!(items[0].size, Some(6));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn oid_of_text(dir: &Path, text: &str) -> String {
        hash_bytes(dir, text.as_bytes(), HashMode::Store).unwrap()
    }

    #[test]
    fn sub_folders_slugs_and_labels() {
        assert!(in_sub("", "a/b"));
        assert!(in_sub("src", "src/a.js"));
        assert!(in_sub("src", "src"));
        assert!(!in_sub("src", "srcx/a.js"));
        assert!(!in_sub("src", "a/src/x"));
        assert_eq!(slug("LAPTOP-A"), "laptop-a");
        assert_eq!(slug("My PC (2)!"), "my-pc-2");
        assert_eq!(slug("…"), "pc");
        assert_eq!(slug(&"x".repeat(40)).len(), 32);
        assert_eq!(clean_label("A\nB\u{7}", "f"), "AB");
        assert_eq!(clean_label("  ", "fallback"), "fallback");
        assert_eq!(clean_label(&"n".repeat(80), "f").len(), 64);
        assert_eq!(zero_oid("sha1").len(), 40);
        assert_eq!(zero_oid("sha256").len(), 64);
        assert!(valid_oid(&"a".repeat(40)));
        assert!(!valid_oid(&"A".repeat(40)));
        assert!(!valid_oid("abc"));
    }

    #[test]
    fn remote_urls_from_config() {
        let raw = b"remote.origin.url\nhttps://h/o.git\0remote.fork.url\ngit@h:f.git\0\
                    branch.main.remote\nfork\0branch.dev.remote\norigin\0";
        let url = pick_remote_url(raw, Some("main"));
        assert_eq!(url.as_deref(), Some("git@h:f.git"));
        assert_eq!(
            pick_remote_url(raw, Some("dev")).as_deref(),
            Some("https://h/o.git")
        );
        assert_eq!(
            pick_remote_url(raw, Some("x")).as_deref(),
            Some("https://h/o.git")
        );
        assert_eq!(
            pick_remote_url(raw, None).as_deref(),
            Some("https://h/o.git")
        );
        assert_eq!(pick_remote_url(b"remote.up.url\nu\0", None), None);
        let named = pick_remote(raw, Some("main"));
        let want = ("fork".to_string(), "git@h:f.git".to_string());
        assert_eq!(named, Some(want));
    }

    #[test]
    fn user_names_are_not_shown() {
        let cases = [
            ("https://u:secret@h/o/r.git", "https://h/o/r.git"),
            ("ssh://git@h:22/o/r.git", "ssh://h:22/o/r.git"),
            ("https://h/a@b/r.git", "https://h/a@b/r.git"),
            ("git@h:o/r.git", "git@h:o/r.git"),
            ("/srv/r.git", "/srv/r.git"),
        ];
        for (url, want) in cases {
            assert_eq!(strip_userinfo(url), want, "{url}");
        }
    }

    #[test]
    fn parsers() {
        let raw = b"R086\0old.txt\0new.txt\0M\0a.txt\0C100\0x\0y\0D\0gone\0";
        let pairs = parse_name_status(raw);
        let want = ("old.txt".to_string(), "new.txt".to_string());
        assert_eq!(pairs, vec![want]);
        let batch = b"aaaa blob 3\nabc\nbbbb missing\ncccc blob 0\n\n";
        let parsed = parse_batch(batch).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], ("aaaa".to_string(), b"abc".to_vec()));
        assert_eq!(parsed[1], ("cccc".to_string(), Vec::new()));
        assert!(parse_batch(b"aaaa blob 10\nabc").is_none());
    }

    /// A '/'-separated form of a listed path, whatever the platform.
    fn slashed(p: &Path) -> String {
        display(p).replace('\\', "/")
    }

    #[test]
    fn worktree_listings_in_both_forms() {
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        let zero = "0".repeat(40);
        let lines = format!(
            "worktree E:/projects/app\nHEAD {a}\nbranch refs/heads/main\n\n\
             worktree E:/projects/app/.claude/worktrees/x y\nHEAD {b}\ndetached\n\
             locked reason here\n\nworktree /gone\nHEAD {b}\nbranch refs/heads/old\n\
             prunable gitdir file points to non-existent location\n\nworktree /new\nHEAD {zero}\n\
             branch refs/heads/fresh\nlocked\n\n"
        );
        let z = lines.replace('\n', "\0");
        let crlf = lines.replace('\n', "\r\n");
        for (raw, is_z) in [
            (lines.as_str(), false),
            (z.as_str(), true),
            (crlf.as_str(), false),
        ] {
            let listed = parse_worktree_list(raw.as_bytes(), is_z);
            assert_eq!(listed.len(), 4, "{listed:?}");
            let (main, x, gone, new) = (&listed[0], &listed[1], &listed[2], &listed[3]);
            assert!(main.main && !x.main && !gone.main);
            assert_eq!(slashed(&main.path), "E:/projects/app");
            assert_eq!(main.branch.as_deref(), Some("main"));
            assert_eq!(main.head.as_deref(), Some(a.as_str()));
            assert!(!main.detached && !main.locked);
            assert!(!main.prunable && !main.bare);
            assert_eq!(slashed(&x.path), "E:/projects/app/.claude/worktrees/x y");
            assert!(x.detached && x.locked && x.branch.is_none());
            assert!(gone.prunable && !gone.locked);
            assert_eq!(gone.branch.as_deref(), Some("old"));
            // An unborn HEAD has no oid.
            assert!(new.locked && new.head.is_none());
        }
        // A bare main repository, and a listing without the closing empty field.
        let bare = format!("worktree /srv/r.git\0bare\0\0worktree /w\0HEAD {a}\0detached");
        let listed = parse_worktree_list(bare.as_bytes(), true);
        assert_eq!(listed.len(), 2);
        assert!(listed[0].bare && listed[0].main);
        assert!(listed[1].detached && !listed[1].main);
        let refs: Vec<_> = listed.into_iter().filter_map(branch_ref).collect();
        assert!(refs.is_empty());
        let on_main = Wt {
            path: PathBuf::from("/a"),
            branch: Some("main".to_string()),
            ..Wt::default()
        };
        let want = (PathBuf::from("/a"), "refs/heads/main".to_string());
        assert_eq!(branch_ref(on_main), Some(want));
        assert!(parse_worktree_list(b"", true).is_empty());
    }

    #[test]
    fn blobs_filters_and_attributes() {
        let Some(dir) = test_repo("sgit-blobs", &["a.txt"]) else {
            return;
        };
        let attrs = b"*.txt text eol=crlf\nbig.bin filter=lfs\n";
        twrite(&dir, ".gitattributes", attrs);
        twrite(&dir, "crlf.txt", b"one\r\ntwo\r\n");
        let repo = test_ref(&dir);
        let oids = hash_paths(&dir, &["crlf.txt".to_string()], true).unwrap();
        let lf = hash_bytes(&dir, b"one\ntwo\n", HashMode::Store).unwrap();
        assert_eq!(oids[0], lf, "the normalised blob, as git add stores it");
        let as_path = hash_bytes(&dir, b"one\r\ntwo\r\n", HashMode::AsPath("crlf.txt")).unwrap();
        assert_eq!(as_path, lf);
        let blobs = read_blobs(&dir, &oids).unwrap();
        assert_eq!(blobs[&lf], b"one\ntwo\n");
        let os = os_form(&dir, "crlf.txt", &lf).unwrap();
        assert_eq!(os, b"one\r\ntwo\r\n");
        assert_eq!(read_blob(&dir, &zero_oid("sha1")).unwrap(), None);
        let sizes = blob_sizes(&dir, &[lf.clone(), zero_oid("sha1")]).unwrap();
        assert_eq!(sizes.get(&lf), Some(&8));
        assert_eq!(sizes.len(), 1);
        let names = ["big.bin".to_string(), "a.txt".to_string()];
        let lfs = lfs_paths(&dir, &names).unwrap();
        assert!(lfs.contains("big.bin") && !lfs.contains("a.txt"));
        let local = local_oids(&repo, &["crlf.txt".to_string(), "nope".to_string()]).unwrap();
        assert_eq!(local["crlf.txt"].as_deref(), Some(lf.as_str()));
        assert_eq!(local["nope"], None);
        assert_eq!(repo.hash, "sha1");
        assert_eq!(repo.branch.as_deref(), Some("main"));
        assert!(repo.tags.is_empty(), "no key, no tags");
        assert_eq!(repo.repo_key.len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_file_counts_conflicts() {
        let Some(dir) = test_repo("sgit-merge", &["a.txt"]) else {
            return;
        };
        let repo = test_ref(&dir);
        let base = b"1\n2\n3\n4\n5\n";
        let clean = MergeInput {
            mine: b"1 mine\n2\n3\n4\n5\n",
            base,
            theirs: b"1\n2\n3\n4\n5 theirs\n",
            mine_name: "DESK",
            their_name: "LAPTOP-A",
        };
        let (merged, n) = merge_file(&repo, &clean).unwrap();
        assert_eq!(n, 0);
        assert_eq!(merged, b"1 mine\n2\n3\n4\n5 theirs\n");
        let clash = MergeInput {
            mine: b"1\n2 mine\n3\n4\n5\n",
            theirs: b"1\n2 theirs\n3\n4\n5\n",
            ..clean
        };
        let (merged, n) = merge_file(&repo, &clash).unwrap();
        assert_eq!(n, 1);
        let text = String::from_utf8(merged).unwrap();
        assert!(text.contains("<<<<<<< DESK"), "{text}");
        assert!(text.contains("||||||| original"), "{text}");
        assert!(text.contains(">>>>>>> LAPTOP-A"), "{text}");
        let left = std::fs::read_dir(tmp_dir(&repo.common)).unwrap().count();
        assert_eq!(left, 0, "the temp folder is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktrees_refs_and_counts() {
        let Some(dir) = test_repo("sgit-refs", &["a.txt"]) else {
            return;
        };
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        twrite(&dir, "a.txt", b"two\n");
        tgit(&dir, &["commit", "-q", "-am", "two"]);
        let tip = tgit(&dir, &["rev-parse", "HEAD"]);
        assert!(is_ancestor(&dir, &head, &tip).unwrap());
        assert!(!is_ancestor(&dir, &tip, &head).unwrap());
        assert_eq!(rev_count(&dir, &format!("{head}..{tip}")).unwrap(), 1);
        let base = merge_base(&dir, &head, &tip).unwrap();
        assert_eq!(base.as_deref(), Some(head.as_str()));
        assert_eq!(rev_parse(&dir, "refs/heads/nope").unwrap(), None);
        assert!(ref_format_ok(&dir, "refs/heads/feature/x").unwrap());
        assert!(!ref_format_ok(&dir, "refs/heads/a..b").unwrap());
        let name = "refs/heads/copy";
        let zero = zero_oid("sha1");
        update_ref(&dir, name, &head, &zero).unwrap();
        assert!(update_ref(&dir, name, &tip, &zero).is_err());
        update_ref(&dir, name, &tip, &head).unwrap();
        let copy = rev_parse(&dir, name).unwrap();
        assert_eq!(copy.as_deref(), Some(tip.as_str()));
        delete_ref(&dir, name, &tip).unwrap();
        assert_eq!(rev_parse(&dir, name).unwrap(), None);
        let listed = worktree_branches(&dir).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].1, "refs/heads/main");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
