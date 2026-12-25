//! Get (M4 §6.1–6.6): what each uploaded file means here (classification), the background merge
//! check, downloading and checking objects, writing a version in OS form, merging, `sync.apply`
//! (files and commits, crash-safe through the apply log) and `sync.preview`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::applylog::{self, Batch};
use crate::error::SvcError;
use crate::fs::{set_field, FileStamp};
use crate::svccore::{Core, Workspace};
use crate::syncfmt::{self, Commits, FileEntry, StreamState};
use crate::syncgit::{self, HashMode, MergeInput, RepoRef};
use crate::synckey::SyncKey;
use crate::syncstore;
use crate::syncup::MAX_FILE;
use crate::text;
use crate::util::{display, hex, lock, same_path, sha256};

/// The merge cache's mark for "binary": never a conflict count (git caps those at 127).
const BINARY_MARK: u32 = 1 << 16;
/// The background check merges files up to this size…
const CHECK_FILE_CAP: u64 = 2 * 1024 * 1024;
/// …and at most this much per run.
const CHECK_RUN_CAP: u64 = 32 * 1024 * 1024;
const GET_WORKERS: usize = 3;
/// `sync.preview` returns at most this much text (as `git.show`).
const PREVIEW_CAP: usize = 2 * 1024 * 1024;
/// Object ids known to be gone from the relay (404) are remembered up to this many.
const EXPIRED_CAP: usize = 100_000;
/// Branch names tried for commits that cannot go to their own branch.
const FROM_BRANCHES: u32 = 50;
const DAMAGED: &str = "an uploaded file was damaged or changed on your server; it was not used";
pub(crate) const NO_BASE: &str =
    "the original version is not here: fetch the branch first, or choose";
/// The choices of the website's edits (server copy, PROTOCOL.md §10.15.2). `copy`: a clean file
/// is written, a clean merge is merged, anything else goes to a copy file next to it. `copy-clean`:
/// only clean files are written (every merge becomes a copy). `copy-all`: everything that is not
/// the same becomes a copy (another branch is checked out here).
pub(crate) const COPY: &str = "copy";
pub(crate) const COPY_CLEAN: &str = "copy-clean";
pub(crate) const COPY_ALL: &str = "copy-all";
/// The skip reasons of the copy choices: nothing can be written there (a folder or a link on the
/// way, or every copy name is taken), and a deleted file that was changed here stays.
const ODD: &str = "odd";
const KEPT: &str = "kept";
/// Copy names end in ` 2)` … ` 99)` when the first one is taken.
const COPY_NAMES: u32 = 99;
/// The UTC offset git reports is asked again after this long.
const OFFSET_TTL: Duration = Duration::from_secs(600);

static EXPIRED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static CHECKS: Mutex<VecDeque<CheckJob>> = Mutex::new(VecDeque::new());
static CHECKING: AtomicBool = AtomicBool::new(false);
/// `(L, B, T)` triples queued or being checked.
static IN_FLIGHT: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Objects tests serve instead of the relay (`None` = gone).
#[cfg(test)]
static TEST_OBJECTS: Mutex<std::collections::BTreeMap<String, Option<Vec<u8>>>> =
    Mutex::new(std::collections::BTreeMap::new());
/// A test's hook, run just before Get writes or removes this path.
#[cfg(test)]
static BEFORE_WRITE: Mutex<Option<BeforeWrite>> = Mutex::new(None);
#[cfg(test)]
type BeforeWrite = (std::path::PathBuf, fn(&Path));

/// What an uploaded file means here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    Have,
    Clean,
    Merge,
    Conflict,
    Check,
    Markers,
    Expired,
    Outside,
}

impl State {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            State::Have => "have",
            State::Clean => "clean",
            State::Merge => "merge",
            State::Conflict => "conflict",
            State::Check => "check",
            State::Markers => "markers",
            State::Expired => "expired",
            State::Outside => "outside",
        }
    }

    /// Counted in `Stream.down`.
    fn actionable(self) -> bool {
        !matches!(self, State::Have | State::Expired | State::Outside)
    }
}

fn damaged() -> SvcError {
    SvcError::new("E_SYNC_DAMAGED", DAMAGED)
}

fn expired_error(what: &str, who: &str) -> SvcError {
    let msg = format!(
        "the upload of {what} is no longer on your server (uploads are kept 30 days): ask {who} \
         to upload it again"
    );
    SvcError::new("E_SYNC_EXPIRED", msg)
}

/// The uploader's display name.
fn who(stream: &StreamState) -> String {
    if stream.name.is_empty() {
        return "the other computer".to_string();
    }
    stream.name.clone()
}

/// The path whose content is "mine": the old name of a rename, else the path itself.
fn mine_rel<'a>(rel: &'a str, e: &'a FileEntry) -> &'a str {
    match (e.op.as_str(), e.orig.as_deref()) {
        ("rename", Some(o)) => o,
        _ => rel,
    }
}

// ---- the rules (§6.1) --------------------------------------------------------------------------

/// The table of §6.1 on known oids (`l`: the working file at the path, `lo`: at `orig`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rule {
    Have,
    Clean,
    /// Both changed: merge mine with the base and theirs.
    Merge {
        /// The normalised oid of mine.
        mine: String,
        /// The base oid (`None` = empty, add/add).
        base: Option<String>,
    },
    Conflict(String),
}

fn rule(rel: &str, e: &FileEntry, l: Option<&str>, lo: Option<&str>, who: &str) -> Rule {
    let t = e.oid.as_deref();
    let b = e.base.as_ref().map(|x| x.oid.as_str());
    let merge = |mine: &str| Rule::Merge {
        mine: mine.to_string(),
        base: b.map(str::to_string),
    };
    match e.op.as_str() {
        "delete" => {
            if l.is_none() {
                Rule::Have
            } else if l == b {
                Rule::Clean
            } else {
                Rule::Conflict(format!("changed here, deleted on {who}"))
            }
        }
        "rename" => {
            if l == t {
                Rule::Have
            } else if l.is_some() {
                Rule::Conflict(format!("a file named {rel} already exists here"))
            } else if lo == b {
                Rule::Clean
            } else {
                match lo {
                    None => Rule::Conflict(format!("deleted here, renamed on {who}")),
                    Some(mine) => merge(mine),
                }
            }
        }
        _ => {
            if l == t {
                Rule::Have
            } else if l == b {
                Rule::Clean
            } else {
                match l {
                    None => Rule::Conflict(format!("deleted here, changed on {who}")),
                    Some(mine) => merge(mine),
                }
            }
        }
    }
}

/// Paths of a stream that differ only in case, on a case-insensitive file system (RV19).
fn case_collisions(stream: &StreamState) -> HashSet<String> {
    let mut out = HashSet::new();
    if !cfg!(any(windows, target_os = "macos")) {
        return out;
    }
    let mut seen: HashMap<String, String> = HashMap::new();
    for rel in stream.files.keys() {
        if let Some(other) = seen.insert(rel.to_lowercase(), rel.clone()) {
            out.insert(other);
            out.insert(rel.clone());
        }
    }
    out
}

/// A parent folder of `rel` is a symbolic link or junction (RV19).
fn inside_link(repo: &RepoRef, rel: &str) -> bool {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut path = repo.top.clone();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        path.push(part);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink()) {
            return true;
        }
    }
    false
}

/// Why nothing can be written at `rel` (a link on the way, a folder or link there), if so.
fn odd_target(repo: &RepoRef, rel: &str) -> Option<&'static str> {
    if inside_link(repo, rel) {
        return Some("inside a symbolic link here");
    }
    let meta = std::fs::symlink_metadata(repo.abs(rel)).ok()?;
    if meta.is_symlink() || !meta.is_file() {
        return Some("not a regular file here");
    }
    None
}

/// A `.gitattributes` file at any depth.
fn is_attributes(rel: &str) -> bool {
    rel.rsplit('/').next() == Some(".gitattributes")
}

/// An object of the list is known to be gone (answered 404, or missing from a live export).
fn gone(ids: &[String], stream: &StreamState) -> bool {
    let expired = lock(&EXPIRED);
    let known = |id: &String| expired.contains(id) || stream.missing.contains(id);
    ids.iter().any(known)
}

fn note_expired(id: &str) {
    let mut expired = lock(&EXPIRED);
    if expired.len() >= EXPIRED_CAP {
        expired.clear();
    }
    expired.insert(id.to_string());
}

fn triple_key(l: &str, b: &str, t: &str) -> String {
    format!("{l}\n{b}\n{t}")
}

// ---- classification for sync.status -------------------------------------------------------------

/// What the working tree has at the paths of a repository's streams (through the oid cache).
pub(crate) struct Local {
    oids: HashMap<String, Option<String>>,
    odd: HashMap<String, &'static str>,
    sparse: HashSet<String>,
    markers: HashMap<String, String>,
    /// Base blobs present in this repository.
    present: HashSet<String>,
}

impl Local {
    fn oid(&self, rel: &str) -> Option<&str> {
        self.oids.get(rel).and_then(|o| o.as_deref())
    }

    /// The working tree at every path (and `orig`) of `streams` inside the sub-folder.
    pub(crate) fn load(repo: &RepoRef, streams: &[StreamState]) -> Result<Local, SvcError> {
        let mut rels: BTreeSet<String> = BTreeSet::new();
        let mut bases: BTreeSet<String> = BTreeSet::new();
        for s in streams {
            for (rel, e) in &s.files {
                if !syncfmt::valid_path(rel) || !repo.inside(rel) {
                    continue;
                }
                rels.insert(rel.clone());
                if let Some(o) = &e.orig {
                    if syncfmt::valid_path(o) && repo.inside(o) {
                        rels.insert(o.clone());
                    }
                }
                if let Some(b) = &e.base {
                    bases.insert(b.oid.clone());
                }
            }
        }
        let mut odd = HashMap::new();
        let mut normal: Vec<String> = Vec::new();
        for rel in &rels {
            match odd_target(repo, rel) {
                Some(reason) => {
                    odd.insert(rel.clone(), reason);
                }
                None => normal.push(rel.clone()),
            }
        }
        let oids = syncgit::local_oids(repo, &normal)?;
        let all: Vec<String> = rels.into_iter().collect();
        let sparse = syncgit::skip_worktree(&repo.top, &all)?;
        let bases: Vec<String> = bases.into_iter().collect();
        let sizes = syncgit::blob_sizes(&repo.top, &bases)?;
        let present = sizes.into_keys().collect();
        Ok(Local {
            oids,
            odd,
            sparse,
            markers: applylog::markers(&repo.common, &repo.wt),
            present,
        })
    }
}

/// One file of a stream as `sync.status` shows it.
#[derive(Debug, Clone)]
pub(crate) struct Class {
    pub rel: String,
    pub state: State,
    pub local: Option<String>,
    pub binary: bool,
    pub reason: Option<String>,
    /// `check`: the merge still to run, `(L, B or "", T)`.
    pub triple: Option<(String, String, String)>,
}

impl Class {
    fn new(rel: &str, local: Option<&str>) -> Class {
        Class {
            rel: rel.to_string(),
            state: State::Check,
            local: local.map(str::to_string),
            binary: false,
            reason: None,
            triple: None,
        }
    }

    fn is(mut self, state: State, reason: Option<String>) -> Class {
        self.state = state;
        self.reason = reason;
        self
    }
}

/// One stream being classified.
struct View<'a> {
    core: &'a Core,
    repo: &'a RepoRef,
    stream: &'a StreamState,
    local: &'a Local,
    collide: HashSet<String>,
    name: String,
}

/// Classifies every valid file of a stream (§6.1), with the cached merge results.
pub(crate) fn classify_stream(
    core: &Core,
    repo: &RepoRef,
    stream: &StreamState,
    local: &Local,
) -> Vec<Class> {
    let v = View {
        core,
        repo,
        stream,
        local,
        collide: case_collisions(stream),
        name: who(stream),
    };
    let mut out = Vec::new();
    for (rel, e) in &stream.files {
        let orig_ok = e.orig.as_deref().is_none_or(syncfmt::valid_path);
        if !syncfmt::valid_path(rel) || !orig_ok {
            continue;
        }
        out.push(classify_file(&v, rel, e));
    }
    out
}

fn classify_file(v: &View<'_>, rel: &str, e: &FileEntry) -> Class {
    let (repo, local) = (v.repo, v.local);
    let outside_orig = e.orig.as_deref().is_some_and(|o| !repo.inside(o));
    if !repo.inside(rel) || outside_orig {
        return Class::new(rel, None).is(State::Outside, Some("not in this folder".to_string()));
    }
    if local.sparse.contains(rel) {
        let reason = Some("outside your sparse checkout".to_string());
        return Class::new(rel, None).is(State::Outside, reason);
    }
    let l = local.oid(rel);
    let c = Class::new(rel, l);
    if let Some(reason) = local.odd.get(rel) {
        return c.is(State::Conflict, Some(reason.to_string()));
    }
    if l == e.oid.as_deref() {
        return c.is(State::Have, None);
    }
    if v.collide.contains(rel) {
        let reason = "two uploaded files differ only in upper/lower case".to_string();
        return c.is(State::Conflict, Some(reason));
    }
    if l.is_some() && local.markers.get(rel).map(String::as_str) == l {
        return c.is(State::Markers, None);
    }
    if gone(e.objs.as_deref().unwrap_or_default(), v.stream) {
        return c.is(State::Expired, None);
    }
    let lo = match e.orig.as_deref() {
        Some(o) => {
            if let Some(reason) = local.odd.get(o) {
                return c.is(State::Conflict, Some(reason.to_string()));
            }
            local.oid(o)
        }
        None => None,
    };
    match rule(rel, e, l, lo, &v.name) {
        Rule::Have => c.is(State::Have, None),
        Rule::Clean => c.is(State::Clean, None),
        Rule::Conflict(reason) => c.is(State::Conflict, Some(reason)),
        Rule::Merge { mine, base } => merge_class(v, e, c, &mine, base.as_deref()),
    }
}

