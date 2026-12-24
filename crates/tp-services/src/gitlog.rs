//! `git.log` and `git.refs`: the commits and refs of a repository for Source Control's Graph
//! section, as VS Code's Source Control Graph shows them. `git.log` takes VS Code's history item
//! reference filter: "Auto" (the current branch, its upstream and its base branch), "All" (every
//! branch, remote branch and tag) or chosen refs. It also answers the refs the graph colours
//! (current, upstream, base) and the merge base of HEAD and its upstream (where the "Incoming
//! Changes" row goes). `git log --topo-order --decorate=full`, argv only.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::git::{self, git_fail, run_git, OnTimeout, RepoLoc, RepoProbe};
use crate::params::{clamp_int, opt_bool, opt_str};
use crate::search::join_rel;
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{display, is_lower_hex};

const LOG_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_LIMIT: i64 = 200;
const MAX_LIMIT: i64 = 2000;
const MAX_SKIP: i64 = 1_000_000;
/// Characters of a subject, a name or an e-mail address kept.
const FIELD_CAP: usize = 500;
/// Refs a filter may name.
const MAX_FILTER_REFS: usize = 100;
/// Refs `git.refs` lists.
const MAX_REFS: usize = 5000;
/// Files `git.commitChanges` lists.
const MAX_CHANGED: usize = 3000;
/// The longest revision a client may name.
const MAX_REV: usize = 256;
/// hash, parents, author name, author e-mail, author time (unix s), refs, subject: unit separators
/// between the fields, a record separator after each commit.
const FORMAT: &str = "--format=%H%x1f%P%x1f%an%x1f%ae%x1f%at%x1f%D%x1f%s%x1e";
/// Full name, object, peeled object (an annotated tag's commit), upstream (local branches),
/// symbolic target (`refs/remotes/origin/HEAD`).
const REFS_FORMAT: &str =
    "--format=%(refname)%1f%(objectname)%1f%(*objectname)%1f%(upstream)%1f%(symref)";
const REF_PREFIXES: [&str; 3] = ["refs/heads/", "refs/remotes/", "refs/tags/"];
/// Reflog subjects VS Code's Git extension reads to find the branch a branch was made from.
const CREATED_FROM: &str = "branch: Created from ";
const MOVING_FROM: &str = "checkout: moving from ";
/// The subjects of reflog entries.
const SUBJECTS: &str = "--format=%gs";
const ORIGIN: &str = "refs/remotes/origin/";
/// The files of one commit against a parent (or the empty tree): renames found, NUL-separated.
const DIFF_TREE: [&str; 6] = [
    "diff-tree",
    "-r",
    "-M",
    "--no-commit-id",
    "-z",
    "--name-status",
];
/// The files changed between two commits.
const DIFF: [&str; 5] = ["diff", "--no-color", "--name-status", "-z", "-M"];

/// A ref shown next to a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogRef {
    /// Full name (`refs/heads/main`, `refs/remotes/origin/main`, `refs/tags/v1`); `HEAD` when
    /// detached.
    pub id: String,
    pub name: String,
    /// `head` (the checked-out branch, or `HEAD` when detached), `branch`, `remote` or `tag`.
    pub kind: &'static str,
}

/// One commit of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogCommit {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author: String,
    pub email: String,
    pub date: i64,
    pub refs: Vec<LogRef>,
}

/// A ref of `git for-each-ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RepoRef {
    /// Full name.
    pub id: String,
    /// The commit it points at (an annotated tag's peeled object).
    pub revision: String,
    /// A local branch's upstream (full name), else "".
    pub upstream: String,
    /// A symbolic ref's target (`refs/remotes/origin/HEAD` → `refs/remotes/origin/main`), else "".
    pub symref: String,
}

impl RepoRef {
    /// A remote's HEAD (`refs/remotes/origin/HEAD` → its default branch).
    fn is_remote_head(&self) -> bool {
        let remote = self.id.starts_with("refs/remotes/") && self.id.ends_with("/HEAD");
        remote && !self.symref.is_empty()
    }

    /// `branch`, `remote` or `tag`.
    fn kind(&self) -> &'static str {
        if self.id.starts_with("refs/remotes/") {
            "remote"
        } else if self.id.starts_with("refs/tags/") {
            "tag"
        } else {
            "branch"
        }
    }
}

/// A ref the graph knows by name: the current branch, its upstream, its base or a chosen one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HistRef {
    pub id: String,
    pub name: String,
    pub revision: String,
}

impl HistRef {
    fn of(r: &RepoRef) -> HistRef {
        HistRef {
            id: r.id.clone(),
            name: short_name(&r.id),
            revision: r.revision.clone(),
        }
    }

    fn value(&self) -> Value {
        json!({"id": self.id, "name": self.name, "revision": self.revision})
    }
}

/// VS Code's history item reference filter.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Filter {
    Auto,
    All,
    Refs(Vec<String>),
}

/// HEAD's ref and the refs VS Code colours: current (blue), upstream (purple), base (orange).
struct Current {
    head: HistRef,
    upstream: Option<HistRef>,
    base: Option<HistRef>,
}

/// `git.log {ws, root?, limit?=200, skip?=0, all?=false, refs?}` → `{root, head, branch, upstream,
/// headRef, upstreamRef, baseRef, mergeBase, filter, refs, commits, more}`.
pub fn log(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    log_in(&w, p)
}

/// `git.refs {ws, root?}` → `{root, refs: [{id, name, kind, revision}], more}`.
pub fn refs(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    refs_in(&w, p)
}

/// `git.commitChanges {ws, root?, hash, base?}` → `{root, hash, base, files: [{path, oldPath?,
/// status}], truncated}`: the files a commit changed (against its first parent), or between `base`
/// and `hash` when given (the Graph's Incoming / Outgoing Changes).
pub fn commit_changes(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    commit_changes_in(&w, p)
}

/// The repository a call is about: `root` when given (as `git.commit`), else that of the first
/// root that is in one.
pub(crate) fn repo_of(w: &Workspace, p: &Value) -> Result<RepoLoc, SvcError> {
    if opt_str(p, "root")?.is_some() {
        return git::pick_repo(w, p, false);
    }
    let mut refused: Option<String> = None;
    for root in &w.roots {
        match git::probe(w, root) {
            RepoProbe::Repo(loc) => return Ok(loc),
            RepoProbe::Refused(msg) => refused = Some(msg),
            RepoProbe::NotARepo => {}
        }
    }
    match refused {
        Some(msg) => Err(git::git_err(msg)),
        None => Err(SvcError::new(
            "E_NOREPO",
            "no Git repository is open in this folder",
        )),
    }
}

