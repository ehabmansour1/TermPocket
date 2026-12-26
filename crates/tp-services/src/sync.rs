//! The `sync.*` handlers of Upload/Get (M4 §4.4) and the per-repository lock (D23): status
//! assembly (`SyncStatus`), upload, retract, preview, apply, undo and dismiss. The work is done
//! in `syncup`, `syncget` and `applylog`; this module picks the repository, checks the
//! preconditions, turns client paths into top-relative ones and back, and emits the events.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use crate::applylog;
use crate::error::{SvcError, SvcResult};
use crate::git::{self, RepoLoc, RepoProbe};
use crate::gitparse::Entry;
use crate::params::{opt_bool, opt_str, req_str, req_str_array};
use crate::pathsafe::{self, Access};
use crate::svccore::{Caller, Core, Workspace};
use crate::syncfmt::StreamState;
use crate::syncget::{self, ApplyReq};
use crate::syncgit::{self, RepoRef};
use crate::synckey::SyncKey;
use crate::syncnet::{self, Limits};
use crate::syncstore;
use crate::syncup::{self, Op, UploadCtx, UploadReq};
use crate::util::{display, lock, same_path, str_of};

/// At most this many paths per call.
const MAX_PATHS: usize = 1000;
const NO_TAGS: &str = "Upload needs a first commit or a remote";

/// The repository locks (D23), also the `busy` of `sync.status`: repoKey → (op, root) of the
/// running operation. One map, so taking, showing and releasing a lock cannot race.
static BUSY: Mutex<BTreeMap<String, (String, String)>> = Mutex::new(BTreeMap::new());

// ---- the repository lock (D23) --------------------------------------------------------------

/// Held while an Upload, Get, Undo or export works on a repository.
pub(crate) struct RepoLock {
    key: String,
}

impl Drop for RepoLock {
    fn drop(&mut self) {
        lock(&BUSY).remove(&self.key);
    }
}

// handoff: S1 begin
/// A Get or Undo waits this long for an upload of its own worktree (2.4, C4.1).
const UPLOAD_WAIT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(1)
} else {
    std::time::Duration::from_secs(10)
};
const LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// Takes the lock of repository `repo_key` for `op` ("upload", "get", "undo", "export") in the
/// worktree at `root`. Uploads of different worktrees run at once (2.4, C4.1); a Get, Undo or
/// export holds the repository against every other one. A Get or Undo waits at most 10 s for an
/// upload of its own worktree; `E_BUSY` when another operation holds it.
pub(crate) fn lock_repo(repo_key: &str, op: &str, root: &Path) -> Result<RepoLock, SvcError> {
    let deadline = std::time::Instant::now() + UPLOAD_WAIT;
    loop {
        let slot = {
            let mut busy = lock(&BUSY);
            let slot = lock_slot(&busy, repo_key, op, root);
            if let LockSlot::Free(key) = &slot {
                busy.insert(key.clone(), (op.to_string(), display(root)));
            }
            slot
        };
        match slot {
            LockSlot::Free(key) => return Ok(RepoLock { key }),
            LockSlot::Wait if std::time::Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            LockSlot::Wait | LockSlot::Busy => {
                let msg = "another Upload or Get is running for this repository";
                return Err(SvcError::new("E_BUSY", msg));
            }
        }
    }
}

/// What [`lock_repo`] may do now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LockSlot {
    /// Take the lock under this key: the repository key (what `sync.status` shows as busy), or
    /// `<repoKey>\n<root>` for a second worktree's upload.
    Free(String),
    /// An upload of the same worktree runs: a Get or Undo waits for it.
    Wait,
    Busy,
}

/// The rule of [`lock_repo`] over the locks held now (pure).
pub(crate) fn lock_slot(
    busy: &BTreeMap<String, (String, String)>,
    repo_key: &str,
    op: &str,
    root: &Path,
) -> LockSlot {
    let sub = format!("{repo_key}\n");
    let mut wait = false;
    for (key, (held, at)) in busy {
        if key != repo_key && !key.starts_with(&sub) {
            continue;
        }
        let same = same_path(Path::new(at), root);
        if !same && (op == "upload" || held == "upload") {
            continue;
        }
        if same && held == "upload" && matches!(op, "get" | "undo") {
            wait = true;
            continue;
        }
        return LockSlot::Busy;
    }
    if wait {
        return LockSlot::Wait;
    }
    if busy.contains_key(repo_key) {
        return LockSlot::Free(format!("{sub}{}", display(root)));
    }
    LockSlot::Free(repo_key.to_string())
}
// handoff: S1 end