/// Both sides changed: the cached merge result, or `check`.
fn merge_class(v: &View<'_>, e: &FileEntry, c: Class, mine: &str, base: Option<&str>) -> Class {
    let both = "added on both computers";
    let reason = base.is_none().then(|| both.to_string());
    let Some(t) = e.oid.as_deref() else {
        return c.is(State::Conflict, reason);
    };
    if let Some(b) = base {
        if !v.local.present.contains(b) {
            let Some(objs) = e.base.as_ref().and_then(|x| x.objs.as_ref()) else {
                return c.is(State::Conflict, Some(NO_BASE.to_string()));
            };
            if gone(objs, v.stream) {
                return c.is(State::Expired, None);
            }
        }
    }
    let b = base.unwrap_or_default();
    match syncstore::merge_mark(v.core, mine, b, t) {
        Some(BINARY_MARK) => {
            let mut out = c.is(State::Conflict, Some("a binary file".to_string()));
            out.binary = true;
            out
        }
        Some(0) => c.is(State::Merge, reason),
        Some(_) => c.is(State::Conflict, reason),
        None => {
            let mut out = c.is(State::Check, reason);
            out.triple = Some((mine.to_string(), b.to_string(), t.to_string()));
            out
        }
    }
}

// ---- status shapes (§4.3) -----------------------------------------------------------------------

/// `StreamFile`.
fn file_value(repo: &RepoRef, e: &FileEntry, c: &Class) -> Value {
    let base_size = e.base.as_ref().map(|b| b.size);
    let size = e.size.or(base_size).unwrap_or(0);
    let mut v = json!({
        "path": display(&repo.abs(&c.rel)), "rel": c.rel, "op": e.op, "state": c.state.as_str(),
        "oid": e.oid, "local": c.local, "binary": c.binary, "size": size,
    });
    if let Some(o) = &e.orig {
        set_field(&mut v, "orig", Value::from(o.as_str()));
    }
    if let Some(r) = &c.reason {
        set_field(&mut v, "reason", Value::from(r.as_str()));
    }
    v
}

/// The streams of a repository as `SyncRepo.streams`, queueing the background check for files
/// left as `check`.
pub(crate) fn streams_value(
    core: &Arc<Core>,
    ws: &str,
    repo: &RepoRef,
    streams: &[StreamState],
) -> Result<Vec<Value>, SvcError> {
    let local = Local::load(repo, streams)?;
    let mut out = Vec::new();
    for s in streams {
        let classes = classify_stream(core, repo, s, &local);
        queue_checks(core, ws, repo, s, &classes);
        let mut files = Vec::new();
        let mut down = 0;
        for c in &classes {
            let Some(e) = s.files.get(&c.rel) else {
                continue;
            };
            if c.state.actionable() {
                down += 1;
            }
            files.push(file_value(repo, e, c));
        }
        let mut v = json!({
            "id": s.id, "source": s.source, "machine": {"id": s.machine, "name": s.name},
            "branch": s.branch, "at": s.at, "head": s.head,
            "otherBranch": repo.branch.as_deref() != Some(s.branch.as_str()),
            "otherRemote": s.other_remote, "files": files, "down": down,
        });
        if let Some(c) = &s.commits {
            set_field(&mut v, "commits", commits_value(repo, s, c)?);
        }
        if let Some(w) = &s.warning {
            set_field(&mut v, "warning", Value::from(w.as_str()));
        }
        out.push(v);
    }
    Ok(out)
}

/// `Stream.commits` with the state Get would reach (§6.6).
fn commits_value(repo: &RepoRef, s: &StreamState, c: &Commits) -> Result<Value, SvcError> {
    let (state, branch) = commits_state(repo, s, c)?;
    let mut v = json!({"count": c.count, "subjects": c.subjects, "tip": c.tip, "state": state});
    if let Some(b) = branch {
        set_field(&mut v, "branch", Value::from(b));
    }
    Ok(v)
}

/// `have` / `expired` / `needs-base` / `ff` / `branch`, and the branch the commits would go to.
fn commits_state(
    repo: &RepoRef,
    s: &StreamState,
    c: &Commits,
) -> Result<(&'static str, Option<String>), SvcError> {
    let top = &repo.top;
    let short = c.git_ref.strip_prefix("refs/heads/");
    let b = short.unwrap_or_default().to_string();
    let from = format!("{b}-from-{}", syncgit::slug(&s.name));
    let here = repo.branch.as_deref() == Some(b.as_str());
    if syncgit::rev_parse(top, &format!("{}^{{commit}}", c.tip))?.is_some() {
        let target = if here {
            repo.head.clone()
        } else {
            syncgit::rev_parse(top, &c.git_ref)?
        };
        if let Some(t) = target {
            if t == c.tip || syncgit::is_ancestor(top, &c.tip, &t)? {
                return Ok(("have", Some(b)));
            }
        }
    }
    if gone(&c.objs, s) {
        return Ok(("expired", None));
    }
    if syncgit::rev_parse(top, &format!("{}^{{commit}}", c.base))?.is_none() {
        return Ok(("needs-base", None));
    }
    let fits = |at: Option<String>| -> Result<bool, SvcError> {
        match at {
            None => Ok(!here),
            Some(at) => Ok(at == c.base || syncgit::is_ancestor(top, &at, &c.base)?),
        }
    };
    if here {
        if fits(repo.head.clone())? {
            return Ok(("ff", Some(b)));
        }
        return Ok(("branch", Some(from)));
    }
    let worktrees = syncgit::worktree_branches(top)?;
    let elsewhere = worktrees.iter().any(|(_, r)| *r == c.git_ref);
    if !elsewhere && fits(syncgit::rev_parse(top, &c.git_ref)?)? {
        return Ok(("ff", Some(b)));
    }
    Ok(("branch", Some(from)))
}

// ---- objects (§6.2) -----------------------------------------------------------------------------

/// One relay object: the test map in tests, else the cache or the relay.
fn get_object(core: &Core, id: &str) -> Result<Option<Vec<u8>>, SvcError> {
    if let Some(found) = test_object(id) {
        return Ok(found);
    }
    syncstore::object(core, id)
}

#[cfg(test)]
fn test_object(id: &str) -> Option<Option<Vec<u8>>> {
    lock(&TEST_OBJECTS).get(id).cloned()
}

#[cfg(not(test))]
fn test_object(_id: &str) -> Option<Option<Vec<u8>>> {
    None
}