/// `all:true` is "All"; `refs` (full names) chosen refs; else "Auto".
fn filter_of(p: &Value) -> Result<Filter, SvcError> {
    if opt_bool(p, "all", false) {
        return Ok(Filter::All);
    }
    let items = match p.get("refs") {
        None | Some(Value::Null) => return Ok(Filter::Auto),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(SvcError::bad_param("refs")),
    };
    if items.len() > MAX_FILTER_REFS {
        return Err(SvcError::bad_param("refs"));
    }
    let mut ids: Vec<String> = Vec::new();
    for item in items {
        match item.as_str() {
            Some(s) if !s.is_empty() => {
                if !ids.iter().any(|id| id == s) {
                    ids.push(s.to_string());
                }
            }
            _ => return Err(SvcError::bad_param("refs")),
        }
    }
    if ids.is_empty() {
        return Ok(Filter::Auto);
    }
    Ok(Filter::Refs(ids))
}

pub(crate) fn log_in(w: &Workspace, p: &Value) -> SvcResult {
    let limit = clamp_int(p, "limit", 1, MAX_LIMIT, DEFAULT_LIMIT);
    let skip = clamp_int(p, "skip", 0, MAX_SKIP, 0);
    let filter = filter_of(p)?;
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let head = head_commit(top)?;
    let branch = current_branch(top)?;
    let mut result = json!({
        "root": display(top), "head": head, "branch": branch, "upstream": null,
        "headRef": null, "upstreamRef": null, "baseRef": null, "mergeBase": null,
        "filter": "auto", "refs": [], "commits": [], "more": false,
    });
    // No commit yet: nothing to show (and `git log` would fail on HEAD).
    let Some(head) = head else {
        return Ok(result);
    };
    let all_refs = list_refs(top)?;
    let current = current_refs(top, &all_refs, &head, branch.as_deref())?;
    let common = match &current.upstream {
        Some(u) => merge_base(top, &head, &u.revision)?,
        None => None,
    };
    let auto: Vec<HistRef> = [
        Some(current.head.clone()),
        current.upstream.clone(),
        current.base.clone(),
    ]
    .into_iter()
    .flatten()
    .collect();
    let picked: Vec<HistRef> = match &filter {
        Filter::Refs(ids) => ids
            .iter()
            .filter_map(|id| find_ref(&all_refs, id))
            .map(HistRef::of)
            .collect(),
        _ => Vec::new(),
    };
    // Chosen refs that are all gone: back to "Auto" (as VS Code resets its filter).
    let (mode, shown) = match filter {
        Filter::All => (json!("all"), Vec::new()),
        Filter::Refs(_) if !picked.is_empty() => {
            let ids: Vec<String> = picked.iter().map(|r| r.id.clone()).collect();
            (json!(ids), picked)
        }
        _ => (json!("auto"), auto),
    };

    let count = format!("--max-count={}", limit + 1);
    let skip_arg = format!("--skip={skip}");
    let mut args: Vec<&str> = vec![
        "-c",
        "log.showSignature=false",
        "log",
        "--topo-order",
        "--decorate=full",
        FORMAT,
        count.as_str(),
        skip_arg.as_str(),
    ];
    if mode == "all" {
        args.extend(["--branches", "--remotes", "--tags", "HEAD"]);
    } else {
        // Commits (checked hashes), never names: a ref is read once, by for-each-ref.
        let mut revs: Vec<&str> = Vec::new();
        for r in &shown {
            if is_hash(&r.revision) && !revs.contains(&r.revision.as_str()) {
                revs.push(r.revision.as_str());
            }
        }
        args.extend(revs);
    }
    // Revisions only: a file named like a branch must not turn into a path.
    args.push("--");
    let out = run_git(top, &args, None, LOG_TIMEOUT, OnTimeout::Kill)?;
    if out.code != 0 {
        return Err(git_fail("log", &out));
    }
    let mut commits = parse_log(&String::from_utf8_lossy(&out.stdout));
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    let more = commits.len() > wanted;
    commits.truncate(wanted);
    let list: Vec<Value> = commits.iter().map(commit_value).collect();
    let shown_values: Vec<Value> = shown.iter().map(HistRef::value).collect();
    let upstream_name = current.upstream.as_ref().map(|u| u.name.clone());
    if let Some(obj) = result.as_object_mut() {
        obj.insert("upstream".to_string(), json!(upstream_name));
        obj.insert("headRef".to_string(), current.head.value());
        let up = opt_value(&current.upstream);
        obj.insert("upstreamRef".to_string(), up);
        obj.insert("baseRef".to_string(), opt_value(&current.base));
        obj.insert("mergeBase".to_string(), json!(common));
        obj.insert("filter".to_string(), mode);
        obj.insert("refs".to_string(), Value::Array(shown_values));
        obj.insert("commits".to_string(), Value::Array(list));
        obj.insert("more".to_string(), Value::Bool(more));
    }
    Ok(result)
}

/// Every branch, remote branch and tag for the Graph's reference picker, in VS Code's order
/// (branches, remote branches, tags; each by name). A remote's HEAD is left out.
pub(crate) fn refs_in(w: &Workspace, p: &Value) -> SvcResult {
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let all = list_refs(top)?;
    let mut list: Vec<&RepoRef> = all.iter().filter(|r| r.symref.is_empty()).collect();
    list.sort_by_key(|r| kind_order(r.kind()));
    let more = list.len() > MAX_REFS;
    list.truncate(MAX_REFS);
    let values: Vec<Value> = list.iter().copied().map(repo_ref_value).collect();
    Ok(json!({"root": display(top), "refs": values, "more": more}))
}

fn kind_order(kind: &str) -> u8 {
    match kind {
        "branch" => 0,
        "remote" => 1,
        _ => 2,
    }
}

fn repo_ref_value(r: &RepoRef) -> Value {
    json!({"id": r.id, "name": short_name(&r.id), "kind": r.kind(), "revision": r.revision})
}