// ---- helpers ------------------------------------------------------------------------------

/// The repository of `loc` now: its status entries and its [`RepoRef`].
fn open(
    w: &Workspace,
    loc: &RepoLoc,
    key: Option<&SyncKey>,
) -> Result<(RepoRef, Vec<Entry>), SvcError> {
    let found = syncgit::scan(&loc.top, &loc.sub)?;
    let repo = syncgit::repo_from(&w.machine_id, loc, &found.info, key)?;
    Ok((repo, found.entries))
}

fn not_in_repo(input: &str) -> SvcError {
    let msg = format!("{input} is not inside a Git repository of this folder");
    SvcError::new("E_NOREPO", msg)
}

/// A client path (absolute, or relative to the first root): its repository and the path
/// relative to the repository's top.
fn locate(w: &Workspace, input: &str) -> Result<(RepoLoc, String), SvcError> {
    let r = pathsafe::resolve(w, input, Access::Read)?;
    let loc = match git::probe(w, &r.root) {
        RepoProbe::Repo(loc) => loc,
        RepoProbe::NotARepo => return Err(not_in_repo(input)),
        RepoProbe::Refused(msg) => return Err(git::git_err(msg)),
    };
    let rel = match (loc.sub.is_empty(), r.rel.is_empty()) {
        (true, _) => r.rel.clone(),
        (false, true) => loc.sub.clone(),
        (false, false) => format!("{}/{}", loc.sub, r.rel),
    };
    if rel.is_empty() {
        return Err(SvcError::bad_param("paths"));
    }
    Ok((loc, rel))
}

/// Client paths that must all be in one repository: (that repository, top-relative paths).
fn locate_all(w: &Workspace, inputs: &[String]) -> Result<(RepoLoc, Vec<String>), SvcError> {
    let mut found: Option<RepoLoc> = None;
    let mut rels = Vec::new();
    for input in inputs {
        let (loc, rel) = locate(w, input)?;
        match &found {
            Some(first) if !same_path(&first.top, &loc.top) => {
                let msg = "these files are in different Git repositories: send them separately";
                return Err(SvcError::new("E_BADPARAM", msg));
            }
            Some(_) => {}
            None => found = Some(loc),
        }
        if !rels.contains(&rel) {
            rels.push(rel);
        }
    }
    let loc = found.ok_or_else(|| SvcError::bad_param("paths"))?;
    Ok((loc, rels))
}

/// A path of a stream named by the client: a top-relative path of the stream as is, else a
/// client path resolved in the stream's repository.
fn stream_rel(
    w: &Workspace,
    repo: &RepoRef,
    stream: &StreamState,
    input: &str,
) -> Result<String, SvcError> {
    if stream.files.contains_key(input) {
        return Ok(input.to_string());
    }
    let (loc, rel) = locate(w, input)?;
    if !same_path(&loc.top, &repo.top) {
        let msg = format!("{input} is not in this repository");
        return Err(SvcError::new("E_OUTSIDE", msg));
    }
    Ok(rel)
}

/// The optional string-array parameter `key` (1..=1000 entries when present).
fn opt_paths(p: &Value, key: &str) -> Result<Option<Vec<String>>, SvcError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) if list.is_empty() => Ok(Some(Vec::new())),
        Some(_) => req_str_array(p, key, MAX_PATHS).map(Some),
    }
}

/// The server must be usable for an Upload (§5.1 step 2): a state other than `ok` is checked
/// once more with `GET /usage`, whose error is the one shown (also auto-sync's Upload step).
pub(crate) fn require_server(core: &Core) -> Result<Limits, SvcError> {
    let net = syncnet::net_state(core);
    if net.state == "ok" {
        return Ok(net.limits);
    }
    syncnet::usage(core)?;
    let net = syncnet::net_state(core);
    if net.state == "ok" {
        return Ok(net.limits);
    }
    let msg = "your server cannot be reached: try again in a moment";
    Err(SvcError::new("E_SYNC_OFFLINE", msg))
}