/// A blob (or bundle) from its objects, decrypted and joined (3 downloads at a time). `Ok(None)`
/// when an object is gone (404): those ids are remembered as expired.
pub(crate) fn download(
    core: &Core,
    key: &SyncKey,
    o: &str,
    size: u64,
    chunk: u64,
    ids: &[String],
) -> Result<Option<Vec<u8>>, SvcError> {
    let plan = syncfmt::plan_blob(key, o, size, chunk);
    if plan.ids != ids {
        return Err(damaged());
    }
    let parts: Mutex<Vec<Option<Vec<u8>>>> = Mutex::new(vec![None; ids.len()]);
    let next = AtomicUsize::new(0);
    let missing = AtomicBool::new(false);
    let failed: Mutex<Option<SvcError>> = Mutex::new(None);
    let work = || loop {
        if missing.load(Ordering::SeqCst) || lock(&failed).is_some() {
            return;
        }
        let i = next.fetch_add(1, Ordering::SeqCst);
        let (Some(id), Ok(index)) = (ids.get(i), u32::try_from(i)) else {
            return;
        };
        let opened = match get_object(core, id) {
            Ok(None) => {
                note_expired(id);
                missing.store(true, Ordering::SeqCst);
                return;
            }
            Ok(Some(obj)) => syncfmt::open_chunk(key, &plan, index, &obj),
            Err(e) => Err(e),
        };
        match opened {
            Ok(raw) => {
                if let Some(slot) = lock(&parts).get_mut(i) {
                    *slot = Some(raw);
                }
            }
            Err(e) => {
                let mut first = lock(&failed);
                if first.is_none() {
                    *first = Some(e);
                }
                return;
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..GET_WORKERS.min(ids.len()) {
            let builder = std::thread::Builder::new().name("tp-sync-get".to_string());
            if builder.spawn_scoped(s, work).is_err() {
                break;
            }
        }
        work();
    });
    if let Some(e) = lock(&failed).take() {
        return Err(e);
    }
    if missing.load(Ordering::SeqCst) {
        return Ok(None);
    }
    let mut out = Vec::new();
    for part in lock(&parts).iter() {
        let Some(bytes) = part else {
            return Err(damaged());
        };
        out.extend_from_slice(bytes);
    }
    if out.len() as u64 != size {
        return Err(damaged());
    }
    Ok(Some(out))
}

/// T's normalised bytes, checked against T and stored in this repository. `Ok(None)`: expired.
fn theirs_bytes(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    e: &FileEntry,
) -> Result<Option<Vec<u8>>, SvcError> {
    let (Some(oid), Some(size), Some(chunk), Some(objs)) = (&e.oid, e.size, e.chunk, &e.objs)
    else {
        return Err(damaged());
    };
    if let Some(found) = syncgit::read_blob(&repo.top, oid)? {
        return Ok(Some(found));
    }
    let Some(bytes) = download(core, key, oid, size, chunk, objs)? else {
        return Ok(None);
    };
    if syncgit::hash_bytes(&repo.top, &bytes, HashMode::Store)? != *oid {
        return Err(damaged());
    }
    Ok(Some(bytes))
}

/// B's normalised bytes: empty without a base, from this repository, else uploaded (checked and
/// stored). `Ok(None)`: not available.
fn base_bytes(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    e: &FileEntry,
) -> Result<Option<Vec<u8>>, SvcError> {
    let Some(base) = &e.base else {
        return Ok(Some(Vec::new()));
    };
    if let Some(found) = syncgit::read_blob(&repo.top, &base.oid)? {
        return Ok(Some(found));
    }
    let (Some(objs), Some(chunk)) = (&base.objs, e.chunk) else {
        return Ok(None);
    };
    let Some(bytes) = download(core, key, &base.oid, base.size, chunk, objs)? else {
        return Ok(None);
    };
    if syncgit::hash_bytes(&repo.top, &bytes, HashMode::Store)? != base.oid {
        return Err(damaged());
    }
    Ok(Some(bytes))
}

/// The working file's bytes normalised as `git add` would store them.
fn mine_bytes(repo: &RepoRef, rel: &str, bytes: &[u8]) -> Result<Vec<u8>, SvcError> {
    let oid = syncgit::hash_bytes(&repo.top, bytes, HashMode::StorePath(rel))?;
    syncgit::read_blob(&repo.top, &oid)?.ok_or_else(damaged)
}

/// The merge of three normalised versions (§6.4): `(merged, conflicts)`, or nothing and
/// `BINARY_MARK` when one of them is binary.
fn merge3(
    core: &Core,
    repo: &RepoRef,
    stream: &StreamState,
    mine: &[u8],
    base: &[u8],
    theirs: &[u8],
) -> Result<(Vec<u8>, u32), SvcError> {
    if text::is_binary(mine) || text::is_binary(base) || text::is_binary(theirs) {
        return Ok((Vec::new(), BINARY_MARK));
    }
    let me = core.engine_host();
    let input = MergeInput {
        mine,
        base,
        theirs,
        mine_name: &me,
        their_name: &stream.name,
    };
    syncgit::merge_file(repo, &input)
}

// ---- the background check (§6.1 step 4) ---------------------------------------------------------

struct CheckItem {
    entry: FileEntry,
    /// The path whose content is L.
    mine_rel: String,
    /// (L, B or "", T).
    triple: (String, String, String),
}

struct CheckJob {
    core: Arc<Core>,
    ws: String,
    repo: RepoRef,
    stream: StreamState,
    items: Vec<CheckItem>,
}

fn queue_checks(core: &Arc<Core>, ws: &str, repo: &RepoRef, s: &StreamState, classes: &[Class]) {
    let mut items = Vec::new();
    {
        let mut flight = lock(&IN_FLIGHT);
        for c in classes {
            let (Some(triple), Some(entry)) = (&c.triple, s.files.get(&c.rel)) else {
                continue;
            };
            if !flight.insert(triple_key(&triple.0, &triple.1, &triple.2)) {
                continue;
            }
            items.push(CheckItem {
                entry: entry.clone(),
                mine_rel: mine_rel(&c.rel, entry).to_string(),
                triple: triple.clone(),
            });
        }
    }
    if items.is_empty() {
        return;
    }
    let job = CheckJob {
        core: Arc::clone(core),
        ws: ws.to_string(),
        repo: repo.clone(),
        stream: s.clone(),
        items,
    };
    lock(&CHECKS).push_back(job);
    if CHECKING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("tp-sync-check".to_string())
        .spawn(check_loop);
    if spawned.is_err() {
        CHECKING.store(false, Ordering::SeqCst);
        let dropped: Vec<CheckJob> = lock(&CHECKS).drain(..).collect();
        forget_jobs(&dropped);
    }
}

fn forget_jobs(jobs: &[CheckJob]) {
    let mut flight = lock(&IN_FLIGHT);
    for job in jobs {
        for i in &job.items {
            flight.remove(&triple_key(&i.triple.0, &i.triple.1, &i.triple.2));
        }
    }
}

fn check_loop() {
    loop {
        let next = lock(&CHECKS).pop_front();
        match next {
            Some(job) => {
                run_check(&job);
                forget_jobs(std::slice::from_ref(&job));
            }
            None => {
                CHECKING.store(false, Ordering::SeqCst);
                // A job queued between the pop and the store is taken here (or by its queuer).
                let more = !lock(&CHECKS).is_empty();
                if !more || CHECKING.swap(true, Ordering::SeqCst) {
                    return;
                }
            }
        }
    }
}

/// Runs the queued merges of one stream without writing; caches `(L, B, T) → conflicts`.
fn run_check(job: &CheckJob) {
    let Ok(key) = syncstore::key(&job.core) else {
        return;
    };
    let mut budget = CHECK_RUN_CAP;
    let mut marked = false;
    for item in &job.items {
        let size = item.entry.size.unwrap_or(0);
        let base_size = item.entry.base.as_ref().map_or(0, |b| b.size);
        if size.max(base_size) > CHECK_FILE_CAP || size + base_size > budget {
            continue;
        }
        budget -= size + base_size;
        match check_one(&job.core, &key, &job.repo, &job.stream, item) {
            Ok(true) => marked = true,
            Ok(false) => {}
            Err(e) => {
                let msg = format!("sync: a merge check failed: {}", e.message);
                job.core.log(&msg);
            }
        }
    }
    if marked {
        syncstore::emit_changed(&job.core, &job.ws, "incoming");
    }
}

/// One merge of the background check: `Ok(false)` when it could not run (edited meanwhile, too
/// large, expired).
fn check_one(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    stream: &StreamState,
    item: &CheckItem,
) -> Result<bool, SvcError> {
    let (l, b, t) = &item.triple;
    let abs = repo.abs(&item.mine_rel);
    let read = crate::fs::read_stamped(&abs, CHECK_FILE_CAP)
        .map_err(|e| SvcError::io("read", &display(&abs), &e))?;
    let Some((bytes, _)) = read else {
        return Ok(false);
    };
    if bytes.len() as u64 > CHECK_FILE_CAP {
        return Ok(false);
    }
    let now = syncgit::hash_bytes(&repo.top, &bytes, HashMode::AsPath(&item.mine_rel))?;
    if now != *l {
        // Edited since the status: the next status queues the new version.
        return Ok(false);
    }
    let mine = mine_bytes(repo, &item.mine_rel, &bytes)?;
    let base = base_bytes(core, key, repo, &item.entry)?;
    let theirs = theirs_bytes(core, key, repo, &item.entry)?;
    let (Some(base), Some(theirs)) = (base, theirs) else {
        return Ok(false);
    };
    let (_, n) = merge3(core, repo, stream, &mine, &base, &theirs)?;
    syncstore::mark_merge(core, l, b, t, n);
    Ok(true)
}

// ---- preview (sync.preview) ---------------------------------------------------------------------

/// The `git.show`-shaped result of OS-form bytes (`None`: no such version).
fn show_value(path: &str, which: &str, bytes: Option<&[u8]>) -> Value {
    let Some(bytes) = bytes else {
        return json!({
            "path": path, "which": which, "exists": false, "content": "", "binary": false,
            "truncated": false,
        });
    };
    if text::is_binary(bytes) {
        return json!({
            "path": path, "which": which, "exists": true, "content": "", "binary": true,
            "truncated": false,
        });
    }
    let decoded = String::from_utf8_lossy(bytes);
    let body = decoded.strip_prefix('\u{feff}').unwrap_or(&decoded);
    let (content, truncated) = text::utf8_cut(body, PREVIEW_CAP);
    json!({
        "path": path, "which": which, "exists": true, "content": content, "binary": false,
        "truncated": truncated,
    })
}

fn not_in_upload(rel: &str) -> SvcError {
    SvcError::new("E_NOTFOUND", format!("{rel} is not in this upload"))
}

/// `sync.preview`: theirs, the base, or the merge (without writing), in OS form.
pub(crate) fn preview(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    stream: &StreamState,
    rel: &str,
    which: &str,
) -> Result<Value, SvcError> {
    let Some(e) = stream.files.get(rel) else {
        return Err(not_in_upload(rel));
    };
    let shown = display(&repo.abs(rel));
    let name = who(stream);
    match which {
        "base" => {
            let Some(b) = &e.base else {
                return Ok(show_value(&shown, which, None));
            };
            if base_bytes(core, key, repo, e)?.is_none() {
                return Err(expired_error(rel, &name));
            }
            let os = syncgit::os_form(&repo.top, rel, &b.oid)?;
            Ok(show_value(&shown, which, Some(&os)))
        }
        "merged" => preview_merged(core, key, repo, stream, rel, &shown),
        _ => {
            let Some(oid) = &e.oid else {
                return Ok(show_value(&shown, "theirs", None));
            };
            if theirs_bytes(core, key, repo, e)?.is_none() {
                return Err(expired_error(rel, &name));
            }
            let os = syncgit::os_form(&repo.top, rel, oid)?;
            Ok(show_value(&shown, "theirs", Some(&os)))
        }
    }
}

/// The merge Get would write, with `conflicts`.
fn preview_merged(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    stream: &StreamState,
    rel: &str,
    shown: &str,
) -> Result<Value, SvcError> {
    let Some(e) = stream.files.get(rel) else {
        return Err(not_in_upload(rel));
    };
    let name = who(stream);
    let mine_at = mine_rel(rel, e);
    let abs = repo.abs(mine_at);
    let read = crate::fs::read_stamped(&abs, MAX_FILE)
        .map_err(|err| SvcError::io("read", &display(&abs), &err))?;
    let theirs = match &e.oid {
        Some(_) => theirs_bytes(core, key, repo, e)?,
        None => None,
    };
    if e.oid.is_some() && theirs.is_none() {
        return Err(expired_error(rel, &name));
    }
    let (Some((bytes, _)), Some(theirs), Some(t)) = (read, theirs, e.oid.as_deref()) else {
        // Nothing to merge (a delete on either side): the result is their version.
        let mut v = match &e.oid {
            Some(oid) => {
                let os = syncgit::os_form(&repo.top, rel, oid)?;
                show_value(shown, "merged", Some(&os))
            }
            None => show_value(shown, "merged", None),
        };
        set_field(&mut v, "conflicts", Value::from(0));
        return Ok(v);
    };
    let Some(base) = base_bytes(core, key, repo, e)? else {
        return Err(SvcError::new("E_NOTFOUND", NO_BASE));
    };
    let mine = mine_bytes(repo, mine_at, &bytes)?;
    let (merged, n) = merge3(core, repo, stream, &mine, &base, &theirs)?;
    let l = syncgit::hash_bytes(&repo.top, &bytes, HashMode::AsPath(mine_at))?;
    let b = e.base.as_ref().map_or("", |x| x.oid.as_str());
    syncstore::mark_merge(core, &l, b, t, n);
    if n == BINARY_MARK {
        let mut v = show_value(shown, "merged", Some(&[0u8][..]));
        set_field(&mut v, "conflicts", Value::from(1));
        return Ok(v);
    }
    let oid = syncgit::hash_bytes(&repo.top, &merged, HashMode::Store)?;
    let os = syncgit::os_form(&repo.top, rel, &oid)?;
    let mut v = show_value(shown, "merged", Some(&os));
    set_field(&mut v, "conflicts", Value::from(n));
    Ok(v)
}

// ---- apply (§6.5) -------------------------------------------------------------------------------

/// What `sync.apply` was asked (paths top-relative).
#[derive(Default)]
pub(crate) struct ApplyReq {
    /// `None` = Get all.
    pub paths: Option<Vec<String>>,
    pub commits: bool,
    pub choices: HashMap<String, String>,
    pub expect: HashMap<String, Option<String>>,
    pub group: Option<String>,
}

/// The working file as read once for a write decision (RV12).
struct Here {
    bytes: Option<Vec<u8>>,
    stamp: FileStamp,
    oid: Option<String>,
    exec: bool,
}

/// Why a path cannot be read for Get.
enum Odd {
    /// A conflict (a link on the way, a folder there).
    Conflict(&'static str),
    /// Skipped with this reason.
    Skip(String),
}

#[cfg(unix)]
fn exec_bit(abs: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(abs).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn exec_bit(_abs: &Path) -> bool {
    false
}

/// Reads the working file at `rel` once: bytes, stamp, exact normalised oid.
fn read_here(repo: &RepoRef, rel: &str) -> Result<Here, Odd> {
    if let Some(reason) = odd_target(repo, rel) {
        return Err(Odd::Conflict(reason));
    }
    let abs = repo.abs(rel);
    let read = crate::fs::read_stamped(&abs, MAX_FILE);
    let found = read.map_err(|e| Odd::Skip(format!("failed: {e}")))?;
    let Some((bytes, stamp)) = found else {
        return Ok(Here {
            bytes: None,
            stamp: FileStamp::missing(),
            oid: None,
            exec: false,
        });
    };
    if bytes.len() as u64 > MAX_FILE {
        return Err(Odd::Skip("too large here".to_string()));
    }
    let hashed = syncgit::hash_bytes(&repo.top, &bytes, HashMode::AsPath(rel));
    let oid = hashed.map_err(|e| Odd::Skip(format!("failed: {}", e.message)))?;
    Ok(Here {
        bytes: Some(bytes),
        stamp,
        oid: Some(oid),
        exec: exec_bit(&abs),
    })
}

/// The result lists of one apply.
#[derive(Default)]
struct Out {
    applied: Vec<Value>,
    conflicts: Vec<Value>,
    skipped: Vec<Value>,
}

impl Out {
    fn applied(&mut self, repo: &RepoRef, rel: &str, how: &str) {
        let path = display(&repo.abs(rel));
        self.applied.push(json!({"path": path, "how": how}));
    }

    fn conflict(&mut self, repo: &RepoRef, rel: &str, binary: bool) {
        let path = display(&repo.abs(rel));
        self.conflicts.push(json!({"path": path, "binary": binary}));
    }

    fn skip(&mut self, repo: &RepoRef, rel: &str, reason: &str) {
        let path = display(&repo.abs(rel));
        self.skipped.push(json!({"path": path, "reason": reason}));
    }

    /// Theirs went to the copy file `copy` (the file at `rel` is untouched).
    fn copied(&mut self, repo: &RepoRef, rel: &str, copy: &str) {
        let path = display(&repo.abs(rel));
        let copy = display(&repo.abs(copy));
        self.applied
            .push(json!({"path": path, "how": COPY, "copy": copy}));
    }
}

/// One of the website's choices (`copy`, `copy-clean`, `copy-all`).
fn copy_choice(choice: Option<&str>) -> bool {
    matches!(choice, Some(COPY | COPY_CLEAN | COPY_ALL))
}

/// Everything one apply works with.
struct Cx<'a> {
    core: &'a Core,
    w: &'a Workspace,
    repo: &'a RepoRef,
    key: &'a SyncKey,
    stream: &'a StreamState,
    /// One target path only: a `markers` choice that cannot be followed is an error.
    single: bool,
}

/// One file of an apply as read.
struct One<'b> {
    rel: &'b str,
    e: &'b FileEntry,
    /// `None` when nothing can be written at the path.
    here: Option<&'b Here>,
    /// The old name of a rename.
    orig_here: Option<&'b Here>,
    choice: Option<&'b str>,
}

/// A test's hook before a write.
#[cfg(test)]
fn before_write(abs: &Path) {
    let hook = lock(&BEFORE_WRITE).clone();
    if let Some((path, f)) = hook {
        if path == abs {
            f(abs);
        }
    }
}

#[cfg(not(test))]
fn before_write(_abs: &Path) {}

/// The skip reason of a failed write or removal.
fn failure(e: &SvcError) -> String {
    if e.code == "E_CONFLICT" && e.message.contains("was changed since it was read") {
        return "changed since you looked".to_string();
    }
    format!("failed: {}", e.message)
}

/// Writes normalised `bytes` at the path in OS form (§6.3) after the backup and the `file` line.
fn put_file(
    cx: &Cx<'_>,
    batch: &mut Batch,
    f: &One<'_>,
    here: &Here,
    bytes: &[u8],
    how: &str,
) -> Result<(), SvcError> {
    let repo = cx.repo;
    let oid = syncgit::hash_bytes(&repo.top, bytes, HashMode::Store)?;
    let os = syncgit::os_form(&repo.top, f.rel, &oid)?;
    let current = here.bytes.as_deref().map(|b| (b, here.exec));
    let before = batch.before(f.rel, how, current)?;
    let abs = repo.abs(f.rel);
    before_write(&abs);
    let exec = f.e.mode.as_deref() == Some("100755");
    let info = crate::fs::write_bytes(cx.w, &abs, &os, exec, Some(here.stamp))?;
    batch.wrote(f.rel, how, &before, Some((&info.sha256, &oid)));
    Ok(())
}

/// Removes `rel` after the backup and the `file` line.
fn remove(
    cx: &Cx<'_>,
    batch: &mut Batch,
    rel: &str,
    here: &Here,
    how: &str,
) -> Result<(), SvcError> {
    let Some(bytes) = here.bytes.as_deref() else {
        return Ok(());
    };
    let before = batch.before(rel, how, Some((bytes, here.exec)))?;
    let abs = cx.repo.abs(rel);
    before_write(&abs);
    crate::fs::remove_file(cx.w, &abs, Some(here.stamp))?;
    batch.wrote(rel, how, &before, None);
    Ok(())
}

/// `sync.apply` for a repository whose lock is held (§6.5). The caller emits the events.
pub(crate) fn apply(
    core: &Core,
    w: &Workspace,
    repo: &RepoRef,
    key: &SyncKey,
    stream: &StreamState,
    req: &ApplyReq,
) -> Result<Value, SvcError> {
    if let Some(g) = &req.group {
        if applylog::current_group(&repo.common, &repo.wt).as_deref() != Some(g.as_str()) {
            return Err(SvcError::bad_param("group"));
        }
    }
    applylog::rotate(&repo.common)?;
    let single = req.paths.as_ref().is_some_and(|p| p.len() == 1);
    let cx = Cx {
        core,
        w,
        repo,
        key,
        stream,
        single,
    };
    let mut out = Out::default();
    let targets = targets(&cx, req, &mut out)?;
    // `expect` first (RV14), then unsaved buffers (RV30): before the commits move anything. With
    // a copy choice an unsaved file gets a copy instead.
    let mut checked: Vec<String> = Vec::new();
    let mut unsaved: HashSet<String> = HashSet::new();
    for rel in targets {
        if let Some(want) = req.expect.get(&rel) {
            let now = read_here(repo, &rel).ok().and_then(|h| h.oid);
            if now != *want {
                if single {
                    let path = display(&repo.abs(&rel));
                    let msg = format!("{path} was changed since you looked at it: look again");
                    let data = json!({"path": path, "oid": now});
                    return Err(SvcError::new("E_CONFLICT", msg).with_data(data));
                }
                out.skip(repo, &rel, "changed since you looked");
                continue;
            }
        }
        if crate::buffer::has_buffer(w, &repo.abs(&rel)) {
            if copy_choice(req.choices.get(&rel).map(String::as_str)) {
                unsaved.insert(rel.clone());
                checked.push(rel);
                continue;
            }
            if single {
                let path = display(&repo.abs(&rel));
                let msg = format!("{path} has unsaved changes in an editor: save or revert it");
                return Err(SvcError::new("E_CONFLICT", msg));
            }
            out.skip(repo, &rel, "unsaved");
            continue;
        }
        checked.push(rel);
    }
    let mut batch = Batch::new(&repo.common, &repo.wt, req.group.clone())?;
    let wants_commits = req.commits || (req.paths.is_none() && commits_ready(repo, stream));
    let commits = match (&stream.commits, wants_commits) {
        (Some(c), true) => Some(apply_commits(&cx, c, &mut batch)?),
        (None, true) if req.commits => return Err(SvcError::bad_param("commits")),
        _ => None,
    };
    // `.gitattributes` first: they decide how the other files are written (RV19).
    checked.sort_by_key(|rel| !is_attributes(rel));
    let collide = case_collisions(stream);
    for rel in &checked {
        let choice = req.choices.get(rel).map(String::as_str);
        let forced = if unsaved.contains(rel) {
            Some("it has unsaved changes in an editor here")
        } else if collide.contains(rel) {
            Some("two uploaded files differ only in upper/lower case")
        } else {
            None
        };
        apply_file(&cx, &mut batch, &mut out, rel, choice, forced)?;
    }
    let group = batch.group.clone();
    let id = batch.finish(&stream.id, &stream.name, &stream.branch)?;
    let mut v = json!({
        "batch": id, "group": id.as_ref().map(|_| group),
        "applied": out.applied, "conflicts": out.conflicts, "skipped": out.skipped,
    });
    if let Some(c) = commits {
        set_field(&mut v, "commits", c);
    }
    Ok(v)
}

/// The files to work on: the paths asked for, or every `clean`/`merge` file and every
/// `conflict`/`check` file with a choice (Get all).
fn targets(cx: &Cx<'_>, req: &ApplyReq, out: &mut Out) -> Result<Vec<String>, SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    if let Some(paths) = &req.paths {
        let mut list: Vec<String> = Vec::new();
        for rel in paths {
            if !stream.files.contains_key(rel) {
                out.skip(repo, rel, "not in this upload");
            } else if !list.contains(rel) {
                list.push(rel.clone());
            }
        }
        return Ok(list);
    }
    let local = Local::load(repo, std::slice::from_ref(stream))?;
    let classes = classify_stream(cx.core, repo, stream, &local);
    let mut list = Vec::new();
    for c in classes {
        let wanted = match c.state {
            State::Clean | State::Merge => true,
            State::Conflict | State::Check => req.choices.contains_key(&c.rel),
            // Get all names the files it leaves out of this folder (§14.4 step 8).
            State::Outside => {
                out.skip(repo, &c.rel, outside_reason(repo, &c));
                false
            }
            _ => false,
        };
        if wanted {
            list.push(c.rel);
        }
    }
    Ok(list)
}