fn opt_value(r: &Option<HistRef>) -> Value {
    r.as_ref().map_or(Value::Null, HistRef::value)
}

fn commit_value(c: &LogCommit) -> Value {
    let refs: Vec<Value> = c.refs.iter().map(ref_value).collect();
    json!({
        "hash": c.hash, "parents": c.parents, "subject": c.subject, "author": c.author,
        "email": c.email, "date": c.date, "refs": refs,
    })
}

fn ref_value(r: &LogRef) -> Value {
    json!({"id": r.id, "name": r.name, "kind": r.kind})
}

/// The commit HEAD points at, or `None` before the first commit.
fn head_commit(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git::git_op(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ok = out.code == 0 && is_hash(&text);
    Ok(ok.then_some(text))
}

/// The checked-out branch, or `None` when HEAD is detached.
pub(crate) fn current_branch(top: &Path) -> Result<Option<String>, SvcError> {
    let out = git::git_op(top, &["symbolic-ref", "--short", "-q", "HEAD"])?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let ok = out.code == 0 && !name.is_empty() && !name.starts_with('-');
    Ok(ok.then_some(name))
}

/// The branches, remote branches and tags (`git for-each-ref`, by name).
pub(crate) fn list_refs(top: &Path) -> Result<Vec<RepoRef>, SvcError> {
    let args = [
        "for-each-ref",
        REFS_FORMAT,
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ];
    let out = git::git_op(top, &args)?;
    if out.code != 0 {
        return Err(git_fail("for-each-ref", &out));
    }
    Ok(parse_ref_list(&String::from_utf8_lossy(&out.stdout)))
}

/// The lines of `git for-each-ref` with [`REFS_FORMAT`]; malformed lines are skipped.
pub(crate) fn parse_ref_list(text: &str) -> Vec<RepoRef> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let fields: Vec<&str> = line.split('\u{1f}').collect();
        let [id, object, peeled, upstream, symref] = fields.as_slice() else {
            continue;
        };
        let known = REF_PREFIXES.iter().any(|p| id.starts_with(p));
        if !known || !is_hash(object) {
            continue;
        }
        let revision = if is_hash(peeled) { peeled } else { object };
        out.push(RepoRef {
            id: (*id).to_string(),
            revision: (*revision).to_string(),
            upstream: (*upstream).to_string(),
            symref: (*symref).to_string(),
        });
    }
    out
}

fn find_ref<'a>(refs: &'a [RepoRef], id: &str) -> Option<&'a RepoRef> {
    if id.is_empty() {
        return None;
    }
    refs.iter().find(|r| r.id == id)
}

/// HEAD's ref (its branch, or the commit when detached), the branch's upstream when it exists
/// here, and its base when that is another remote branch (VS Code's Git extension).
fn current_refs(
    top: &Path,
    refs: &[RepoRef],
    head: &str,
    branch: Option<&str>,
) -> Result<Current, SvcError> {
    let Some(branch) = branch else {
        let head = HistRef {
            id: head.to_string(),
            name: head.to_string(),
            revision: head.to_string(),
        };
        return Ok(Current {
            head,
            upstream: None,
            base: None,
        });
    };
    let id = format!("refs/heads/{branch}");
    let local = find_ref(refs, &id);
    let head = HistRef {
        id,
        name: branch.to_string(),
        revision: head.to_string(),
    };
    let upstream = local
        .and_then(|l| find_ref(refs, &l.upstream))
        .map(HistRef::of);
    let base = base_ref(top, refs, branch)?
        .filter(|b| upstream.as_ref().is_none_or(|u| u.id != b.id))
        .map(HistRef::of);
    Ok(Current {
        head,
        upstream,
        base,
    })
}

/// The remote branch a branch was made from, as VS Code's Git extension finds it:
/// `branch.<name>.vscode-merge-base`, the reflog ("branch: Created from …"), else the default
/// branch of the default remote (what `refs/remotes/origin/HEAD` points at). Read only: VS Code
/// also saves what it finds in the config.
fn base_ref<'a>(
    top: &Path,
    refs: &'a [RepoRef],
    branch: &str,
) -> Result<Option<&'a RepoRef>, SvcError> {
    let key = format!("branch.{branch}.vscode-merge-base");
    let out = git::git_op(top, &["config", "--get", key.as_str()])?;
    let saved = if out.code == 0 {
        remote_branch(refs, &first_line(&out.stdout))
    } else {
        None
    };
    if saved.is_some() {
        return Ok(saved);
    }
    let from = created_from(top, branch)?;
    let made = from.and_then(|name| upstream_branch(refs, &name));
    if made.is_some() {
        return Ok(made);
    }
    Ok(default_branch(refs))
}

/// The branch the reflog says `branch` was made from: "branch: Created from <name>" (its only
/// such entry), or when it was made from HEAD, the branch HEAD first moved from to it
/// ("checkout: moving from <name> to <branch>").
fn created_from(top: &Path, branch: &str) -> Result<Option<String>, SvcError> {
    let full = format!("refs/heads/{branch}");
    let lines = reflog(top, &full, CREATED_FROM)?;
    let [line] = lines.as_slice() else {
        return Ok(None);
    };
    let name = line.strip_prefix(CREATED_FROM).unwrap_or_default().trim();
    if name.is_empty() {
        return Ok(None);
    }
    if name != "HEAD" {
        return Ok(Some(name.to_string()));
    }
    let suffix = format!(" to {branch}");
    let moves = reflog(top, "HEAD", MOVING_FROM)?;
    // Newest first: the last one is the first move to the branch.
    let first = moves.iter().rev().find(|l| l.ends_with(suffix.as_str()));
    let from = first
        .and_then(|l| l.strip_prefix(MOVING_FROM))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_string);
    Ok(from)
}

/// The reflog subjects of `rev` (newest first) that start with `text`; none without a reflog.
fn reflog(top: &Path, rev: &str, text: &str) -> Result<Vec<String>, SvcError> {
    let grep = format!("--grep-reflog={text}");
    let args = ["log", "-g", "-F", grep.as_str(), SUBJECTS, rev, "--"];
    let out = git::git_op(top, &args)?;
    if out.code != 0 {
        return Ok(Vec::new());
    }
    let subjects = String::from_utf8_lossy(&out.stdout);
    let list = subjects
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with(text))
        .map(str::to_string)
        .collect();
    Ok(list)
}