/// The `skipped` / `uploaded` lists of a result with absolute paths.
fn absolute_paths(repo: &RepoRef, v: &mut Value, list: &str) {
    let Some(items) = v.get_mut(list).and_then(Value::as_array_mut) else {
        return;
    };
    for item in items {
        let Some(rel) = item.get("path").and_then(Value::as_str) else {
            continue;
        };
        let abs = display(&repo.abs(rel));
        crate::fs::set_field(item, "path", Value::from(abs));
    }
}

/// The repository and the stream with id `id` among the workspace's repositories.
fn find_stream(
    w: &Workspace,
    core: &Core,
    key: &SyncKey,
    id: &str,
) -> Result<(RepoRef, StreamState), SvcError> {
    for loc in syncgit::repos_of(w)? {
        let (repo, _) = open(w, &loc, Some(key))?;
        if repo.tags.is_empty() {
            continue;
        }
        let streams = syncstore::streams_for(core, &repo.tags, &repo.hash);
        if let Some(found) = streams.into_iter().find(|s| s.id == id) {
            return Ok((repo, found));
        }
    }
    let message = format!("unknown upload {id}: refresh");
    Err(SvcError::new("E_BADPARAM", message))
}

// ---- sync.status ----------------------------------------------------------------------------

/// What the working tree means for Upload: `up`, `uploaded`, `skipped` (§5.9).
struct LocalSide {
    up: u64,
    uploaded: Map<String, Value>,
    skipped: Map<String, Value>,
}

fn local_side(core: &Core, repo: &RepoRef, entries: &[Entry]) -> Result<LocalSide, SvcError> {
    let mut marks = syncstore::uploads_for(core, &repo.wt);
    marks.retain(|rel, _| repo.inside(rel));
    let found = syncup::candidates(repo, entries, None, &HashSet::new());
    let (list, skipped, fallback) = match found {
        Ok(c) => (c.list, c.skipped, None),
        // Too many changes to list: every change counts as not uploaded.
        Err(e) if e.code == "E_TOOBIG" => (Vec::new(), Vec::new(), Some(entries.len() as u64)),
        Err(e) => return Err(e),
    };
    let mut rels: Vec<String> = list
        .iter()
        .filter(|c| c.op != Op::Delete)
        .map(|c| c.rel.clone())
        .collect();
    rels.extend(marks.keys().cloned());
    rels.sort();
    rels.dedup();
    let local = syncgit::local_oids(repo, &rels)?;
    let now = |rel: &str| local.get(rel).cloned().flatten();
    let mut up = 0;
    for c in &list {
        let oid = match c.op {
            Op::Delete => None,
            _ => now(&c.rel),
        };
        if c.op == Op::Put && oid.is_some() && oid == c.base {
            // Differs from HEAD only in the index: nothing to upload.
            continue;
        }
        let current = marks.get(&c.rel).is_some_and(|m| m.oid == oid);
        if !current {
            up += 1;
        }
    }
    let mut uploaded = Map::new();
    for (rel, m) in &marks {
        let current = m.oid == now(rel);
        let v = json!({"at": m.at, "op": m.op, "current": current, "seenBy": m.seen_by});
        uploaded.insert(display(&repo.abs(rel)), v);
    }
    let mut out_skipped = Map::new();
    for (rel, reason) in skipped.iter().filter(|(_, r)| *r != "unchanged") {
        out_skipped.insert(display(&repo.abs(rel)), Value::from(*reason));
    }
    Ok(LocalSide {
        up: fallback.unwrap_or(up),
        uploaded,
        skipped: out_skipped,
    })
}