/// `outside` for a file out of this workspace's folder, else why it is out of reach (sparse).
fn outside_reason<'a>(repo: &RepoRef, c: &'a Class) -> &'a str {
    if !repo.inside(&c.rel) {
        return "outside";
    }
    c.reason.as_deref().unwrap_or("outside")
}

/// Get all applies the commits when they can go somewhere (§6.5 step 4).
fn commits_ready(repo: &RepoRef, stream: &StreamState) -> bool {
    let Some(c) = &stream.commits else {
        return false;
    };
    matches!(commits_state(repo, stream, c), Ok(("ff" | "branch", _)))
}

/// One file of an apply; errors only for a broken apply log or a `markers` choice that cannot be
/// followed on a single path. `forced`: why the file is a conflict whatever the rule says (a case
/// collision, or an unsaved editor with a copy choice).
fn apply_file(
    cx: &Cx<'_>,
    batch: &mut Batch,
    out: &mut Out,
    rel: &str,
    choice: Option<&str>,
    forced: Option<&str>,
) -> Result<(), SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    let Some(e) = stream.files.get(rel) else {
        out.skip(repo, rel, "not in this upload");
        return Ok(());
    };
    let outside_orig = e.orig.as_deref().is_some_and(|o| !repo.inside(o));
    if !syncfmt::valid_path(rel) || !repo.inside(rel) || outside_orig {
        // §14.4 step 8: a file outside this workspace's folder.
        out.skip(repo, rel, "outside");
        return Ok(());
    }
    if syncgit::skip_worktree(&repo.top, &[rel.to_string()])?.contains(rel) {
        out.skip(repo, rel, "outside your sparse checkout");
        return Ok(());
    }
    let mut f = One {
        rel,
        e,
        here: None,
        orig_here: None,
        choice,
    };
    let here = match read_here(repo, rel) {
        Ok(h) => h,
        Err(Odd::Skip(reason)) => {
            out.skip(repo, rel, &reason);
            return Ok(());
        }
        // The website's edits: nothing is written next to a link or a folder either.
        Err(Odd::Conflict(_)) if copy_choice(choice) => {
            out.skip(repo, rel, ODD);
            return Ok(());
        }
        Err(Odd::Conflict(reason)) => return conflict_choice(cx, batch, out, &f, reason),
    };
    f.here = Some(&here);
    let orig_read = match e.orig.as_deref().filter(|_| e.op == "rename") {
        Some(o) => match read_here(repo, o) {
            Ok(h) => Some(h),
            Err(Odd::Skip(reason)) => {
                out.skip(repo, rel, &reason);
                return Ok(());
            }
            Err(Odd::Conflict(_)) if copy_choice(choice) => {
                out.skip(repo, rel, ODD);
                return Ok(());
            }
            Err(Odd::Conflict(reason)) => return conflict_choice(cx, batch, out, &f, reason),
        },
        None => None,
    };
    f.orig_here = orig_read.as_ref();
    let l = here.oid.as_deref();
    if l == e.oid.as_deref() {
        out.skip(repo, rel, "have");
        return Ok(());
    }
    if let Some(reason) = forced {
        return conflict_choice(cx, batch, out, &f, reason);
    }
    let marked = applylog::markers(&repo.common, &repo.wt);
    if l.is_some() && marked.get(rel).map(String::as_str) == l {
        return conflict_choice(cx, batch, out, &f, "it still has conflict markers");
    }
    if choice == Some(COPY_ALL) {
        // Another branch is checked out here: the website's version only goes to a copy (a
        // delete keeps the file), unless there is nothing at the path to keep.
        let gone_here = l.is_none() && e.op == "delete";
        if !gone_here {
            return conflict_choice(cx, batch, out, &f, "another branch is checked out here");
        }
    }
    let lo = f.orig_here.and_then(|h| h.oid.as_deref());
    match rule(rel, e, l, lo, &who(stream)) {
        Rule::Have => {
            out.skip(repo, rel, "have");
            Ok(())
        }
        Rule::Clean => {
            let how = match e.op.as_str() {
                "delete" => "deleted",
                "rename" => "renamed",
                _ => "clean",
            };
            take_theirs(cx, batch, out, &f, how);
            Ok(())
        }
        Rule::Conflict(reason) => conflict_choice(cx, batch, out, &f, &reason),
        Rule::Merge { base, .. } => merge_one(cx, batch, out, &f, base.is_some()),
    }
}

/// Writes their version (or removes the file for a delete); a rename also removes `orig`.
fn take_theirs(cx: &Cx<'_>, batch: &mut Batch, out: &mut Out, f: &One<'_>, how: &str) {
    let (repo, rel) = (cx.repo, f.rel);
    let Some(here) = f.here else {
        undecided(cx, batch, out, f, false);
        return;
    };
    if f.e.op == "delete" {
        match remove(cx, batch, rel, here, how) {
            Ok(()) => out.applied(repo, rel, how),
            Err(err) => out.skip(repo, rel, &failure(&err)),
        }
        return;
    }
    let theirs = match theirs_bytes(cx.core, cx.key, repo, f.e) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            out.skip(repo, rel, "expired");
            return;
        }
        Err(err) => {
            out.skip(repo, rel, &failure(&err));
            return;
        }
    };
    if let Err(err) = put_file(cx, batch, f, here, &theirs, how) {
        out.skip(repo, rel, &failure(&err));
        return;
    }
    out.applied(repo, rel, how);
    remove_orig(cx, batch, out, f);
}

/// After a rename was written at its new path: the old path goes (backed up).
fn remove_orig(cx: &Cx<'_>, batch: &mut Batch, out: &mut Out, f: &One<'_>) {
    let (Some(orig), Some(h)) = (f.e.orig.as_deref(), f.orig_here) else {
        return;
    };
    if f.e.op != "rename" {
        return;
    }
    // The old name is left alone while an editor holds unsaved changes of it (RV30).
    if crate::buffer::has_buffer(cx.w, &cx.repo.abs(orig)) {
        out.skip(cx.repo, orig, "unsaved");
        return;
    }
    if let Err(err) = remove(cx, batch, orig, h, "renamed") {
        out.skip(cx.repo, orig, &failure(&err));
    }
}

/// A file Get cannot merge: theirs, mine, or left as a conflict for the dialog.
fn conflict_choice(
    cx: &Cx<'_>,
    batch: &mut Batch,
    out: &mut Out,
    f: &One<'_>,
    reason: &str,
) -> Result<(), SvcError> {
    let (repo, rel) = (cx.repo, f.rel);
    match f.choice {
        Some("theirs") if f.here.is_some() => {
            let how = match f.e.op.as_str() {
                "delete" => "deleted",
                _ => "theirs",
            };
            take_theirs(cx, batch, out, f, how);
        }
        Some("mine") => keep_mine(cx, batch, out, f),
        Some("markers") => {
            if cx.single {
                return Err(SvcError::bad_param("choices"));
            }
            let msg = "conflict markers are not possible for this file";
            out.skip(repo, rel, msg);
        }
        c if copy_choice(c) => copy_or_keep(cx, batch, out, f),
        Some(_) => out.skip(repo, rel, reason),
        None => out.conflict(repo, rel, false),
    }
    Ok(())
}

/// A file left for the dialog, or with a copy choice its copy.
fn undecided(cx: &Cx<'_>, batch: &mut Batch, out: &mut Out, f: &One<'_>, binary: bool) {
    if copy_choice(f.choice) {
        copy_or_keep(cx, batch, out, f);
    } else {
        out.conflict(cx.repo, f.rel, binary);
    }
}