/// A branch named in the reflog, as VS Code takes it: a remote branch itself, a local branch's
/// upstream when that is a remote branch.
fn upstream_branch<'a>(refs: &'a [RepoRef], name: &str) -> Option<&'a RepoRef> {
    if let Some(local) = find_ref(refs, &format!("refs/heads/{name}")) {
        let up = find_ref(refs, &local.upstream);
        return up.filter(|r| r.id.starts_with("refs/remotes/"));
    }
    remote_branch(refs, name)
}

/// `origin/main` (or `refs/remotes/origin/main`) when it is a remote branch here.
fn remote_branch<'a>(refs: &'a [RepoRef], name: &str) -> Option<&'a RepoRef> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    let id = if name.starts_with("refs/remotes/") {
        name.to_string()
    } else {
        format!("refs/remotes/{name}")
    };
    find_ref(refs, &id).filter(|r| r.symref.is_empty())
}

/// The default branch of the default remote (`origin`, else the first one): its HEAD's target.
fn default_branch(refs: &[RepoRef]) -> Option<&RepoRef> {
    let has_origin = refs.iter().any(|r| r.id.starts_with(ORIGIN));
    let head = if has_origin {
        find_ref(refs, "refs/remotes/origin/HEAD")
    } else {
        refs.iter().find(|r| r.is_remote_head())
    };
    let target = head.and_then(|h| find_ref(refs, &h.symref))?;
    let remote = target.id.starts_with("refs/remotes/") && target.symref.is_empty();
    remote.then_some(target)
}

/// `git merge-base a b`: the best common ancestor.
fn merge_base(top: &Path, a: &str, b: &str) -> Result<Option<String>, SvcError> {
    if a == b {
        return Ok(Some(a.to_string()));
    }
    let out = git::git_op(top, &["merge-base", a, b])?;
    let text = first_line(&out.stdout);
    let ok = out.code == 0 && is_hash(&text);
    Ok(ok.then_some(text))
}

fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.lines().next().unwrap_or_default().trim().to_string()
}

/// `refs/remotes/origin/main` → `origin/main`; `refs/heads/x` → `x`; `refs/tags/v1` → `v1`.
fn short_name(full: &str) -> String {
    for prefix in REF_PREFIXES {
        if let Some(rest) = full.strip_prefix(prefix) {
            return rest.to_string();
        }
    }
    full.to_string()
}

pub(crate) fn is_hash(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(is_lower_hex)
}

fn cap(text: &str) -> String {
    text.chars().take(FIELD_CAP).collect()
}

/// The commits of `git log` with [`FORMAT`]; malformed records are skipped.
pub(crate) fn parse_log(text: &str) -> Vec<LogCommit> {
    let mut out = Vec::new();
    for record in text.split('\u{1e}') {
        let record = record.trim_start_matches(['\n', '\r']);
        if record.is_empty() {
            continue;
        }
        let fields: Vec<&str> = record.splitn(7, '\u{1f}').collect();
        let [hash, parents, author, email, date, refs, subject] = fields.as_slice() else {
            continue;
        };
        if !is_hash(hash) {
            continue;
        }
        let parents: Vec<String> = parents
            .split_whitespace()
            .filter(|p| is_hash(p))
            .map(str::to_string)
            .collect();
        out.push(LogCommit {
            hash: (*hash).to_string(),
            parents,
            subject: cap(subject.trim_end_matches(['\n', '\r'])),
            author: cap(author),
            email: cap(email),
            date: date.trim().parse().unwrap_or(0),
            refs: parse_refs(refs),
        });
    }
    out
}

/// The refs of `%D` with `--decorate=full`: "HEAD -> refs/heads/main, refs/remotes/origin/main,
/// tag: refs/tags/v1". A remote's HEAD, the stash and notes are left out.
pub(crate) fn parse_refs(text: &str) -> Vec<LogRef> {
    let mut out = Vec::new();
    let mut add = |id: &str, prefix: &str, kind: &'static str| {
        let name = id.strip_prefix(prefix).unwrap_or(id);
        if !name.is_empty() {
            out.push(LogRef {
                id: cap(id),
                name: cap(name),
                kind,
            });
        }
    };
    for part in text.split(", ") {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(rest) = part.strip_prefix("HEAD -> ") {
            add(rest, "refs/heads/", "head");
        } else if part == "HEAD" {
            add("HEAD", "", "head");
        } else if let Some(tag) = part.strip_prefix("tag: ") {
            add(tag, "refs/tags/", "tag");
        } else if part.starts_with("refs/heads/") {
            add(part, "refs/heads/", "branch");
        } else if part.starts_with("refs/remotes/") && !part.ends_with("/HEAD") {
            add(part, "refs/remotes/", "remote");
        }
    }
    out
}

/// A file a commit changed (`--name-status -z`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedFile {
    /// `A`, `M`, `D`, `R`, `C` or `T`.
    pub status: char,
    /// Repository-relative, '/'-joined: the new name of a rename or a copy.
    pub path: String,
    /// The old name of a rename or a copy.
    pub old_path: Option<String>,
}