/// One `SyncRepo`.
fn repo_value(
    core: &Arc<Core>,
    w: &Workspace,
    loc: &RepoLoc,
    key: Option<&SyncKey>,
) -> Result<Value, SvcError> {
    let (repo, entries) = open(w, loc, key)?;
    syncgit::remember(core, &repo, &w.ws);
    let side = local_side(core, &repo, &entries)?;
    let streams = if repo.tags.is_empty() {
        Vec::new()
    } else {
        let list = syncstore::streams_for(core, &repo.tags, &repo.hash);
        syncget::streams_value(core, &w.ws, &repo, &list)?
    };
    let ok = match key {
        Some(_) => !repo.tags.is_empty(),
        None => repo.head.is_some(),
    };
    let mut v = json!({
        "root": display(&repo.top), "branch": repo.branch, "head": repo.head,
        "upstream": repo.upstream, "ahead": repo.ahead, "tags": repo.tags, "ok": ok,
        "up": side.up, "uploaded": side.uploaded, "skipped": side.skipped,
        "commits": syncup::commits_info(&repo), "streams": streams,
    });
    if key.is_some() && !ok {
        crate::fs::set_field(&mut v, "reason", Value::from(NO_TAGS));
    }
    // The remote, without a user name or password (Continue on this Mac clones it).
    let remote = syncgit::remote_info(&repo.top, repo.branch.as_deref());
    let remote = remote.map(|(name, url)| json!({"name": name, "url": url}));
    crate::fs::set_field(&mut v, "remote", remote.unwrap_or(Value::Null));
    if let Some(last) = applylog::last_get(&repo.common, &repo.wt) {
        crate::fs::set_field(&mut v, "lastGet", last);
    }
    Ok(v)
}

/// `sync.status {ws, refresh?}` → `SyncStatus`.
pub(crate) fn status(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    if opt_bool(p, "refresh", false) {
        // K first: a fetch only uses a key that is already loaded.
        let _ = syncstore::key(core);
        syncstore::refresh(core);
    }
    if let Err(e) = git::require_git() {
        let key = syncstore::key_state(core);
        let server = syncstore::server_value(core);
        return Ok(json!({
            "available": false, "reason": e.message, "key": key, "server": server, "repos": [],
        }));
    }
    let key = syncstore::key(core).ok();
    let mut repos = Vec::new();
    let mut busy = Value::Null;
    for loc in syncgit::repos_of(&w)? {
        match repo_value(core, &w, &loc, key.as_deref()) {
            Ok(v) => repos.push(v),
            Err(e) => {
                let msg = format!("sync: status of a repository failed: {}", e.message);
                core.log(&msg);
                let root = display(&loc.top);
                repos.push(json!({"root": root, "ok": false, "reason": e.message}));
            }
        }
        let repo_key = syncgit::repo_key(&loc.common);
        if busy.is_null() {
            // The repository's lock, or a second worktree's upload (`<repoKey>\n<root>`).
            let held = lock(&BUSY);
            let sub = format!("{repo_key}\n");
            let ours = |k: &str| k == repo_key || k.starts_with(&sub);
            let first = held.iter().find(|(k, _)| ours(k.as_str()));
            if let Some((_, (op, root))) = first {
                busy = json!({"op": op, "root": root});
            }
        }
    }
    let mut v = json!({
        "available": true, "key": syncstore::key_state(core),
        "server": syncstore::server_value(core), "repos": repos,
    });
    if !busy.is_null() {
        crate::fs::set_field(&mut v, "busy", busy);
    }
    Ok(v)
}

// ---- sync.upload / sync.retract ---------------------------------------------------------------