/// The website's version cannot be written over the file: it goes to a copy file next to it (the
/// file stays as it is here). A delete keeps the file (`kept`).
fn copy_or_keep(cx: &Cx<'_>, batch: &mut Batch, out: &mut Out, f: &One<'_>) {
    let (repo, rel) = (cx.repo, f.rel);
    if f.e.op == "delete" {
        out.skip(repo, rel, KEPT);
        return;
    }
    let theirs = match theirs_bytes(cx.core, cx.key, repo, f.e) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            out.skip(repo, rel, "expired");
            return;
        }
        Err(err) => {
            out.skip(repo, rel, &failure(&err));
            return;
        }
    };
    let Some(copy) = free_copy_name(repo, rel, cx.stream.at) else {
        out.skip(repo, rel, ODD);
        return;
    };
    match put_copy(cx, batch, f, &copy, &theirs) {
        Ok(()) => out.copied(repo, rel, &copy),
        Err(err) => out.skip(repo, rel, &failure(&err)),
    }
}

/// Writes normalised `bytes` as the new file `copy` in OS form, through the apply log (Undo
/// removes it again).
fn put_copy(
    cx: &Cx<'_>,
    batch: &mut Batch,
    f: &One<'_>,
    copy: &str,
    bytes: &[u8],
) -> Result<(), SvcError> {
    let repo = cx.repo;
    let oid = syncgit::hash_bytes(&repo.top, bytes, HashMode::Store)?;
    let os = syncgit::os_form(&repo.top, copy, &oid)?;
    let before = batch.before(copy, COPY, None)?;
    let abs = repo.abs(copy);
    before_write(&abs);
    let exec = f.e.mode.as_deref() == Some("100755");
    let info = crate::fs::write_bytes(cx.w, &abs, &os, exec, Some(FileStamp::missing()))?;
    batch.wrote(copy, COPY, &before, Some((&info.sha256, &oid)));
    Ok(())
}

/// The first free copy name of `rel` for an edit made at `at_ms` (this computer's local time);
/// None when all 99 are taken or not allowed.
fn free_copy_name(repo: &RepoRef, rel: &str, at_ms: u64) -> Option<String> {
    let stamp = copy_stamp(at_ms, local_offset(&repo.top));
    let free =
        |c: &String| syncfmt::valid_path(c) && std::fs::symlink_metadata(repo.abs(c)).is_err();
    (1..=COPY_NAMES)
        .map(|n| copy_name(rel, &stamp, n))
        .find(free)
}

/// `<stem> (website <stamp>)<ext>` next to `rel`, `<stem> (website <stamp> <n>)<ext>` from 2 on.
/// The extension starts at the last `.` of the name unless that is its first character.
pub(crate) fn copy_name(rel: &str, stamp: &str, n: u32) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, rel),
    };
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (name.get(..i).unwrap_or(name), name.get(i..).unwrap_or("")),
        _ => (name, ""),
    };
    let label = if n <= 1 {
        format!("website {stamp}")
    } else {
        format!("website {stamp} {n}")
    };
    let file = format!("{stem} ({label}){ext}");
    match dir {
        Some(dir) => format!("{dir}/{file}"),
        None => file,
    }
}

/// `YYYY-MM-DD HHMM` of `at_ms` moved by `offset` seconds (the local time of the copy names).
pub(crate) fn copy_stamp(at_ms: u64, offset: i64) -> String {
    let secs = i64::try_from(at_ms / 1000)
        .unwrap_or(0)
        .saturating_add(offset);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    let (hh, mm) = (rest / 3600, rest % 3600 / 60);
    format!("{y:04}-{m:02}-{d:02} {hh:02}{mm:02}")
}

/// Days since 1970-01-01 → (year, month, day) in the proleptic Gregorian calendar.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// This computer's UTC offset in seconds as git sees it (`git var GIT_COMMITTER_IDENT` ends in
/// `<seconds> <+hhmm>`; the services have no other source of local time); 0 when git cannot say.
/// Asked at most every 10 minutes.
fn local_offset(top: &Path) -> i64 {
    static CACHE: Mutex<Option<(Instant, i64)>> = Mutex::new(None);
    let cached = *lock(&CACHE);
    if let Some((at, offset)) = cached {
        if at.elapsed() < OFFSET_TTL {
            return offset;
        }
    }
    let args = [
        "-c",
        "user.name=TermPocket",
        "-c",
        "user.email=termpocket@localhost",
        "var",
        "GIT_COMMITTER_IDENT",
    ];
    let out = syncgit::sgit_ok(top, "var", &args, None, Duration::from_secs(20));
    let text = out.map(|o| String::from_utf8_lossy(&o).into_owned());
    let offset = text.ok().and_then(|t| parse_offset(&t)).unwrap_or(0);
    *lock(&CACHE) = Some((Instant::now(), offset));
    offset
}

/// The offset of a git ident line (`… <seconds> +0130`) in seconds.
pub(crate) fn parse_offset(ident: &str) -> Option<i64> {
    let tz = ident.split_whitespace().last()?;
    let sign = match tz.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits = tz.get(1..)?;
    if digits.len() != 4 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hours: i64 = digits.get(..2)?.parse().ok()?;
    let minutes: i64 = digits.get(2..)?.parse().ok()?;
    Some(sign * (hours * 3600 + minutes * 60))
}

/// `mine`: nothing is written; the file is dismissed at their version (until Undo).
fn keep_mine(cx: &Cx<'_>, batch: &mut Batch, out: &mut Out, f: &One<'_>) {
    let marks = [(f.rel.to_string(), f.e.oid.clone())];
    match syncstore::dismiss(cx.core, &cx.stream.id, Some(&marks[..])) {
        Ok(()) => {
            batch.kept_mine(f.rel);
            out.skip(cx.repo, f.rel, "mine");
        }
        Err(err) => out.skip(cx.repo, f.rel, &failure(&err)),
    }
}

/// Both changed: merge now (§6.4) and write a clean result, or ask (`conflicts`), or follow the
/// choice. `has_base`: false for add/add (an empty base).
fn merge_one(
    cx: &Cx<'_>,
    batch: &mut Batch,
    out: &mut Out,
    f: &One<'_>,
    has_base: bool,
) -> Result<(), SvcError> {
    let (repo, rel) = (cx.repo, f.rel);
    match f.choice {
        Some("theirs") => {
            take_theirs(cx, batch, out, f, "theirs");
            return Ok(());
        }
        Some("mine") => {
            keep_mine(cx, batch, out, f);
            return Ok(());
        }
        Some(COPY_CLEAN | COPY_ALL) => {
            copy_or_keep(cx, batch, out, f);
            return Ok(());
        }
        _ => {}
    }
    let (Some(here), Some(mine_here)) = (f.here, f.orig_here.or(f.here)) else {
        undecided(cx, batch, out, f, false);
        return Ok(());
    };
    let (core, key) = (cx.core, cx.key);
    let base = match base_bytes(core, key, repo, f.e) {
        Ok(found) => found,
        Err(err) => {
            out.skip(repo, rel, &failure(&err));
            return Ok(());
        }
    };
    let Some(base) = base else {
        return conflict_choice(cx, batch, out, f, NO_BASE);
    };
    let theirs = match theirs_bytes(core, key, repo, f.e) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            out.skip(repo, rel, "expired");
            return Ok(());
        }
        Err(err) => {
            out.skip(repo, rel, &failure(&err));
            return Ok(());
        }
    };
    let mine_read = (
        mine_here.bytes.as_deref(),
        mine_here.oid.as_deref(),
        f.e.oid.as_deref(),
    );
    let (Some(read), Some(l), Some(t)) = mine_read else {
        undecided(cx, batch, out, f, false);
        return Ok(());
    };
    let mine = mine_bytes(repo, mine_rel(rel, f.e), read)?;
    let (merged, n) = merge3(core, repo, cx.stream, &mine, &base, &theirs)?;
    let b = match (has_base, &f.e.base) {
        (true, Some(x)) => x.oid.as_str(),
        _ => "",
    };
    syncstore::mark_merge(core, l, b, t, n);
    let how = match (n, f.choice) {
        (0, _) => "merge",
        (_, Some(COPY)) => {
            copy_or_keep(cx, batch, out, f);
            return Ok(());
        }
        (BINARY_MARK, Some("markers")) => {
            if cx.single {
                return Err(SvcError::bad_param("choices"));
            }
            let msg = "conflict markers are not possible for a binary file";
            out.skip(repo, rel, msg);
            return Ok(());
        }
        (BINARY_MARK, _) => {
            out.conflict(repo, rel, true);
            return Ok(());
        }
        (_, Some("markers")) => "markers",
        _ => {
            out.conflict(repo, rel, false);
            return Ok(());
        }
    };
    if let Err(err) = put_file(cx, batch, f, here, &merged, how) {
        out.skip(repo, rel, &failure(&err));
        return Ok(());
    }
    out.applied(repo, rel, how);
    remove_orig(cx, batch, out, f);
    Ok(())
}

// ---- commits (§6.6) -----------------------------------------------------------------------------

/// Applies the bundle: fast-forward, move or create a branch; logged before any ref moves.
fn apply_commits(cx: &Cx<'_>, c: &Commits, batch: &mut Batch) -> Result<Value, SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    let Some(bytes) = download(cx.core, cx.key, &c.id, c.size, c.chunk, &c.objs)? else {
        return Err(expired_error("the commits", &who(stream)));
    };
    if format!("bundle:{}", hex(&sha256(&bytes))) != c.id {
        return Err(damaged());
    }
    let top = &repo.top;
    let Some(b) = c.git_ref.strip_prefix("refs/heads/") else {
        return Err(SvcError::bad_param("commits"));
    };
    if !syncgit::ref_format_ok(top, &c.git_ref)? || !syncgit::valid_oid(&c.tip) {
        return Err(SvcError::bad_param("commits"));
    }
    if !syncgit::bundle_apply(repo, &bytes)? {
        let short: String = c.base.chars().take(7).collect();
        let msg = format!(
            "these commits need {short} first: fetch the branch (git fetch), then Get commits"
        );
        return Err(SvcError::new("E_BADPARAM", msg));
    }
    let tip = c.tip.as_str();
    let result = |how: &str, branch: &str| json!({"how": how, "branch": branch, "tip": tip});
    if repo.branch.as_deref() == Some(b) {
        match repo.head.as_deref() {
            Some(h) if h == tip => return Ok(result("have", b)),
            Some(h) if syncgit::is_ancestor(top, h, tip)? => {
                batch.ref_line(&c.git_ref, Some(h), tip, "ff")?;
                let mut args = vec!["merge", "--ff-only", "--no-autostash"];
                args.extend(["--no-stat", "-q", tip]);
                let out = syncgit::sgit(top, &args, None, syncgit::LONG)?;
                if out.code != 0 {
                    return Err(crate::git::git_fail("merge", &out));
                }
                return Ok(result("ff", b));
            }
            _ => {}
        }
    } else {
        let worktrees = syncgit::worktree_branches(top)?;
        let elsewhere = worktrees
            .iter()
            .any(|(dir, r)| *r == c.git_ref && !same_path(dir, top));
        if !elsewhere {
            if let Some(how) = move_ref(repo, batch, &c.git_ref, tip)? {
                return Ok(result(how, b));
            }
        }
    }
    let worktrees = syncgit::worktree_branches(top)?;
    let slug = syncgit::slug(&stream.name);
    for n in 1..=FROM_BRANCHES {
        let branch = if n == 1 {
            format!("{b}-from-{slug}")
        } else {
            format!("{b}-from-{slug}-{n}")
        };
        let full = format!("refs/heads/{branch}");
        if !syncgit::ref_format_ok(top, &full)? {
            return Err(SvcError::bad_param("commits"));
        }
        if worktrees.iter().any(|(_, r)| *r == full) {
            continue;
        }
        if let Some(how) = move_ref(repo, batch, &full, tip)? {
            return Ok(result(how, &branch));
        }
    }
    let msg = "no free branch name was found for the commits";
    Err(SvcError::new("E_GIT", msg))
}

/// A branch that is not checked out: created, fast-forwarded, already there, or `None` when it
/// went another way.
fn move_ref(
    repo: &RepoRef,
    batch: &mut Batch,
    name: &str,
    tip: &str,
) -> Result<Option<&'static str>, SvcError> {
    let top = &repo.top;
    match syncgit::rev_parse(top, name)? {
        None => {
            batch.ref_line(name, None, tip, "created")?;
            syncgit::update_ref(top, name, tip, &syncgit::zero_oid(&repo.hash))?;
            Ok(Some("created"))
        }
        Some(old) if old == tip => Ok(Some("have")),
        Some(old) if syncgit::is_ancestor(top, &old, tip)? => {
            batch.ref_line(name, Some(&old), tip, "moved")?;
            syncgit::update_ref(top, name, tip, &old)?;
            Ok(Some("moved"))
        }
        Some(_) => Ok(None),
    }
}

// ---- ff-prep and branch follow (2.4, C5.6, C5.8) ------------------------------------------------