/// Read only. The commit and `base` are resolved to checked hashes first: nothing a client sends
/// reaches git's command line as an option, a range or a path.
pub(crate) fn commit_changes_in(w: &Workspace, p: &Value) -> SvcResult {
    let Some(hash) = rev_param(p, "hash")? else {
        return Err(SvcError::bad_param("hash"));
    };
    let base = rev_param(p, "base")?;
    git::require_git()?;
    let loc = repo_of(w, p)?;
    let top = loc.top.as_path();
    let commit = resolve_commit(top, hash)?;
    let from = match base {
        Some(base) => Some(resolve_commit(top, base)?),
        None => first_parent(top, &commit)?,
    };
    let mut args: Vec<&str> = Vec::new();
    if base.is_some() {
        args.extend(DIFF);
    } else {
        args.extend(DIFF_TREE);
    }
    match from.as_deref() {
        Some(from) => args.push(from),
        // The root commit: against the empty tree.
        None => args.push("--root"),
    }
    args.extend([commit.as_str(), "--"]);
    let out = run_git(top, &args, None, LOG_TIMEOUT, OnTimeout::Kill)?;
    if out.code != 0 {
        return Err(git_fail("diff", &out));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let (files, truncated) = parse_name_status(&text, MAX_CHANGED);
    let list: Vec<Value> = files.iter().map(|f| changed_value(top, f)).collect();
    Ok(json!({
        "root": display(top), "hash": commit, "base": from, "files": list,
        "truncated": truncated,
    }))
}

/// A revision a client names: a commit hash, a branch, a tag or `HEAD`, with `^` / `~` suffixes.
/// Never an option (`-…`), a range (`a..b`), a path (`rev:path`) or a reflog entry (`@{…}`).
fn valid_rev(rev: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "_./~^-".contains(c);
    let shape = !rev.starts_with(['-', '.', '/']) && !rev.contains("..");
    !rev.is_empty() && rev.len() <= MAX_REV && shape && rev.chars().all(allowed)
}

/// `key` as a revision (`None` when absent); `E_BADPARAM` when it is not one.
fn rev_param<'a>(p: &'a Value, key: &str) -> Result<Option<&'a str>, SvcError> {
    match opt_str(p, key)? {
        None => Ok(None),
        Some(rev) if valid_rev(rev) => Ok(Some(rev)),
        Some(rev) => {
            let msg = format!("invalid ref: {}", cap(rev));
            Err(SvcError::new("E_BADPARAM", msg))
        }
    }
}

/// The commit `rev` names (its full hash); `E_NOTFOUND` when there is none.
fn resolve_commit(top: &Path, rev: &str) -> Result<String, SvcError> {
    let spec = format!("{rev}^{{commit}}");
    let out = git::git_op(top, &["rev-parse", "-q", "--verify", spec.as_str()])?;
    let text = first_line(&out.stdout);
    if out.code == 0 && is_hash(&text) {
        return Ok(text);
    }
    let msg = format!("unknown commit: {rev}");
    Err(SvcError::new("E_NOTFOUND", msg))
}

/// The first parent of `commit` (VS Code shows a merge against it); `None` for a root commit.
fn first_parent(top: &Path, commit: &str) -> Result<Option<String>, SvcError> {
    let spec = format!("{commit}^1^{{commit}}");
    let out = git::git_op(top, &["rev-parse", "-q", "--verify", spec.as_str()])?;
    let text = first_line(&out.stdout);
    let ok = out.code == 0 && is_hash(&text);
    Ok(ok.then_some(text))
}

fn changed_value(top: &Path, f: &ChangedFile) -> Value {
    let path = display(&join_rel(top, &f.path));
    let mut v = json!({"path": path, "status": f.status.to_string()});
    if let Some(old) = &f.old_path {
        let old = display(&join_rel(top, old));
        set_field(&mut v, "oldPath", Value::from(old));
    }
    v
}