/// `sync.upload {ws, paths? | all, commits?, force?, root?}`.
pub(crate) fn upload(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let all = opt_bool(p, "all", false);
    let commits = opt_bool(p, "commits", false);
    let paths = opt_paths(p, "paths")?;
    if all == paths.as_ref().is_some_and(|list| !list.is_empty()) {
        return Err(SvcError::bad_param("paths"));
    }
    if commits && !all {
        return Err(SvcError::bad_param("commits"));
    }
    let (loc, only) = match &paths {
        Some(list) if !all => {
            let (loc, rels) = locate_all(&w, list)?;
            (loc, Some(rels))
        }
        _ => (syncgit::pick_repo(&w, opt_str(p, "root")?)?, None),
    };
    let mut force = HashSet::new();
    if let Some(list) = opt_paths(p, "force")? {
        for input in &list {
            let (other, rel) = locate(&w, input)?;
            if same_path(&other.top, &loc.top) {
                force.insert(rel);
            }
        }
    }
    let key = syncstore::key(core)?;
    let limits = require_server(core)?;
    let repo_key = syncgit::repo_key(&loc.common);
    let guard = lock_repo(&repo_key, "upload", &loc.top)?;
    syncgit::clean_tmp(&loc.common);
    let (repo, entries) = open(&w, &loc, Some(&*key))?;
    if repo.tags.is_empty() {
        return Err(SvcError::new("E_BADPARAM", NO_TAGS));
    }
    syncgit::remember(core, &repo, &w.ws);
    let single = match &only {
        Some(list) if list.len() == 1 => list.first().cloned(),
        _ => None,
    };
    let req = UploadReq {
        only: only.map(|list| list.into_iter().collect()),
        single,
        all,
        commits,
        force,
        prev: HashMap::new(),
        listed: None,
        // As in 2.3: what an Upload sends goes into the object store too.
        store_blobs: true,
    };
    let cx = UploadCtx {
        key: &key,
        repo: &repo,
        entries: &entries,
        limits: &limits,
    };
    let result = syncup::upload(core, &cx, &req);
    drop(guard);
    let mut v = result?;
    absolute_paths(&repo, &mut v, "uploaded");
    absolute_paths(&repo, &mut v, "skipped");
    syncstore::emit_changed(core, &w.ws, "upload");
    Ok(v)
}

/// `sync.retract {ws, paths}` → `{retracted, skipped}`.
pub(crate) fn retract(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let inputs = req_str_array(p, "paths", MAX_PATHS)?;
    let (loc, rels) = locate_all(&w, &inputs)?;
    let key = syncstore::key(core)?;
    let limits = require_server(core)?;
    let repo_key = syncgit::repo_key(&loc.common);
    let guard = lock_repo(&repo_key, "upload", &loc.top)?;
    let (repo, _) = open(&w, &loc, Some(&*key))?;
    if repo.tags.is_empty() {
        return Err(SvcError::new("E_BADPARAM", NO_TAGS));
    }
    let result = syncup::retract(core, &key, &repo, &rels, &limits);
    drop(guard);
    let (retracted, skipped) = result?;
    let abs = |list: Vec<String>| -> Vec<String> {
        list.iter().map(|rel| display(&repo.abs(rel))).collect()
    };
    let v = json!({"retracted": abs(retracted), "skipped": abs(skipped)});
    syncstore::emit_changed(core, &w.ws, "upload");
    Ok(v)
}

// ---- sync.preview / sync.apply / sync.dismiss ---------------------------------------------------

/// `sync.preview {ws, stream, path, which?}`.
pub(crate) fn preview(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let id = req_str(p, "stream")?;
    let input = req_str(p, "path")?;
    let which = opt_str(p, "which")?.unwrap_or("theirs");
    if !matches!(which, "theirs" | "merged" | "base") {
        return Err(SvcError::bad_param("which"));
    }
    let key = syncstore::key(core)?;
    let (repo, stream) = find_stream(&w, core, &key, id)?;
    let rel = stream_rel(&w, &repo, &stream, input)?;
    syncget::preview(core, &key, &repo, &stream, &rel, which)
}

/// `choices` / `expect`: objects keyed by client paths.
fn keyed<'a>(p: &'a Value, name: &str) -> Result<Vec<(&'a str, &'a Value)>, SvcError> {
    match p.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Object(map)) if map.len() <= MAX_PATHS => {
            Ok(map.iter().map(|(k, v)| (k.as_str(), v)).collect())
        }
        Some(_) => Err(SvcError::bad_param(name)),
    }
}