/// What [`ff_prep`] did before a fast-forward: the paths reset, staged and in conflict, and its
/// apply-log batch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct FfPrep {
    pub reset: Vec<String>,
    pub staged: Vec<String>,
    pub conflicts: Vec<String>,
    pub batch: Option<String>,
}

/// Readies the work tree for `merge --ff-only` from `from` to `to` (C5.6).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn ff_prep(
    _core: &Arc<Core>,
    _repo: &crate::syncgit::RepoRef,
    _from: &str,
    _to: &str,
    _got: &std::collections::BTreeMap<String, String>,
    _mine: &dyn Fn(&str, &str) -> bool,
) -> Result<FfPrep, SvcError> {
    Ok(FfPrep::default())
}

/// What [`follow_branch`] works with (C5.8).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct FollowCx<'a> {
    pub core: &'a Arc<Core>,
    pub key: &'a crate::synckey::SyncKey,
    pub repo: &'a crate::syncgit::RepoRef,
    pub stream: &'a crate::syncfmt::StreamState,
    pub echo: &'a HashMap<String, Option<String>>,
    pub got: &'a std::collections::BTreeMap<String, String>,
    pub mine: &'a dyn Fn(&str, &str) -> bool,
    pub peer_name: &'a str,
}

/// The branch a followed peer is on now: `how` is "switched", "created", "fetched" or
/// "frombranch".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct Followed {
    pub branch: String,
    pub how: &'static str,
    pub reset: Vec<String>,
}

/// Follows the peer's branch switch (C5.8).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn follow_branch(_cx: &FollowCx<'_>) -> Result<Followed, SvcError> {
    Ok(Followed::default())
}