/// The records of `--name-status -z`: a status (`M`, `A`, `D`, `T`, `R100`, `C075`…), then its
/// path, or for a rename or a copy the old path and the new one. At most `max` files; the flag
/// says that there were more. Another status (`U`, `X`) reads as `M`.
pub(crate) fn parse_name_status(text: &str, max: usize) -> (Vec<ChangedFile>, bool) {
    let mut out: Vec<ChangedFile> = Vec::new();
    let mut fields = text.split('\0');
    while let Some(code) = fields.next() {
        let Some(letter) = code.trim().chars().next() else {
            continue;
        };
        let Some(first) = fields.next() else {
            break;
        };
        let pair = matches!(letter, 'R' | 'C');
        let second = if pair { fields.next() } else { None };
        if first.is_empty() || (pair && second.is_none_or(str::is_empty)) {
            continue;
        }
        if out.len() == max {
            return (out, true);
        }
        let status = match letter {
            'A' | 'D' | 'R' | 'C' | 'T' => letter,
            _ => 'M',
        };
        let (path, old_path) = match second {
            Some(new) => (new.to_string(), Some(first.to_string())),
            None => (first.to_string(), None),
        };
        out.push(ChangedFile {
            status,
            path,
            old_path,
        });
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::test_workspace;
    use crate::git::{git_op, test_git_env};
    use crate::search::rel_after;
    use std::path::PathBuf;

    const H1: &str = "1111111111111111111111111111111111111111";
    const H2: &str = "2222222222222222222222222222222222222222";
    const H3: &str = "3333333333333333333333333333333333333333";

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

    fn refs(list: &[(&str, &str, &'static str)]) -> Vec<LogRef> {
        let mut out = Vec::new();
        for &(id, name, kind) in list {
            let id = id.to_string();
            let name = name.to_string();
            out.push(LogRef { id, name, kind });
        }
        out
    }

    fn subjects(r: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for c in r["commits"].as_array().unwrap() {
            out.push(c["subject"].as_str().unwrap().to_string());
        }
        out
    }

    fn commit_of<'a>(r: &'a Value, subject: &str) -> &'a Value {
        let list = r["commits"].as_array().unwrap();
        list.iter().find(|c| c["subject"] == subject).unwrap()
    }

    fn ids(r: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for item in r["refs"].as_array().unwrap() {
            out.push(item["id"].as_str().unwrap().to_string());
        }
        out
    }

    #[test]
    fn refs_of_a_decoration() {
        let text = "HEAD -> refs/heads/main, refs/remotes/origin/main, refs/remotes/origin/HEAD, \
                    tag: refs/tags/v1.0, refs/heads/side, refs/stash";
        let expected = refs(&[
            ("refs/heads/main", "main", "head"),
            ("refs/remotes/origin/main", "origin/main", "remote"),
            ("refs/tags/v1.0", "v1.0", "tag"),
            ("refs/heads/side", "side", "branch"),
        ]);
        assert_eq!(parse_refs(text), expected);
        let x = ("refs/heads/x", "x", "branch");
        let detached = refs(&[("HEAD", "HEAD", "head"), x]);
        assert_eq!(parse_refs("HEAD, refs/heads/x"), detached);
        assert!(parse_refs("").is_empty());
        assert_eq!(short_name("refs/remotes/origin/main"), "origin/main");
        assert_eq!(short_name("refs/heads/dev"), "dev");
        assert_eq!(short_name("refs/tags/v2"), "v2");
        assert_eq!(short_name("HEAD"), "HEAD");
    }

    #[test]
    fn records_of_a_log() {
        let text = format!(
            "{H3}\u{1f}{H2} {H1}\u{1f}Ann\u{1f}ann@example.com\u{1f}1700000000\u{1f}\
             HEAD -> refs/heads/main\u{1f}Merge side\u{1e}\n\
             {H2}\u{1f}\u{1f}Bob\u{1f}bob@example.com\u{1f}1690000000\u{1f}\u{1f}\
             first: a, b\u{1e}\n\
             not a commit\u{1e}\n"
        );
        let list = parse_log(&text);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].hash, H3);
        assert_eq!(list[0].parents, vec![H2.to_string(), H1.to_string()]);
        assert_eq!(list[0].author, "Ann");
        assert_eq!(list[0].email, "ann@example.com");
        assert_eq!(list[0].date, 1_700_000_000);
        assert_eq!(list[0].refs, refs(&[("refs/heads/main", "main", "head")]));
        assert_eq!(list[1].subject, "first: a, b");
        assert!(list[1].parents.is_empty());
        assert!(list[1].refs.is_empty());
        assert!(is_hash(H1));
        assert!(!is_hash("HEAD"));
    }

    #[test]
    fn lines_of_for_each_ref() {
        let text = format!(
            "refs/heads/main\u{1f}{H1}\u{1f}\u{1f}refs/remotes/origin/main\u{1f}\n\
             refs/remotes/origin/HEAD\u{1f}{H1}\u{1f}\u{1f}\u{1f}refs/remotes/origin/main\r\n\
             refs/tags/v1\u{1f}{H2}\u{1f}{H3}\u{1f}\u{1f}\n\
             refs/stash\u{1f}{H1}\u{1f}\u{1f}\u{1f}\n\
             refs/heads/bad\u{1f}nothex\u{1f}\u{1f}\u{1f}\n\
             short line\n"
        );
        let list = parse_ref_list(&text);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].id, "refs/heads/main");
        assert_eq!(list[0].upstream, "refs/remotes/origin/main");
        assert_eq!(list[0].kind(), "branch");
        assert_eq!(list[1].symref, "refs/remotes/origin/main");
        assert_eq!(list[1].kind(), "remote");
        // An annotated tag: its commit.
        assert_eq!(list[2].revision, H3);
        assert_eq!(list[2].kind(), "tag");
        // origin/HEAD points at a branch that is not here.
        assert_eq!(default_branch(&list), None);
    }

    /// "status path" (renames: "status old -> new") of `parse_name_status`.
    fn named(list: &[ChangedFile]) -> Vec<String> {
        let mut out = Vec::new();
        for f in list {
            let line = match &f.old_path {
                Some(old) => format!("{} {old} -> {}", f.status, f.path),
                None => format!("{} {}", f.status, f.path),
            };
            out.push(line);
        }
        out
    }

    /// The same of a `git.commitChanges` answer, paths relative to `dir`, sorted.
    fn changed_of(r: &Value, dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for f in r["files"].as_array().unwrap() {
            let status = f["status"].as_str().unwrap();
            let path = rel_after(Path::new(f["path"].as_str().unwrap()), dir);
            let line = match f["oldPath"].as_str() {
                Some(old) => format!("{status} {} -> {path}", rel_after(Path::new(old), dir)),
                None => format!("{status} {path}"),
            };
            out.push(line);
        }
        out.sort();
        out
    }

    #[test]
    fn records_of_name_status() {
        let text = "M\0src/a.rs\0R087\0old name.txt\0new name.txt\0A\0dir/b\0\
                    C100\0x\0y\0D\0gone\0T\0link\0U\0odd\0";
        let (list, more) = parse_name_status(text, 100);
        assert!(!more);
        let want = [
            "M src/a.rs",
            "R old name.txt -> new name.txt",
            "A dir/b",
            "C x -> y",
            "D gone",
            "T link",
            "M odd",
        ];
        assert_eq!(named(&list), want);
        assert_eq!(list[1].old_path.as_deref(), Some("old name.txt"));
        // Exactly the cap: not truncated; one more: truncated.
        let (again, more) = parse_name_status(text, 7);
        assert!(!more);
        assert_eq!(again, list);
        let (cut, more) = parse_name_status(text, 2);
        assert!(more);
        let want = ["M src/a.rs", "R old name.txt -> new name.txt"];
        assert_eq!(named(&cut), want);
        // Empty or cut short: nothing made up.
        assert_eq!(parse_name_status("", 10), (Vec::new(), false));
        assert!(parse_name_status("R100\0only-old\0", 10).0.is_empty());
        assert!(parse_name_status("M\0", 10).0.is_empty());
    }

    #[test]
    fn revisions_a_client_may_name() {
        let good = [
            H1,
            "HEAD",
            "HEAD~2",
            "main",
            "origin/feat-x",
            "v1.0",
            "abc123^",
        ];
        for rev in good {
            assert!(valid_rev(rev), "{rev}");
        }
        let bad = [
            "",
            "-x",
            "--output=/tmp/x",
            "a..b",
            "a...b",
            "HEAD:src/a.rs",
            "@{-1}",
            ".hidden",
            "/abs",
            "a b",
        ];
        for rev in bad {
            assert!(!valid_rev(rev), "{rev}");
        }
        assert!(!valid_rev(&"a".repeat(MAX_REV + 1)));
        assert_eq!(rev_param(&json!({}), "base").unwrap(), None);
        let e = rev_param(&json!({"hash": "-x"}), "hash").unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(rev_param(&json!({"hash": 5}), "hash").is_err());
    }

    #[test]
    fn the_changes_of_a_commit() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("gitlog-changes");
        let w = test_workspace(vec![dir.clone()]);
        git(&dir, &["init", "-q"]);
        let text = "one\ntwo\nthree\nfour\nfive\nsix\n";
        std::fs::write(dir.join("keep.txt"), text).unwrap();
        let root = commit(&dir, "a.txt", "first");
        // Modified, added and renamed; then deleted and added.
        std::fs::write(dir.join("a.txt"), "changed\n").unwrap();
        git(&dir, &["mv", "keep.txt", "kept.txt"]);
        let second = commit(&dir, "b.txt", "second");
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        let third = commit(&dir, "c.txt", "third");

        // The root commit: against the empty tree.
        let r = commit_changes_in(&w, &json!({"hash": root})).unwrap();
        assert_eq!(r["root"], display(&dir));
        assert_eq!(r["hash"], root);
        assert_eq!(r["base"], Value::Null);
        assert_eq!(r["truncated"], false);
        assert_eq!(changed_of(&r, &dir), ["A a.txt", "A keep.txt"]);

        // A short hash names the commit too; the base is its parent.
        let p = json!({"hash": &second[..12]});
        let r = commit_changes_in(&w, &p).unwrap();
        assert_eq!(r["hash"], second);
        assert_eq!(r["base"], root);
        let want = ["A b.txt", "M a.txt", "R keep.txt -> kept.txt"];
        assert_eq!(changed_of(&r, &dir), want);
        let r = commit_changes_in(&w, &json!({"hash": third})).unwrap();
        assert_eq!(changed_of(&r, &dir), ["A c.txt", "D b.txt"]);

        // Between two commits (Incoming / Outgoing Changes).
        let p = json!({"hash": third, "base": root});
        let r = commit_changes_in(&w, &p).unwrap();
        assert_eq!(r["base"], root);
        let want = ["A c.txt", "M a.txt", "R keep.txt -> kept.txt"];
        assert_eq!(changed_of(&r, &dir), want);

        // A merge: against its first parent.
        git(&dir, &["checkout", "-q", "-b", "side"]);
        commit(&dir, "d.txt", "side");
        git(&dir, &["checkout", "-q", "main"]);
        let mine = commit(&dir, "e.txt", "mine");
        git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let merge = git(&dir, &["rev-parse", "HEAD"]);
        let r = commit_changes_in(&w, &json!({"hash": merge})).unwrap();
        assert_eq!(r["base"], mine);
        assert_eq!(changed_of(&r, &dir), ["A d.txt"]);

        // Never an option, a range or a path; an unknown commit is not found.
        let p = json!({"hash": "--output=x"});
        assert_eq!(commit_changes_in(&w, &p).unwrap_err().code, "E_BADPARAM");
        let p = json!({"hash": third, "base": "a..b"});
        assert_eq!(commit_changes_in(&w, &p).unwrap_err().code, "E_BADPARAM");
        let p = json!({"hash": "HEAD:a.txt"});
        assert_eq!(commit_changes_in(&w, &p).unwrap_err().code, "E_BADPARAM");
        let p = json!({});
        assert_eq!(commit_changes_in(&w, &p).unwrap_err().code, "E_BADPARAM");
        let p = json!({"hash": "0123456789012345678901234567890123456789"});
        assert_eq!(commit_changes_in(&w, &p).unwrap_err().code, "E_NOTFOUND");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters() {
        assert_eq!(filter_of(&json!({})).unwrap(), Filter::Auto);
        assert_eq!(filter_of(&json!({"refs": []})).unwrap(), Filter::Auto);
        assert_eq!(filter_of(&json!({"refs": null})).unwrap(), Filter::Auto);
        let p = json!({"all": true, "refs": ["refs/heads/x"]});
        assert_eq!(filter_of(&p).unwrap(), Filter::All);
        let p = json!({"refs": ["refs/heads/x", "refs/heads/x", "refs/tags/v"]});
        let want = vec!["refs/heads/x".to_string(), "refs/tags/v".to_string()];
        assert_eq!(filter_of(&p).unwrap(), Filter::Refs(want));
        assert!(filter_of(&json!({"refs": "refs/heads/x"})).is_err());
        assert!(filter_of(&json!({"refs": [""]})).is_err());
        assert!(filter_of(&json!({"refs": [5]})).is_err());
    }

    #[test]
    fn the_log_of_a_repository() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("gitlog");
        let w = test_workspace(vec![dir.clone()]);
        git(&dir, &["init", "-q"]);
        // No commit yet: an empty list.
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["commits"], json!([]));
        assert_eq!(r["head"], Value::Null);
        assert_eq!(r["headRef"], Value::Null);
        assert_eq!(r["branch"], "main");

        let one = commit(&dir, "a.txt", "one");
        git(&dir, &["tag", "v1"]);
        git(&dir, &["checkout", "-q", "-b", "side"]);
        let two = commit(&dir, "b.txt", "two");
        git(&dir, &["checkout", "-q", "main"]);
        let three = commit(&dir, "c.txt", "three");
        git(&dir, &["merge", "-q", "--no-ff", "-m", "merge", "side"]);
        let merge = git(&dir, &["rev-parse", "HEAD"]);
        // A branch HEAD does not reach.
        git(&dir, &["checkout", "-q", "-b", "other", one.as_str()]);
        commit(&dir, "d.txt", "four");
        git(&dir, &["checkout", "-q", "main"]);

        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["root"], display(&dir));
        assert_eq!(r["head"], merge);
        assert_eq!(r["upstream"], Value::Null);
        assert_eq!(r["upstreamRef"], Value::Null);
        assert_eq!(r["baseRef"], Value::Null);
        assert_eq!(r["mergeBase"], Value::Null);
        assert_eq!(r["filter"], "auto");
        let head_ref = json!({"id": "refs/heads/main", "name": "main", "revision": merge});
        assert_eq!(r["headRef"], head_ref);
        assert_eq!(r["refs"], json!([head_ref]));
        assert_eq!(r["more"], false);
        let got = subjects(&r);
        assert_eq!(got.len(), 4, "{got:?}");
        assert_eq!(got[0], "merge");
        assert_eq!(got[3], "one");
        let m = commit_of(&r, "merge");
        assert_eq!(m["parents"], json!([three, two]));
        let main = json!([{"id": "refs/heads/main", "name": "main", "kind": "head"}]);
        assert_eq!(m["refs"], main);
        assert_eq!(m["author"], "Test");
        assert!(m["date"].as_i64().unwrap() > 1_000_000_000);
        let first = commit_of(&r, "one");
        assert_eq!(first["parents"], json!([]));
        let tag = json!([{"id": "refs/tags/v1", "name": "v1", "kind": "tag"}]);
        assert_eq!(first["refs"], tag);
        let side = json!([{"id": "refs/heads/side", "name": "side", "kind": "branch"}]);
        assert_eq!(commit_of(&r, "two")["refs"], side);

        // Every branch: "four" too.
        let all = log_in(&w, &json!({"all": true})).unwrap();
        assert_eq!(all["filter"], "all");
        let got = subjects(&all);
        assert_eq!(got.len(), 5, "{got:?}");
        assert!(got.contains(&"four".to_string()));

        // Chosen refs: "other" only; refs that are gone: back to Auto.
        let p = json!({"refs": ["refs/heads/other", "refs/heads/gone"]});
        let picked = log_in(&w, &p).unwrap();
        assert_eq!(picked["filter"], json!(["refs/heads/other"]));
        assert_eq!(subjects(&picked), vec!["four", "one"]);
        let gone = log_in(&w, &json!({"refs": ["refs/heads/gone"]})).unwrap();
        assert_eq!(gone["filter"], "auto");
        assert_eq!(subjects(&gone).len(), 4);

        // Pages.
        let page = log_in(&w, &json!({"limit": 2})).unwrap();
        assert_eq!(subjects(&page).len(), 2);
        assert_eq!(page["more"], true);
        let rest = log_in(&w, &json!({"limit": 10, "skip": 2})).unwrap();
        assert_eq!(subjects(&rest).len(), 2);
        assert_eq!(rest["more"], false);

        // The reference picker's list: branches, then tags.
        let listed = refs_in(&w, &json!({})).unwrap();
        let want = [
            "refs/heads/main",
            "refs/heads/other",
            "refs/heads/side",
            "refs/tags/v1",
        ];
        assert_eq!(ids(&listed), want);
        assert_eq!(listed["refs"][3]["kind"], "tag");
        assert_eq!(listed["refs"][3]["name"], "v1");
        assert_eq!(listed["refs"][3]["revision"], one);

        // Detached: HEAD is a ref of its own and the commit is the current ref.
        git(&dir, &["checkout", "-q", "--detach", one.as_str()]);
        let r = log_in(&w, &json!({"limit": 1})).unwrap();
        assert_eq!(r["branch"], Value::Null);
        assert_eq!(r["headRef"]["id"], one);
        let head_refs = r["commits"][0]["refs"].as_array().unwrap().clone();
        let detached = json!({"id": "HEAD", "name": "HEAD", "kind": "head"});
        assert!(head_refs.contains(&detached));

        let p = json!({"root": display(&dir.join("elsewhere"))});
        assert_eq!(log_in(&w, &p).unwrap_err().code, "E_NOREPO");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upstream_base_and_merge_base() {
        if !test_git_env() {
            return;
        }
        let base = temp_root("gitlog-remote");
        let dir = base.join("work");
        let remote = base.join("remote.git");
        std::fs::create_dir_all(&dir).unwrap();
        let w = test_workspace(vec![dir.clone()]);
        git(&dir, &["init", "-q"]);
        let one = commit(&dir, "a.txt", "one");
        let url = display(&remote);
        git(&base, &["init", "-q", "--bare", url.as_str()]);
        git(&dir, &["remote", "add", "origin", url.as_str()]);
        git(&dir, &["push", "-q", "-u", "origin", "main"]);
        git(&dir, &["remote", "set-head", "origin", "main"]);

        // main tracks origin/main, which is also the default branch: no base.
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["upstream"], "origin/main");
        assert_eq!(r["upstreamRef"]["id"], "refs/remotes/origin/main");
        assert_eq!(r["baseRef"], Value::Null);
        assert_eq!(r["mergeBase"], one);

        // A branch made from origin/main without tracking it: its base is origin/main.
        git(&dir, &["branch", "--no-track", "feat", "origin/main"]);
        git(&dir, &["checkout", "-q", "feat"]);
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["upstreamRef"], Value::Null);
        let id = "refs/remotes/origin/main";
        let want = json!({"id": id, "name": "origin/main", "revision": one});
        assert_eq!(r["baseRef"], want);
        assert_eq!(ids(&r), ["refs/heads/feat", "refs/remotes/origin/main"]);

        // Published: origin/feat is the upstream, origin/main stays the base. The remote gets a
        // commit this clone does not have (incoming), this clone one the remote does not have.
        git(&dir, &["push", "-q", "-u", "origin", "feat"]);
        commit(&dir, "b.txt", "theirs");
        git(&dir, &["push", "-q"]);
        let theirs = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["reset", "-q", "--hard", one.as_str()]);
        let mine = commit(&dir, "c.txt", "mine");
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["upstream"], "origin/feat");
        let id = "refs/remotes/origin/feat";
        let up = json!({"id": id, "name": "origin/feat", "revision": theirs});
        assert_eq!(r["upstreamRef"], up);
        assert_eq!(r["baseRef"]["id"], "refs/remotes/origin/main");
        assert_eq!(r["mergeBase"], one);
        assert_eq!(r["head"], mine);
        let want = [
            "refs/heads/feat",
            "refs/remotes/origin/feat",
            "refs/remotes/origin/main",
        ];
        assert_eq!(ids(&r), want);
        let got = subjects(&r);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got.contains(&"theirs".to_string()));
        assert!(got.contains(&"mine".to_string()));
        assert_eq!(got[2], "one");

        // VS Code's saved base wins when it names another remote branch.
        git(&dir, &["push", "-q", "origin", "main:dev"]);
        let key = "branch.feat.vscode-merge-base";
        git(&dir, &["config", key, "origin/dev"]);
        let r = log_in(&w, &json!({})).unwrap();
        assert_eq!(r["baseRef"]["id"], "refs/remotes/origin/dev");

        // The picker lists remote branches after the branches, without origin/HEAD.
        let listed = refs_in(&w, &json!({})).unwrap();
        let want = [
            "refs/heads/feat",
            "refs/heads/main",
            "refs/remotes/origin/dev",
            "refs/remotes/origin/feat",
            "refs/remotes/origin/main",
        ];
        assert_eq!(ids(&listed), want);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn no_repository() {
        if !test_git_env() {
            return;
        }
        let dir = temp_root("gitlog-none");
        let w = test_workspace(vec![dir.clone()]);
        assert_eq!(log_in(&w, &json!({})).unwrap_err().code, "E_NOREPO");
        assert_eq!(refs_in(&w, &json!({})).unwrap_err().code, "E_NOREPO");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