/// The parameters of `sync.apply` as top-relative paths (`mine`: the caller's).
fn apply_req(
    w: &Workspace,
    repo: &RepoRef,
    stream: &StreamState,
    p: &Value,
) -> Result<ApplyReq, SvcError> {
    let paths = match opt_paths(p, "paths")? {
        Some(list) => {
            let mut rels = Vec::with_capacity(list.len());
            for input in &list {
                rels.push(stream_rel(w, repo, stream, input)?);
            }
            Some(rels)
        }
        None => None,
    };
    let mut choices = HashMap::new();
    for (input, v) in keyed(p, "choices")? {
        let choice = v.as_str().unwrap_or_default();
        if !matches!(choice, "theirs" | "mine" | "markers") {
            return Err(SvcError::bad_param("choices"));
        }
        choices.insert(stream_rel(w, repo, stream, input)?, choice.to_string());
    }
    let mut expect = HashMap::new();
    for (input, v) in keyed(p, "expect")? {
        let oid = match v {
            Value::Null => None,
            Value::String(s) if syncgit::valid_oid(s) => Some(s.clone()),
            _ => return Err(SvcError::bad_param("expect")),
        };
        expect.insert(stream_rel(w, repo, stream, input)?, oid);
    }
    let group = opt_str(p, "group")?.filter(|g| !g.is_empty());
    Ok(ApplyReq {
        paths,
        commits: opt_bool(p, "commits", false),
        choices,
        expect,
        group: group.map(str::to_string),
        mine: HashMap::new(),
        received: HashMap::new(),
        auto: false,
    })
}

/// `sync.apply {ws, stream, paths?, commits?, choices?, expect?, group?}` (Get).
pub(crate) fn apply(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let id = req_str(p, "stream")?;
    let key = syncstore::key(core)?;
    let (repo, stream) = find_stream(&w, core, &key, id)?;
    let mut req = apply_req(&w, &repo, &stream, p)?;
    // What this computer uploaded on the folder's link (a Get by hand is ff-prep's too, C5.6).
    req.mine = crate::syncauto::mine_of(core, &w.ws, &repo.repo_key);
    let peer = stream.machine.as_str();
    req.received = crate::syncauto::received_of(core, &w.ws, &repo.repo_key, peer);
    let guard = lock_repo(&repo.repo_key, "get", &repo.top)?;
    syncgit::clean_tmp(&repo.common);
    let result = syncget::apply(core, &w, &repo, &key, &stream, &req);
    drop(guard);
    git::on_activity_now(core, &w);
    syncstore::emit_changed(core, &w.ws, "apply");
    result
}

/// `sync.dismiss {ws, stream, paths?}` → `true`.
pub(crate) fn dismiss(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let id = req_str(p, "stream")?;
    let key = syncstore::key(core)?;
    let (repo, stream) = find_stream(&w, core, &key, id)?;
    match opt_paths(p, "paths")? {
        Some(list) => {
            let mut marks = Vec::with_capacity(list.len());
            for input in &list {
                let rel = stream_rel(&w, &repo, &stream, input)?;
                let oid = stream.files.get(&rel).and_then(|e| e.oid.clone());
                marks.push((rel, oid));
            }
            syncstore::dismiss(core, id, Some(marks.as_slice()))?;
        }
        None => syncstore::dismiss(core, id, None)?,
    }
    syncstore::emit_changed(core, &w.ws, "dismiss");
    Ok(Value::Bool(true))
}

// ---- sync.undo ------------------------------------------------------------------------------