// ---- tests --------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syncfmt::BaseRef;
    use crate::syncgit::{test_ref, test_repo, tgit, twrite};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// Seals a blob's chunks with the test key into the test object map; returns its ids.
    fn test_store(o: &str, bytes: &[u8]) -> Vec<String> {
        let key = crate::synckey::test_key();
        let plan = syncfmt::plan_blob(&key, o, bytes.len() as u64, syncfmt::LIVE_CHUNK);
        let mut objects = lock(&TEST_OBJECTS);
        for (i, id) in plan.ids.iter().enumerate() {
            let i = u32::try_from(i).unwrap();
            let raw = crate::syncup::chunk_of(bytes, plan.chunk, i);
            let sealed = syncfmt::seal_chunk(&key, &plan, i, raw).unwrap();
            objects.insert(id.clone(), Some(sealed));
        }
        plan.ids
    }

    /// A stream with `files` (made with [`put`] / [`del`] / [`ren`]).
    fn stream(files: Vec<FileEntry>) -> StreamState {
        let mut s = StreamState {
            id: "0123456789abcdef".to_string(),
            source: "server".to_string(),
            machine: "01OTHERMACHINE000000000000".to_string(),
            name: "LAPTOP-A".to_string(),
            branch: "main".to_string(),
            hash: "sha1".to_string(),
            ..StreamState::default()
        };
        for f in files {
            s.files.insert(f.path.clone(), f);
        }
        s
    }

    /// The oid of `bytes` without storing it (Get must download it).
    fn oid_of(dir: &Path, bytes: &[u8]) -> String {
        syncgit::hash_bytes(dir, bytes, HashMode::AsPath("x")).unwrap()
    }

    /// A `put` of `theirs` over `base` (None: a new file), objects in the test map.
    fn put(dir: &Path, rel: &str, base: Option<&[u8]>, theirs: &[u8]) -> FileEntry {
        let t = oid_of(dir, theirs);
        let objs = test_store(&t, theirs);
        let base = base.map(|b| {
            let oid = oid_of(dir, b);
            BaseRef {
                objs: Some(test_store(&oid, b)),
                oid,
                size: b.len() as u64,
            }
        });
        FileEntry {
            path: rel.to_string(),
            op: "put".to_string(),
            orig: None,
            mode: Some("100644".to_string()),
            oid: Some(t),
            size: Some(theirs.len() as u64),
            chunk: Some(syncfmt::LIVE_CHUNK),
            objs: Some(objs),
            base,
            prev: None,
        }
    }

    fn del(dir: &Path, rel: &str, base: &[u8]) -> FileEntry {
        let mut e = put(dir, rel, Some(base), b"unused\n");
        e.op = "delete".to_string();
        (e.mode, e.oid, e.size, e.objs) = (None, None, None, None);
        e
    }

    fn ren(dir: &Path, rel: &str, orig: &str, base: &[u8], theirs: &[u8]) -> FileEntry {
        let mut e = put(dir, rel, Some(base), theirs);
        e.op = "rename".to_string();
        e.orig = Some(orig.to_string());
        e
    }

    fn states(core: &Core, repo: &RepoRef, s: &StreamState) -> BTreeMap<String, (State, String)> {
        let local = Local::load(repo, std::slice::from_ref(s)).unwrap();
        let mut out = BTreeMap::new();
        for c in classify_stream(core, repo, s, &local) {
            out.insert(c.rel, (c.state, c.reason.unwrap_or_default()));
        }
        out
    }

    fn lines(n: usize, change: Option<(usize, &str)>) -> Vec<u8> {
        let mut out = String::new();
        for i in 1..=n {
            match change {
                Some((at, text)) if at == i => out.push_str(text),
                _ => out.push_str(&format!("line {i}")),
            }
            out.push('\n');
        }
        out.into_bytes()
    }

    /// Ten lines with line `at` replaced.
    fn edit(at: usize, text: &str) -> Vec<u8> {
        lines(10, Some((at, text)))
    }

    fn req(paths: Option<&[&str]>) -> ApplyReq {
        ApplyReq {
            paths: paths.map(|p| p.iter().map(|s| s.to_string()).collect()),
            commits: false,
            choices: HashMap::new(),
            expect: HashMap::new(),
            ..Default::default()
        }
    }

    fn read(dir: &Path, rel: &str) -> Vec<u8> {
        std::fs::read(dir.join(rel)).unwrap()
    }

    /// The copy files of `stem` in `dir` (their names).
    fn copies(dir: &Path, stem: &str) -> Vec<String> {
        let prefix = format!("{stem} (website ");
        let mut out: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(&prefix))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn copy_names_and_local_times() {
        let stamp = "2024-12-25 1400";
        assert_eq!(
            copy_name("src/a.js", stamp, 1),
            "src/a (website 2024-12-25 1400).js"
        );
        assert_eq!(
            copy_name("a.js", stamp, 2),
            "a (website 2024-12-25 1400 2).js"
        );
        assert_eq!(copy_name(".env", "S", 1), ".env (website S)");
        let name = copy_name("x/archive.tar.gz", "S", 1);
        assert_eq!(name, "x/archive.tar (website S).gz");
        assert_eq!(copy_name("Makefile", "S", 99), "Makefile (website S 99)");
        assert_eq!(copy_stamp(1_735_135_200_000, 0), "2024-12-25 1400");
        assert_eq!(copy_stamp(1_735_135_200_000, 3600), "2024-12-25 1500");
        assert_eq!(copy_stamp(1_735_135_200_000, -15 * 3600), "2024-12-24 2300");
        assert_eq!(copy_stamp(0, 0), "1970-01-01 0000");
        assert_eq!(copy_stamp(951_782_400_000, 0), "2000-02-29 0000");
        let ident = "TermPocket <termpocket@localhost> 1735135200 +0100";
        assert_eq!(parse_offset(ident), Some(3600));
        assert_eq!(parse_offset("x <y> 1 -0530"), Some(-(5 * 3600 + 30 * 60)));
        assert_eq!(parse_offset("x <y> 1"), None);
        assert_eq!(parse_offset("x <y> 1 +01"), None);
    }

    #[test]
    fn the_website_copy_choice() {
        let files = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
        let Some(dir) = test_repo("get-copy", &files) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-copy-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        twrite(&dir, "m.txt", &ten);
        twrite(&dir, "x.txt", &ten);
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "ten"]);
        let repo = test_ref(&dir);
        twrite(&dir, "m.txt", &edit(1, "mine"));
        twrite(&dir, "x.txt", &edit(5, "mine"));
        twrite(&dir, "b.txt", b"changed here\n");
        twrite(&dir, "d.txt", b"changed here too\n");
        // b.txt: the website's base is not in this repository and was not uploaded.
        let mut missing = put(&dir, "b.txt", None, b"web b\n");
        missing.base = Some(BaseRef {
            oid: oid_of(&dir, b"a base this repository never had\n"),
            size: 33,
            objs: None,
        });
        let mut s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"web a\n"),
            put(&dir, "m.txt", Some(&ten), &edit(10, "web")),
            put(&dir, "x.txt", Some(&ten), &edit(5, "web")),
            missing,
            del(&dir, "d.txt", b"d.txt\n"),
            put(&dir, "c.txt", Some(b"c.txt\n"), b"c.txt\n"),
            put(&dir, "e.txt", Some(b"e.txt\n"), b"web e\n"),
        ]);
        s.source = "web".to_string();
        s.at = 1_735_135_200_000;
        // e.txt has unsaved changes in an editor here.
        crate::buffer::test_hold(&w, &repo.abs("e.txt"));
        let all = [
            "a.txt", "m.txt", "x.txt", "b.txt", "d.txt", "c.txt", "e.txt",
        ];
        let mut r = req(Some(&all));
        for p in all {
            r.choices.insert(p.to_string(), COPY.to_string());
        }
        let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
        let how = |list: &str, rel: &str, field: &str| -> String {
            let path = display(&repo.abs(rel));
            let items = out[list].as_array().unwrap();
            let item = items.iter().find(|i| i["path"] == path.as_str());
            item.map(|i| i[field].as_str().unwrap_or("").to_string())
                .unwrap_or_default()
        };
        // Clean: written; a clean merge stays a merge.
        assert_eq!(how("applied", "a.txt", "how"), "clean", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"web a\n");
        assert_eq!(how("applied", "m.txt", "how"), "merge", "{out}");
        // A conflict, a missing base and an unsaved editor: copies, the files stay.
        for rel in ["x.txt", "b.txt", "e.txt"] {
            assert_eq!(how("applied", rel, "how"), "copy", "{rel}: {out}");
            assert!(how("applied", rel, "copy").contains(" (website "), "{out}");
        }
        assert_eq!(read(&dir, "x.txt"), edit(5, "mine"));
        assert_eq!(read(&dir, "b.txt"), b"changed here\n");
        assert_eq!(read(&dir, "e.txt"), b"e.txt\n");
        let x = copies(&dir, "x");
        assert_eq!(x.len(), 1, "{x:?}");
        assert!(x[0].ends_with(").txt"), "{x:?}");
        assert_eq!(read(&dir, &x[0]), edit(5, "web"));
        assert_eq!(read(&dir, &copies(&dir, "e")[0]), b"web e\n");
        // The website deleted a file changed here: kept. The same content: same.
        assert_eq!(how("skipped", "d.txt", "reason"), "kept", "{out}");
        assert_eq!(read(&dir, "d.txt"), b"changed here too\n");
        assert_eq!(how("skipped", "c.txt", "reason"), "have", "{out}");
        // Again: the first copy name is taken, so " 2".
        let mut again = req(Some(&["x.txt"]));
        again.choices.insert("x.txt".to_string(), COPY.to_string());
        let out2 = apply(&core, &w, &repo, &key, &s, &again).unwrap();
        assert_eq!(out2["applied"][0]["how"], "copy", "{out2}");
        let x = copies(&dir, "x");
        assert_eq!(x.len(), 2, "{x:?}");
        assert!(x.iter().any(|n| n.ends_with(" 2).txt")), "{x:?}");
        // Undo removes the copies again.
        applylog::undo(&w, &repo, None, false).unwrap();
        assert_eq!(copies(&dir, "x").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_all_and_case_collisions() {
        let Some(dir) = test_repo("get-copy-all", &["a.txt", "g.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-copy-all-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let repo = test_ref(&dir);
        // Another branch is checked out: even a clean file only goes to a copy, a delete stays.
        let s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"web a\n"),
            del(&dir, "g.txt", b"g.txt\n"),
        ]);
        let mut r = req(Some(&["a.txt", "g.txt"]));
        for p in ["a.txt", "g.txt"] {
            r.choices.insert(p.to_string(), COPY_ALL.to_string());
        }
        let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
        assert_eq!(out["applied"][0]["how"], "copy", "{out}");
        assert_eq!(out["skipped"][0]["reason"], "kept", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"a.txt\n");
        assert!(dir.join("g.txt").exists());
        if cfg!(any(windows, target_os = "macos")) {
            // Two website files that differ only in case: copies, not an overwrite.
            let s = stream(vec![
                put(&dir, "K.txt", None, b"upper\n"),
                put(&dir, "k.txt", None, b"lower\n"),
            ]);
            let mut r = req(Some(&["K.txt", "k.txt"]));
            for p in ["K.txt", "k.txt"] {
                r.choices.insert(p.to_string(), COPY.to_string());
            }
            let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
            let applied = out["applied"].as_array().unwrap();
            assert!(applied.iter().all(|a| a["how"] == "copy"), "{out}");
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_clean_writes_only_clean_files() {
        let Some(dir) = test_repo("get-copy-clean", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-copy-clean-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        twrite(&dir, "m.txt", &ten);
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "ten"]);
        let repo = test_ref(&dir);
        twrite(&dir, "m.txt", &edit(1, "mine"));
        // Before a key rotation: a clean file is written; a change that would merge cleanly
        // only goes to a copy.
        let mut s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"web a\n"),
            put(&dir, "m.txt", Some(&ten), &edit(10, "web")),
        ]);
        s.source = "web".to_string();
        let mut r = req(Some(&["a.txt", "m.txt"]));
        for p in ["a.txt", "m.txt"] {
            r.choices.insert(p.to_string(), COPY_CLEAN.to_string());
        }
        let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
        let applied = out["applied"].as_array().unwrap();
        let how = |rel: &str| {
            let path = display(&repo.abs(rel));
            let item = applied.iter().find(|i| i["path"] == path.as_str());
            item.map_or(Value::Null, |i| i["how"].clone())
        };
        assert_eq!(how("a.txt"), "clean", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"web a\n");
        assert_eq!(how("m.txt"), "copy", "{out}");
        assert_eq!(read(&dir, "m.txt"), edit(1, "mine"));
        let m = copies(&dir, "m");
        assert_eq!(m.len(), 1, "{m:?}");
        assert_eq!(read(&dir, &m[0]), edit(10, "web"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_rule_table() {
        let mut e = FileEntry {
            path: "a".to_string(),
            op: "put".to_string(),
            orig: None,
            mode: None,
            oid: Some("t".to_string()),
            size: None,
            chunk: None,
            objs: None,
            base: Some(BaseRef {
                oid: "b".to_string(),
                size: 0,
                objs: None,
            }),
            prev: None,
        };
        let r = |e: &FileEntry, l: Option<&str>, lo: Option<&str>| rule("a", e, l, lo, "PC");
        assert_eq!(r(&e, Some("t"), None), Rule::Have);
        assert_eq!(r(&e, Some("b"), None), Rule::Clean);
        let merge = Rule::Merge {
            mine: "l".to_string(),
            base: Some("b".to_string()),
        };
        assert_eq!(r(&e, Some("l"), None), merge);
        let gone_here = Rule::Conflict("deleted here, changed on PC".to_string());
        assert_eq!(r(&e, None, None), gone_here);
        e.op = "delete".to_string();
        assert_eq!(r(&e, None, None), Rule::Have);
        assert_eq!(r(&e, Some("b"), None), Rule::Clean);
        assert!(matches!(r(&e, Some("l"), None), Rule::Conflict(_)));
        e.op = "rename".to_string();
        assert_eq!(r(&e, Some("t"), None), Rule::Have);
        assert!(matches!(r(&e, Some("x"), None), Rule::Conflict(m) if m.contains("already")));
        assert_eq!(r(&e, None, Some("b")), Rule::Clean);
        assert!(matches!(r(&e, None, None), Rule::Conflict(m) if m.contains("renamed on PC")));
        assert!(matches!(r(&e, None, Some("l")), Rule::Merge { .. }));
        e.op = "put".to_string();
        e.base = None;
        assert_eq!(r(&e, None, None), Rule::Clean, "new file");
        let addadd = Rule::Merge {
            mine: "l".to_string(),
            base: None,
        };
        assert_eq!(r(&e, Some("l"), None), addadd);
    }

    #[test]
    fn the_classification_table() {
        let files = ["have.txt", "clean.txt", "gone.txt", "del.txt"];
        let Some(dir) = test_repo("get-classes", &files) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-classes-core");
        let ten = lines(10, None);
        for f in ["both.txt", "same.txt", "orig.txt", "edited-orig.txt"] {
            twrite(&dir, f, &ten);
        }
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "ten"]);
        let repo = test_ref(&dir);
        twrite(&dir, "both.txt", &edit(1, "mine at the top"));
        twrite(&dir, "same.txt", &edit(5, "mine in the middle"));
        std::fs::remove_file(dir.join("gone.txt")).unwrap();
        twrite(&dir, "del.txt", b"edited here\n");
        twrite(&dir, "edited-orig.txt", &edit(1, "edited here first"));
        twrite(&dir, "addadd.txt", b"added here\n");
        twrite(&dir, "taken.txt", b"already here\n");
        twrite(&dir, "bin.dat", b"\0mine");
        let x10 = edit(10, "x");
        let s = stream(vec![
            put(&dir, "have.txt", Some(b"have.txt\n"), b"have.txt\n"),
            put(&dir, "clean.txt", Some(b"clean.txt\n"), b"theirs\n"),
            put(&dir, "both.txt", Some(&ten), &edit(10, "theirs, end")),
            put(&dir, "same.txt", Some(&ten), &edit(5, "theirs, middle")),
            put(&dir, "gone.txt", Some(b"gone.txt\n"), b"changed there\n"),
            del(&dir, "del.txt", b"del.txt\n"),
            put(&dir, "new.txt", None, b"brand new\n"),
            put(&dir, "addadd.txt", None, b"added there\n"),
            ren(&dir, "moved.txt", "orig.txt", &ten, &ten),
            ren(&dir, "moved2.txt", "edited-orig.txt", &ten, &x10),
            ren(&dir, "taken.txt", "orig.txt", &ten, &ten),
            put(&dir, "bin.dat", Some(b"\0base"), b"\0theirs"),
            put(&dir, "../x", None, b"x\n"),
        ]);
        let got = states(&core, &repo, &s);
        let st = |rel: &str| got.get(rel).map(|x| x.0);
        assert_eq!(st("have.txt"), Some(State::Have));
        assert_eq!(st("clean.txt"), Some(State::Clean));
        assert_eq!(st("new.txt"), Some(State::Clean));
        assert_eq!(st("moved.txt"), Some(State::Clean), "rename clean");
        assert_eq!(st("both.txt"), Some(State::Check), "not merged yet");
        assert_eq!(st("gone.txt"), Some(State::Conflict), "modify/delete");
        assert_eq!(st("del.txt"), Some(State::Conflict), "delete/modify");
        assert_eq!(st("taken.txt"), Some(State::Conflict));
        let taken = &got["taken.txt"].1;
        assert!(taken.contains("already exists"), "{taken}");
        assert_eq!(st("addadd.txt"), Some(State::Check));
        assert_eq!(got["addadd.txt"].1, "added on both computers");
        assert_eq!(st("moved2.txt"), Some(State::Check));
        assert_eq!(st("../x"), None, "dropped");
        // The background check's merges (run here directly).
        let key = crate::synckey::test_key();
        let local = Local::load(&repo, std::slice::from_ref(&s)).unwrap();
        for c in classify_stream(&core, &repo, &s, &local) {
            let Some(triple) = c.triple else {
                continue;
            };
            let entry = s.files[&c.rel].clone();
            let item = CheckItem {
                mine_rel: mine_rel(&c.rel, &entry).to_string(),
                entry,
                triple,
            };
            let merged = check_one(&core, &key, &repo, &s, &item).unwrap();
            assert!(merged, "{}", c.rel);
        }
        let got = states(&core, &repo, &s);
        let st = |rel: &str| got.get(rel).map(|x| x.0);
        assert_eq!(st("both.txt"), Some(State::Merge));
        assert_eq!(st("same.txt"), Some(State::Conflict), "same line");
        assert_eq!(st("moved2.txt"), Some(State::Merge));
        assert_eq!(st("addadd.txt"), Some(State::Conflict));
        assert_eq!(st("bin.dat"), Some(State::Conflict));
        assert_eq!(got["bin.dat"].1, "a binary file");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn outside_sparse_expired_base_missing_and_case() {
        let Some(dir) = test_repo("get-outside", &["src/a.txt", "docs/b.txt", "c.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-outside-core");
        let key = crate::synckey::test_key();
        // The workspace is `src` only.
        let mut repo = test_ref(&dir);
        repo.sub = "src".to_string();
        let expired = put(&dir, "src/expired.txt", None, b"expired\n");
        let objs = expired.objs.clone().unwrap();
        lock(&TEST_OBJECTS).insert(objs[0].clone(), None);
        let t = expired.oid.clone().unwrap();
        let fetched = download(&core, &key, &t, 8, syncfmt::LIVE_CHUNK, &objs).unwrap();
        assert!(fetched.is_none(), "404: expired");
        twrite(&dir, "src/a.txt", b"edited\n");
        let mut a = put(&dir, "src/a.txt", Some(b"src/a.txt\n"), b"theirs\n");
        // A base that is neither uploaded nor here.
        a.base = Some(BaseRef {
            oid: "1".repeat(40),
            size: 3,
            objs: None,
        });
        let s = stream(vec![put(&dir, "docs/b.txt", None, b"x\n"), expired, a]);
        let got = states(&core, &repo, &s);
        assert_eq!(got["docs/b.txt"].0, State::Outside);
        assert_eq!(got["src/expired.txt"].0, State::Expired);
        assert_eq!(got["src/a.txt"], (State::Conflict, NO_BASE.to_string()));
        // Get of a file outside the folder: skipped, nothing written.
        let w = crate::fs::test_workspace(vec![dir.join("src")]);
        let only_b = req(Some(&["docs/b.txt"]));
        let out = apply(&core, &w, &repo, &key, &s, &only_b).unwrap();
        assert_eq!(out["skipped"][0]["reason"], "outside", "{out}");
        assert_eq!(read(&dir, "docs/b.txt"), b"docs/b.txt\n");
        // Get all names it too.
        let all = apply(&core, &w, &repo, &key, &s, &req(None)).unwrap();
        assert_eq!(all["skipped"][0]["reason"], "outside", "{all}");
        // A sparse checkout: c.txt is skip-worktree.
        let repo = test_ref(&dir);
        tgit(&dir, &["update-index", "--skip-worktree", "c.txt"]);
        let s = stream(vec![put(&dir, "c.txt", Some(b"c.txt\n"), b"theirs\n")]);
        let got = states(&core, &repo, &s);
        let sparse = "outside your sparse checkout".to_string();
        assert_eq!(got["c.txt"], (State::Outside, sparse));
        // Two entries that differ only in case.
        if cfg!(any(windows, target_os = "macos")) {
            let s = stream(vec![
                put(&dir, "Up.txt", None, b"1\n"),
                put(&dir, "up.txt", None, b"2\n"),
            ]);
            let got = states(&core, &repo, &s);
            assert_eq!(got["Up.txt"].0, State::Conflict);
            assert_eq!(got["up.txt"].0, State::Conflict);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_writes_merges_markers_and_checks() {
        let Some(dir) = test_repo("get-apply", &["a.txt", "b.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-apply-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        for f in ["m.txt", "x.txt"] {
            twrite(&dir, f, &ten);
        }
        twrite(&dir, ".gitattributes", b"*.crlf text eol=crlf\n");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "ten"]);
        let repo = test_ref(&dir);
        twrite(&dir, "m.txt", &lines(10, Some((1, "mine"))));
        twrite(&dir, "x.txt", &lines(10, Some((5, "mine"))));
        let s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"theirs a\n"),
            put(&dir, "w.crlf", None, b"one\ntwo\n"),
            put(&dir, "m.txt", Some(&ten), &edit(10, "theirs")),
            put(&dir, "x.txt", Some(&ten), &edit(5, "theirs")),
            del(&dir, "b.txt", b"b.txt\n"),
        ]);
        // `expect` mismatch on one path: E_CONFLICT with the current oid, nothing written.
        let mut one = req(Some(&["a.txt"]));
        one.expect.insert("a.txt".to_string(), Some("0".repeat(40)));
        let e = apply(&core, &w, &repo, &key, &s, &one).err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        assert_eq!(e.data.unwrap()["oid"], oid_of(&dir, b"a.txt\n").as_str());
        assert_eq!(read(&dir, "a.txt"), b"a.txt\n");
        // Clean, CRLF by attributes, merge, delete; x.txt conflicts.
        let all = req(Some(&["a.txt", "w.crlf", "m.txt", "x.txt", "b.txt"]));
        let r = apply(&core, &w, &repo, &key, &s, &all).unwrap();
        assert_eq!(read(&dir, "a.txt"), b"theirs a\n");
        assert_eq!(read(&dir, "w.crlf"), b"one\r\ntwo\r\n");
        let m = String::from_utf8(read(&dir, "m.txt")).unwrap();
        assert!(m.starts_with("mine\n") && m.ends_with("theirs\n"), "{m}");
        assert!(!dir.join("b.txt").exists());
        assert_eq!(r["conflicts"].as_array().unwrap().len(), 1, "{r}");
        assert!(r["batch"].as_str().unwrap().starts_with("b_"));
        let applied = r["applied"].as_array().unwrap();
        let hows: BTreeSet<&str> = applied.iter().filter_map(|a| a["how"].as_str()).collect();
        assert_eq!(hows, BTreeSet::from(["clean", "merge", "deleted"]));
        // The follow-up of the same Get: markers with the PC names.
        let mut follow = req(Some(&["x.txt"]));
        let markers = "markers".to_string();
        follow.choices.insert("x.txt".to_string(), markers);
        follow.group = r["group"].as_str().map(str::to_string);
        let r2 = apply(&core, &w, &repo, &key, &s, &follow).unwrap();
        assert_eq!(r2["applied"][0]["how"], "markers", "{r2}");
        let x = String::from_utf8(read(&dir, "x.txt")).unwrap();
        assert!(x.contains("||||||| original"), "{x}");
        assert!(x.contains(">>>>>>> LAPTOP-A"), "{x}");
        let local = Local::load(&repo, std::slice::from_ref(&s)).unwrap();
        let c = classify_stream(&core, &repo, &s, &local);
        let xs = c.iter().find(|c| c.rel == "x.txt").unwrap();
        assert_eq!(xs.state, State::Markers);
        // A wrong group is refused.
        let mut wrong = req(Some(&["x.txt"]));
        wrong.group = Some("b_0000000000000000".to_string());
        let e = apply(&core, &w, &repo, &key, &s, &wrong).err().unwrap();
        assert_eq!(e.code, "E_BADPARAM");
        // Undo get undoes both batches of the group.
        let u = applylog::undo(&w, &repo, None, false).unwrap();
        assert_eq!(u["restored"].as_array().unwrap().len(), 5, "{u}");
        assert_eq!(read(&dir, "a.txt"), b"a.txt\n");
        assert_eq!(read(&dir, "b.txt"), b"b.txt\n");
        assert_eq!(read(&dir, "x.txt"), lines(10, Some((5, "mine"))));
        assert!(!dir.join("w.crlf").exists());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_mine_theirs_stamps_and_failures() {
        let Some(dir) = test_repo("get-guards", &["a.txt", "b.txt", "c.txt", "d.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-guards-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let repo = test_ref(&dir);
        twrite(&dir, "a.txt", b"mine\n");
        let broken = put(&dir, "d.txt", Some(b"d.txt\n"), b"theirs d, damaged\n");
        let damaged_id = broken.objs.as_ref().unwrap()[0].clone();
        lock(&TEST_OBJECTS).insert(damaged_id, Some(vec![7u8; 64]));
        let s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"theirs\n"),
            put(&dir, "b.txt", Some(b"b.txt\n"), b"theirs b\n"),
            put(&dir, "c.txt", Some(b"c.txt\n"), b"theirs c\n"),
            broken,
        ]);
        let mut inbox = BTreeMap::new();
        inbox.insert(s.id.clone(), s.clone());
        syncstore::put_streams(&core, inbox);
        // mine: nothing written, reported as `mine`.
        let mut r = req(Some(&["a.txt"]));
        r.choices.insert("a.txt".to_string(), "mine".to_string());
        let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
        assert_eq!(out["skipped"][0]["reason"], "mine", "{out}");
        assert!(out["batch"].is_null());
        assert_eq!(read(&dir, "a.txt"), b"mine\n");
        // theirs over a conflict.
        r.choices.insert("a.txt".to_string(), "theirs".to_string());
        let out = apply(&core, &w, &repo, &key, &s, &r).unwrap();
        assert_eq!(out["applied"][0]["how"], "theirs", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"theirs\n");
        // The file changes between the read and the replace: skipped, untouched.
        fn touch(p: &Path) {
            std::fs::write(p, b"changed meanwhile, longer\n").unwrap();
        }
        *lock(&BEFORE_WRITE) = Some((repo.abs("b.txt"), touch));
        let bc = req(Some(&["b.txt", "c.txt"]));
        let out = apply(&core, &w, &repo, &key, &s, &bc).unwrap();
        *lock(&BEFORE_WRITE) = None;
        let reason = &out["skipped"][0]["reason"];
        assert_eq!(reason, "changed since you looked", "{out}");
        assert_eq!(read(&dir, "b.txt"), b"changed meanwhile, longer\n");
        assert_eq!(read(&dir, "c.txt"), b"theirs c\n");
        // A damaged object in a Get of several files: that file fails, the others are written.
        twrite(&dir, "c.txt", b"c.txt\n");
        let dc = req(Some(&["d.txt", "c.txt"]));
        let out = apply(&core, &w, &repo, &key, &s, &dc).unwrap();
        let reason = out["skipped"][0]["reason"].as_str();
        let reason = reason.unwrap_or_default().to_string();
        assert!(reason.starts_with("failed:"), "{out}");
        assert_eq!(read(&dir, "d.txt"), b"d.txt\n");
        assert_eq!(read(&dir, "c.txt"), b"theirs c\n");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn apply_never_writes_through_links_and_keeps_exec_bits() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = test_repo("get-links", &["a.txt", "real/x.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-links-core");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let key = crate::synckey::test_key();
        let repo = test_ref(&dir);
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(dir.join("real/x.txt"), dir.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("linked")).unwrap();
        let mut run = put(&dir, "run.sh", None, b"#!/bin/sh\n");
        run.mode = Some("100755".to_string());
        let s = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"theirs\n"),
            put(&dir, "linked/x.txt", None, b"theirs\n"),
            run,
        ]);
        let paths = req(Some(&["a.txt", "linked/x.txt", "run.sh"]));
        let out = apply(&core, &w, &repo, &key, &s, &paths).unwrap();
        assert_eq!(out["conflicts"].as_array().unwrap().len(), 2, "{out}");
        assert_eq!(read(&dir, "real/x.txt"), b"real/x.txt\n");
        let meta = std::fs::metadata(dir.join("run.sh")).unwrap();
        let mode = meta.permissions().mode();
        assert_ne!(mode & 0o111, 0);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A stream with the commits `src` has above its upstream.
    fn commits_stream(src: &Path) -> StreamState {
        let b = crate::syncup::make_bundle(&test_ref(src)).unwrap();
        let o = format!("bundle:{}", hex(&sha256(&b.bytes)));
        let objs = test_store(&o, &b.bytes);
        let mut s = stream(Vec::new());
        s.commits = Some(Commits {
            id: o,
            size: b.bytes.len() as u64,
            chunk: syncfmt::LIVE_CHUNK,
            objs,
            base: b.base,
            tip: b.tip,
            git_ref: "refs/heads/main".to_string(),
            count: u32::try_from(b.count).unwrap(),
            subjects: b.subjects,
        });
        s
    }

    fn clone_of(bare: &Path, name: &str) -> PathBuf {
        let dir = bare.with_file_name(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bare_s = bare.to_string_lossy().into_owned();
        let dir_s = dir.to_string_lossy().into_owned();
        let args = ["clone", "-q", bare_s.as_str(), dir_s.as_str()];
        tgit(bare.parent().unwrap(), &args);
        dir
    }

    fn commits_req() -> ApplyReq {
        let mut r = req(Some(&[]));
        r.commits = true;
        r
    }

    #[test]
    fn get_commits_ff_refusals_and_branches() {
        let Some((bare, src)) = syncgit::test_pushed("get-commits") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-commits-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-commits-b");
        tgit(&dir, &["config", "merge.autoStash", "true"]);
        for n in 1..=2 {
            twrite(&src, "a.txt", format!("v{n}\n").as_bytes());
            tgit(&src, &["commit", "-q", "-am", &format!("Change {n}")]);
        }
        let s = commits_stream(&src);
        let tip = s.commits.as_ref().unwrap().tip.clone();
        let head0 = tgit(&dir, &["rev-parse", "HEAD"]);
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let r = commits_req();
        let get = |r: &ApplyReq| apply(&core, &w, &test_ref(&dir), &key, &s, r);
        // A local change in a file the commits touch (merge.autoStash on): E_GIT, nothing moved.
        twrite(&dir, "a.txt", b"local edit\n");
        let e = get(&r).err().unwrap();
        assert_eq!(e.code, "E_GIT", "{}", e.message);
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head0);
        assert_eq!(read(&dir, "a.txt"), b"local edit\n");
        assert_eq!(tgit(&dir, &["stash", "list"]), "", "no stash entry");
        // Clean: a fast-forward, and Undo moves it back.
        tgit(&dir, &["checkout", "-q", "--", "a.txt"]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        let u = applylog::undo(&w, &test_ref(&dir), None, false).unwrap();
        assert_eq!(u["refs"].as_array().map(Vec::len), Some(1), "{u}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head0);
        // Diverged: a `-from-` branch, then `have` on the next Get.
        twrite(&dir, "b.txt", b"local commit\n");
        tgit(&dir, &["add", "b.txt"]);
        tgit(&dir, &["commit", "-q", "-m", "local"]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "created", "{out}");
        assert_eq!(out["commits"]["branch"], "main-from-laptop-a");
        let made = syncgit::rev_parse(&dir, "refs/heads/main-from-laptop-a").unwrap();
        assert_eq!(made.as_deref(), Some(tip.as_str()));
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "have", "{out}");
        // A repository without the base.
        let lone = test_repo("get-commits-lone", &["z.txt"]).unwrap();
        let wl = crate::fs::test_workspace(vec![lone.clone()]);
        let lone_ref = test_ref(&lone);
        let res = apply(&core, &wl, &lone_ref, &key, &s, &r);
        let e = res.err().unwrap();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(e.message.contains("need"), "{}", e.message);
        for d in [&dir, &src, &bare, &lone, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn commits_into_a_branch_checked_out_elsewhere() {
        let Some((bare, src)) = syncgit::test_pushed("get-wt") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-wt-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-wt-b");
        twrite(&src, "a.txt", b"v1\n");
        tgit(&src, &["commit", "-q", "-am", "Change"]);
        let s = commits_stream(&src);
        // This worktree is on another branch; `main` is checked out in a linked worktree.
        tgit(&dir, &["checkout", "-q", "-b", "side"]);
        let linked = dir.with_file_name(format!("tp-svc-get-wt-linked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&linked);
        let linked_s = linked.to_string_lossy().into_owned();
        let add = ["worktree", "add", "-q", linked_s.as_str(), "main"];
        tgit(&dir, &add);
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &commits_req()).unwrap();
        assert_eq!(out["commits"]["branch"], "main-from-laptop-a", "{out}");
        assert_eq!(out["commits"]["how"], "created");
        for d in [&dir, &src, &bare, &linked, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    fn mtime(dir: &Path, rel: &str) -> std::time::SystemTime {
        let meta = std::fs::metadata(dir.join(rel)).unwrap();
        meta.modified().unwrap()
    }

    /// E1: a file changed and a file made on the source are copied here, then committed there:
    /// the Get of those commits fast-forwards and writes neither file again.
    #[test]
    fn commit_after_copy_fast_forwards() {
        let Some((bare, src)) = syncgit::test_pushed("get-copy-ff") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-copy-ff-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-copy-ff-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        // The source changes a.txt and makes b.txt (not committed); this computer gets both.
        twrite(&src, "a.txt", b"a, changed\n");
        twrite(&src, "b.txt", b"b, new\n");
        let files = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"a, changed\n"),
            put(&dir, "b.txt", None, b"b, new\n"),
        ]);
        let both = req(Some(&["a.txt", "b.txt"]));
        let out = apply(&core, &w, &test_ref(&dir), &key, &files, &both).unwrap();
        assert_eq!(out["applied"].as_array().map(Vec::len), Some(2), "{out}");
        let before = (mtime(&dir, "a.txt"), mtime(&dir, "b.txt"));
        // The source commits them: the next Get brings a commit with the same content.
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "The copied files"]);
        let s = commits_stream(&src);
        let tip = s.commits.as_ref().unwrap().tip.clone();
        let out = match apply(&core, &w, &test_ref(&dir), &key, &s, &commits_req()) {
            Ok(out) => out,
            Err(e) => panic!("no fast-forward: {}: {}", e.code, e.message),
        };
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(out["conflicts"].as_array().map(Vec::len), Some(0), "{out}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        assert_eq!(read(&dir, "a.txt"), b"a, changed\n");
        assert_eq!(read(&dir, "b.txt"), b"b, new\n");
        // Staged, not written again.
        let after = (mtime(&dir, "a.txt"), mtime(&dir, "b.txt"));
        assert_eq!(before, after, "a.txt and b.txt were written again");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn preview_shows_theirs_the_base_and_the_merge() {
        let Some(dir) = test_repo("get-preview", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-preview-core");
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        twrite(&dir, "a.txt", &ten);
        tgit(&dir, &["commit", "-q", "-am", "ten"]);
        twrite(&dir, "a.txt", &lines(10, Some((1, "mine"))));
        let repo = test_ref(&dir);
        let a = put(&dir, "a.txt", Some(&ten), &edit(10, "theirs"));
        let s = stream(vec![a]);
        let t = preview(&core, &key, &repo, &s, "a.txt", "theirs").unwrap();
        let content = t["content"].as_str().unwrap();
        assert!(content.ends_with("theirs\n"), "{t}");
        let m = preview(&core, &key, &repo, &s, "a.txt", "merged").unwrap();
        assert_eq!(m["conflicts"], 0);
        let text = m["content"].as_str().unwrap();
        assert!(text.starts_with("mine\n"), "{text}");
        assert!(text.ends_with("theirs\n"), "{text}");
        let b = preview(&core, &key, &repo, &s, "a.txt", "base").unwrap();
        assert_eq!(b["content"].as_str().unwrap().as_bytes(), &ten[..]);
        let missing = preview(&core, &key, &repo, &s, "nope.txt", "theirs");
        let e = missing.err().unwrap();
        assert_eq!(e.code, "E_NOTFOUND");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }
}