/// `sync.undo {ws, batch?, force?}` → `{batch, restored, refs}`.
pub(crate) fn undo(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    git::require_git()?;
    let batch = opt_str(p, "batch")?.filter(|b| !b.is_empty());
    let force = opt_bool(p, "force", false);
    // The repository whose newest Get is the newest (or the one that has `batch`).
    let mut best: Option<(u64, RepoLoc)> = None;
    for loc in syncgit::repos_of(&w)? {
        let wt = crate::synckey::worktree_id(&w.machine_id, &loc.git_dir);
        let Some(last) = applylog::last_get(&loc.common, &wt) else {
            continue;
        };
        let at = last.get("at").and_then(Value::as_u64).unwrap_or(0);
        let wanted = match batch {
            Some(b) => applylog::has_batch(&loc.common, &wt, b),
            None => best.as_ref().is_none_or(|(t, _)| at > *t),
        };
        if wanted {
            best = Some((at, loc));
        }
    }
    let Some((_, loc)) = best else {
        return Err(SvcError::new("E_NOTFOUND", "nothing to undo"));
    };
    let guard = lock_repo(&syncgit::repo_key(&loc.common), "undo", &loc.top)?;
    let result = match open(&w, &loc, None) {
        Ok((repo, _)) => applylog::undo(&w, &repo, batch, force),
        Err(e) => Err(e),
    };
    drop(guard);
    git::on_activity_now(core, &w);
    let mut v = result?;
    // The files the undone Get kept as "mine" show their chips again (§6.8 step 4).
    let mine = v.as_object_mut().and_then(|map| map.remove("mine"));
    let list = mine.as_ref().and_then(Value::as_array);
    for item in list.into_iter().flatten() {
        let given = item.get("paths").and_then(Value::as_array);
        let names = given.into_iter().flatten().filter_map(Value::as_str);
        let paths: Vec<String> = names.map(str::to_string).collect();
        syncstore::undismiss(core, str_of(item, "stream"), &paths);
    }
    syncstore::emit_changed(core, &w.ws, "undo");
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syncgit::{test_ref, test_repo, tgit, twrite};

    fn side(core: &Core, dir: &Path) -> (RepoRef, LocalSide) {
        let repo = test_ref(dir);
        let found = syncgit::scan(&repo.top, &repo.sub).unwrap();
        let s = local_side(core, &repo, &found.entries).unwrap();
        (repo, s)
    }

    fn current(s: &LocalSide, repo: &RepoRef, rel: &str) -> Option<bool> {
        let key = display(&repo.abs(rel));
        s.uploaded.get(&key).and_then(|v| v["current"].as_bool())
    }

    #[test]
    fn up_and_uploaded_after_upload_edit_and_revert() {
        let Some(dir) = test_repo("sync-up", &["a.txt", "b.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("sync-up-core");
        twrite(&dir, "a.txt", b"edited once\n");
        twrite(&dir, ".env", b"SECRET=1\n");
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 1, "a.txt changed, .env skipped");
        let env = display(&repo.abs(".env"));
        assert_eq!(s.skipped.get(&env), Some(&Value::from("secret")));
        // "Uploaded" as it is now.
        let mode = syncgit::HashMode::AsPath("a.txt");
        let oid = syncgit::hash_bytes(&dir, b"edited once\n", mode).unwrap();
        let mark = ("a.txt".to_string(), Some(oid), "put".to_string());
        syncstore::record_upload(&core, &repo.wt, "put", &[mark], 1, 1);
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 0);
        assert_eq!(current(&s, &repo, "a.txt"), Some(true));
        // Edited after the upload.
        twrite(&dir, "a.txt", b"edited twice, longer\n");
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 1);
        assert_eq!(current(&s, &repo, "a.txt"), Some(false));
        // Reverted to HEAD: nothing to upload, the upload is no longer current.
        tgit(&dir, &["checkout", "-q", "--", "a.txt"]);
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 0);
        assert_eq!(current(&s, &repo, "a.txt"), Some(false));
        // A deleted file uploaded as a delete is current.
        std::fs::remove_file(dir.join("b.txt")).unwrap();
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 1);
        let files = [("b.txt".to_string(), None, "delete".to_string())];
        syncstore::record_upload(&core, &repo.wt, "put", &files, 2, 2);
        let (repo, s) = side(&core, &dir);
        assert_eq!(s.up, 0);
        assert_eq!(current(&s, &repo, "b.txt"), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_repository_lock_is_exclusive_and_shows_as_busy() {
        let root = Path::new("/x");
        let key = "lock-test-0123456789abcdef";
        let held = lock_repo(key, "upload", root).unwrap();
        let e = lock_repo(key, "get", root).err().unwrap();
        assert_eq!(e.code, "E_BUSY");
        let op = lock(&BUSY).get(key).map(|b| b.0.clone());
        assert_eq!(op.as_deref(), Some("upload"));
        drop(held);
        assert!(lock(&BUSY).get(key).is_none());
        let again = lock_repo(key, "get", root);
        assert!(again.is_ok());
        drop(again);
    }
}
