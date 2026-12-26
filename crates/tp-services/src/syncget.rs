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
    let prev = e.prev.as_deref();
    // With `prev` (2.4, C5.3) only what the uploader last got from here counts as unchanged here,
    // and it is the merge base: the uploader's HEAD version never is (a revert to HEAD here must
    // not be undone).
    let unchanged = |x: Option<&str>| match prev {
        Some(p) => x == Some(p),
        None => x == b,
    };
    let base = base_oid(e);
    let merge = |mine: &str| Rule::Merge {
        mine: mine.to_string(),
        base: base.map(str::to_string),
    };
    match e.op.as_str() {
        "delete" => {
            if l.is_none() {
                Rule::Have
            } else if l == prev || l == b {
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
            } else if unchanged(lo) {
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
            } else if unchanged(l) {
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

/// The version a merge starts from: `prev` when the uploader names it (C5.3), else its HEAD
/// version (`None`: an empty base).
fn base_oid(e: &FileEntry) -> Option<&str> {
    match &e.prev {
        Some(p) => Some(p.as_str()),
        None => e.base.as_ref().map(|b| b.oid.as_str()),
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
                if let Some(p) = &e.prev {
                    bases.insert(p.clone());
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
            // `prev` is never downloaded: it must be here (C5.3).
            let uploaded = e.base.as_ref().and_then(|x| x.objs.as_ref());
            let Some(objs) = uploaded.filter(|_| e.prev.is_none()) else {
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
            Some(at) => ff_from(top, &at, c),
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

/// Branch tip `at` can fast-forward to the commits: it is their base or behind it, or it is
/// ahead of the base on the way to the tip (R3A1): an earlier upload's commits got here, and
/// each bundle starts at the uploader's upstream. While the tip is not here that is taken to be
/// so; the auto Get then gets the bundle and moves nothing when it is not ([`ApplyReq::auto`]).
fn ff_from(top: &Path, at: &str, c: &Commits) -> Result<bool, SvcError> {
    if at == c.base || syncgit::is_ancestor(top, at, &c.base)? {
        return Ok(true);
    }
    if !syncgit::is_ancestor(top, &c.base, at)? {
        return Ok(false);
    }
    match syncgit::rev_parse(top, &format!("{}^{{commit}}", c.tip))? {
        Some(_) => syncgit::is_ancestor(top, at, &c.tip),
        None => Ok(true),
    }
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
/// stored). With `prev` (C5.3) that version, from this repository only. `Ok(None)`: not
/// available.
fn base_bytes(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    e: &FileEntry,
) -> Result<Option<Vec<u8>>, SvcError> {
    if let Some(p) = &e.prev {
        return syncgit::read_blob(&repo.top, p);
    }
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
            let Some(b) = base_oid(e) else {
                return Ok(show_value(&shown, which, None));
            };
            if base_bytes(core, key, repo, e)?.is_none() {
                if e.prev.is_some() {
                    return Err(SvcError::new("E_NOTFOUND", NO_BASE));
                }
                return Err(expired_error(rel, &name));
            }
            let os = syncgit::os_form(&repo.top, rel, b)?;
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
    let b = base_oid(e).unwrap_or_default();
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
    /// The versions this computer uploaded, per path (2.4, `Runtime.mine`; `None`: a delete):
    /// ff-prep's rule 2 (C5.6).
    pub mine: HashMap<String, Vec<Option<String>>>,
    /// What the Get step received from the uploader per path (2.4, `Runtime.got` and `echo`;
    /// `None`: a delete): ff-prep's rule 2b, the uploader's own older version (C5.6).
    pub received: HashMap<String, Option<String>>,
    /// The auto Get (R3A1): commits that cannot fast-forward the checked-out branch go nowhere
    /// ("how": "branch"), never to a `<b>-from-<slug>` branch.
    pub auto: bool,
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

    /// A conflict with its reason (ff-prep, C5.6).
    fn conflict_why(&mut self, repo: &RepoRef, rel: &str, reason: &str) {
        let path = display(&repo.abs(rel));
        let entry = json!({"path": path, "binary": false, "reason": reason});
        self.conflicts.push(entry);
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
    /// [`ApplyReq::mine`].
    mine: &'a HashMap<String, Vec<Option<String>>>,
    /// [`ApplyReq::received`].
    received: &'a HashMap<String, Option<String>>,
    /// [`ApplyReq::auto`].
    auto: bool,
}

impl Cx<'_> {
    /// This computer uploaded `oid` at `rel` (ff-prep's rule 2).
    fn is_mine(&self, rel: &str, oid: &str) -> bool {
        let list = self.mine.get(rel);
        list.is_some_and(|l| l.iter().any(|o| o.as_deref() == Some(oid)))
    }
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
        mine: &req.mine,
        received: &req.received,
        auto: req.auto,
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
        (Some(c), true) => Some(apply_commits(&cx, c, &mut batch, &mut out)?),
        (None, true) if req.commits => return Err(SvcError::bad_param("commits")),
        _ => None,
    };
    // A commits conflict moves nothing and writes nothing (C5.6): the files wait for the commits
    // too, as their versions are based on them (a merge here would drop what the commits change).
    let how = commits.as_ref().and_then(|c| c.get("how"));
    let waits = how.and_then(Value::as_str) == Some("conflict");
    let reason = format!("waits for the commits from {}", who(stream));
    if waits {
        let listed: HashSet<String> = out
            .conflicts
            .iter()
            .filter_map(|c| c.get("path").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        for rel in checked.drain(..) {
            if !listed.contains(&display(&repo.abs(&rel))) {
                out.skip(repo, &rel, &reason);
            }
        }
    }
    // The uploader's HEAD is not here (its commits went to another branch, or a fetch of them
    // failed): a file merged against its HEAD version would lose what they change (R2A4).
    let behind = !waits && head_behind(repo, stream)?;
    let behind = behind.then_some(reason.as_str());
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
        apply_file(&cx, &mut batch, &mut out, rel, choice, forced, behind)?;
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

/// The uploader's HEAD is neither HEAD here nor behind it, or is not here at all: the HEAD
/// versions its files name as their base come from commits this copy does not have.
fn head_behind(repo: &RepoRef, stream: &StreamState) -> Result<bool, SvcError> {
    let Some(h) = stream.head.as_deref().filter(|h| syncgit::valid_oid(h)) else {
        return Ok(false);
    };
    let top = &repo.top;
    let Some(now) = syncgit::rev_parse(top, "HEAD")? else {
        return Ok(false);
    };
    if now == h {
        return Ok(false);
    }
    let Some(theirs) = syncgit::rev_parse(top, &format!("{h}^{{commit}}"))? else {
        return Ok(true);
    };
    Ok(!syncgit::is_ancestor(top, &theirs, &now)?)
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
/// collision, or an unsaved editor with a copy choice). `behind`: why a file without a choice
/// that would merge against the uploader's HEAD version is a conflict ([`head_behind`]).
fn apply_file(
    cx: &Cx<'_>,
    batch: &mut Batch,
    out: &mut Out,
    rel: &str,
    choice: Option<&str>,
    forced: Option<&str>,
    behind: Option<&str>,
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
        Rule::Merge { base, .. } => {
            // Its base is the uploader's HEAD version, whose commits are not here: a conflict
            // until they come (a merge would lose what they change).
            let head_based = e.prev.is_none() && e.base.is_some();
            if let Some(why) = behind.filter(|_| head_based && choice.is_none()) {
                out.conflict_why(repo, rel, why);
                return Ok(());
            }
            merge_one(cx, batch, out, &f, base.as_deref())
        }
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
/// choice. `base`: the rule's base oid (`None` for add/add, an empty base).
fn merge_one(
    cx: &Cx<'_>,
    batch: &mut Batch,
    out: &mut Out,
    f: &One<'_>,
    base_at: Option<&str>,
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
    let b = base_at.unwrap_or_default();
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

/// Downloads and checks the stream's bundle and adds its objects here (no ref moves).
fn fetch_bundle(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    stream: &StreamState,
    c: &Commits,
) -> Result<(), SvcError> {
    let Some(bytes) = download(core, key, &c.id, c.size, c.chunk, &c.objs)? else {
        return Err(expired_error("the commits", &who(stream)));
    };
    if format!("bundle:{}", hex(&sha256(&bytes))) != c.id {
        return Err(damaged());
    }
    let top = &repo.top;
    let named = c.git_ref.starts_with("refs/heads/");
    if !named || !syncgit::ref_format_ok(top, &c.git_ref)? || !syncgit::valid_oid(&c.tip) {
        return Err(SvcError::bad_param("commits"));
    }
    if !syncgit::bundle_apply(repo, &bytes)? {
        let short: String = c.base.chars().take(7).collect();
        let msg = format!(
            "these commits need {short} first: fetch the branch (git fetch), then Get commits"
        );
        return Err(SvcError::new("E_BADPARAM", msg));
    }
    Ok(())
}

/// Applies the bundle: fast-forward, move or create a branch; logged before any ref moves.
fn apply_commits(
    cx: &Cx<'_>,
    c: &Commits,
    batch: &mut Batch,
    out: &mut Out,
) -> Result<Value, SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    fetch_bundle(cx.core, cx.key, repo, stream, c)?;
    let top = &repo.top;
    let b = c.git_ref.strip_prefix("refs/heads/").unwrap_or_default();
    let tip = c.tip.as_str();
    let result = |how: &str, branch: &str| json!({"how": how, "branch": branch, "tip": tip});
    if repo.branch.as_deref() == Some(b) {
        match repo.head.as_deref() {
            Some(h) if h == tip => return Ok(result("have", b)),
            Some(h) if syncgit::is_ancestor(top, h, tip)? => {
                return fast_forward(cx, c, batch, out, h);
            }
            // The auto Get leaves commits that went another way where they are (R3A1).
            _ if cx.auto => return Ok(result("branch", b)),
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
    let (how, branch) = from_branch(repo, stream, batch, b, tip)?;
    Ok(result(how, &branch))
}

/// The commits on the first free `<b>-from-<slug>` branch (the branch here has commits the
/// uploader never got, or is in use): (how, branch).
fn from_branch(
    repo: &RepoRef,
    stream: &StreamState,
    batch: &mut Batch,
    b: &str,
    tip: &str,
) -> Result<(&'static str, String), SvcError> {
    let top = &repo.top;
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
            return Ok((how, branch));
        }
    }
    let msg = "no free branch name was found for the commits";
    Err(SvcError::new("E_GIT", msg))
}

/// The checked-out branch fast-forwards from `head` to the tip (C5.6): ff-prep first (its own
/// batch, in the Get's group), then `merge --ff-only`. A path changed here and in the commits
/// makes the commits a conflict ("how": "conflict"): nothing moves and nothing is written.
fn fast_forward(
    cx: &Cx<'_>,
    c: &Commits,
    batch: &mut Batch,
    out: &mut Out,
    head: &str,
) -> Result<Value, SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    let b = c.git_ref.strip_prefix("refs/heads/").unwrap_or_default();
    let tip = c.tip.as_str();
    let result = |how: &str| json!({"how": how, "branch": b, "tip": tip});
    let span = (head, tip);
    let group = Some(batch.group.clone());
    let mut prep_batch = Batch::of_kind(&repo.common, &repo.wt, group, "ffprep", span)?;
    let mine = |rel: &str, oid: &str| cx.is_mine(rel, oid);
    let prep = prep_into(repo, span, &stream.got, &mine, cx.received, &mut prep_batch)?;
    let reason = format!("changed here and in a commit on {}", who(stream));
    if !prep.conflicts.is_empty() {
        for rel in &prep.conflicts {
            out.conflict_why(repo, rel, &reason);
        }
        return Ok(result("conflict"));
    }
    let prepped = prep_batch.finish(&stream.id, &stream.name, b)?;
    batch.ref_line(&c.git_ref, Some(head), tip, "ff")?;
    let mut args = vec!["merge", "--ff-only", "--no-autostash"];
    args.extend(["--no-stat", "-q", tip]);
    // The repository's own filters run (git-lfs). A merge cut off is done when HEAD got to the
    // tip (a slow hook); else the prep goes back as after a failed one.
    let merged = match syncgit::checkout_git(&repo.top, &args) {
        Ok(out) => out,
        Err(e) => {
            if syncgit::rev_parse(&repo.top, "HEAD")?.as_deref() == Some(tip) {
                return Ok(result("ff"));
            }
            batch.unref();
            if let Some(id) = &prepped {
                let _ = applylog::roll_back(repo, id);
            }
            return Err(e);
        }
    };
    if merged.code == 0 {
        return Ok(result("ff"));
    }
    batch.unref();
    let Some(id) = prepped else {
        return Err(crate::git::git_fail("merge", &merged));
    };
    // The prep is put back (index and bytes): the paths it readied are the conflict.
    applylog::roll_back(repo, &id)?;
    for rel in &prep.staged {
        out.conflict_why(repo, rel, &reason);
    }
    Ok(result("conflict"))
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
pub(crate) struct FfPrep {
    pub reset: Vec<String>,
    pub staged: Vec<String>,
    pub conflicts: Vec<String>,
    pub batch: Option<String>,
}

/// Readies the work tree for `merge --ff-only` from `from` (HEAD) to `to` (C5.6), as the
/// apply-log batch `ffprep`. For each path that differs between them and is changed here:
/// 1. the work tree has the tip's version (or the tip deletes it and it is gone): staged;
/// 2. it has this computer's uploaded version (`mine`) that the commit was built on (`got`),
///    or (2b) the uploader's own older version as the Get step wrote it here (`received`): the
///    tip's version is written (the old bytes logged), then staged;
/// 3. anything else: `conflicts`, and nothing is changed at all.
///
/// `to` must be here (`E_SYNC_NEEDS_BASE`: fetch it first). Nothing is done when `to` is not a
/// fast-forward of `from`.
pub(crate) fn ff_prep(
    core: &Arc<Core>,
    repo: &crate::syncgit::RepoRef,
    from: &str,
    to: &str,
    got: &std::collections::BTreeMap<String, String>,
    mine: &dyn Fn(&str, &str) -> bool,
    received: &HashMap<String, Option<String>>,
) -> Result<FfPrep, SvcError> {
    let top = &repo.top;
    if from.starts_with('-') || to.starts_with('-') {
        return Err(SvcError::bad_param("to"));
    }
    let commit = |spec: &str| syncgit::rev_parse(top, &format!("{spec}^{{commit}}"));
    let head = commit("HEAD")?;
    let Some(from) = commit(from)?.filter(|f| head.as_ref() == Some(f)) else {
        return Err(SvcError::bad_param("from"));
    };
    let Some(to) = commit(to)? else {
        let msg = "the commits to fast-forward to are not here: fetch them first";
        return Err(SvcError::new("E_SYNC_NEEDS_BASE", msg));
    };
    // Only a fast-forward is readied: a `to` behind HEAD or beside it would stage and write older
    // or other versions that no merge then takes.
    if !syncgit::is_ancestor(top, &from, &to)? {
        return Ok(FfPrep::default());
    }
    let span = (from.as_str(), to.as_str());
    let mut batch = Batch::of_kind(&repo.common, &repo.wt, None, "ffprep", span)?;
    let mut prep = prep_into(repo, span, got, mine, received, &mut batch)?;
    let branch = repo.branch.clone().unwrap_or_default();
    prep.batch = batch.finish("", "", &branch)?;
    if let Some(id) = &prep.batch {
        let (n, reset) = (prep.staged.len(), prep.reset.len());
        core.log(&format!("sync: ff-prep {id}: {n} staged, {reset} written"));
    }
    Ok(prep)
}

/// What ff-prep does with one path (C5.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrepHow {
    /// Rule 1: the tip's version is here already: staged.
    Stage,
    /// Rule 2: this computer's uploaded version that the commit was built on, or (2b) the
    /// uploader's own older version: the tip's version is written, then staged.
    Reset,
}

/// A path ff-prep readies.
struct Prepped {
    rel: String,
    how: PrepHow,
    /// The work tree's oid when it was classified.
    here: Option<String>,
    /// The tip's entry: mode and oid (`None`: deleted in the tip).
    tip: Option<(String, String)>,
    /// The index entry now: mode and oid.
    index: Option<(String, String)>,
}

/// ff-prep's rules for one path (C5.6): `here` = the work tree's oid (`None`: no file), `exec`
/// its exec bit where git keeps it, `tip` the tip's entry. `None`: a conflict.
fn prep_rule(
    rel: &str,
    here: Option<&str>,
    exec: Option<bool>,
    tip: Option<&(String, String)>,
    got: &std::collections::BTreeMap<String, String>,
    mine: &dyn Fn(&str, &str) -> bool,
    received: &HashMap<String, Option<String>>,
) -> Option<PrepHow> {
    // Rule 2b: the uploader's own older version as the Get step wrote it here (an echo): its
    // commit has its newer version.
    let echoed = received.get(rel).is_some_and(|r| r.as_deref() == here);
    let Some(w) = here else {
        if tip.is_none() {
            return Some(PrepHow::Stage);
        }
        return echoed.then_some(PrepHow::Reset);
    };
    if let Some((mode, oid)) = tip {
        let same_mode = exec.is_none_or(|x| x == (mode == "100755"));
        if w == oid.as_str() && same_mode {
            return Some(PrepHow::Stage);
        }
    }
    let built_on = got.get(rel).is_some_and(|g| g == w);
    (echoed || (built_on && mine(rel, w))).then_some(PrepHow::Reset)
}

/// One path of `diff-tree -r -z --no-renames`.
struct Changed {
    path: String,
    /// The modes on both sides ("000000": none).
    modes: (String, String),
    /// The second side's mode and oid (`None`: deleted there).
    to: Option<(String, String)>,
}

fn parse_diff(raw: &[u8]) -> Vec<Changed> {
    let mut out = Vec::new();
    let mut parts = raw.split(|b| *b == 0);
    while let Some(head) = parts.next() {
        let Some(path) = parts.next() else {
            break;
        };
        let head = String::from_utf8_lossy(head);
        let fields: Vec<&str> = head.trim_start_matches(':').split(' ').collect();
        let [m1, m2, _, o2, ..] = fields[..] else {
            continue;
        };
        let to = (m2 != "000000").then(|| (m2.to_string(), o2.to_string()));
        out.push(Changed {
            path: String::from_utf8_lossy(path).into_owned(),
            modes: (m1.to_string(), m2.to_string()),
            to,
        });
    }
    out
}

/// The work tree at some paths: the oid of each regular file (as git hashes it) and the paths
/// where something else is (a link, a folder, a link on the way).
#[derive(Default)]
struct WorkFiles {
    oids: HashMap<String, String>,
    odd: HashSet<String>,
}

fn work_files(repo: &RepoRef, rels: &[String]) -> Result<WorkFiles, SvcError> {
    let mut found = WorkFiles::default();
    let mut files: Vec<String> = Vec::new();
    for rel in rels {
        if odd_target(repo, rel).is_some() {
            found.odd.insert(rel.clone());
        } else if std::fs::symlink_metadata(repo.abs(rel)).is_ok() {
            files.push(rel.clone());
        }
    }
    let oids = syncgit::hash_paths(&repo.top, &files, false)?;
    found.oids = files.into_iter().zip(oids).collect();
    Ok(found)
}

/// The index entries (mode, oid) of `rels`.
fn index_entries(
    top: &Path,
    rels: &[String],
) -> Result<HashMap<String, (String, String)>, SvcError> {
    let mut out = HashMap::new();
    for chunk in rels.chunks(100) {
        let mut args = vec!["--literal-pathspecs", "ls-files", "-s", "-z", "--"];
        args.extend(chunk.iter().map(String::as_str));
        let raw = syncgit::sgit_ok(top, "ls-files", &args, None, syncgit::LONG)?;
        for record in raw.split(|b| *b == 0) {
            let text = String::from_utf8_lossy(record);
            let Some((head, path)) = text.split_once('\t') else {
                continue;
            };
            let mut f = head.split(' ');
            if let (Some(mode), Some(oid)) = (f.next(), f.next()) {
                out.insert(path.to_string(), (mode.to_string(), oid.to_string()));
            }
        }
    }
    Ok(out)
}

/// Classifies the paths that differ between `span.0` (HEAD) and `span.1` and are changed here
/// (C5.6): (the paths to ready, the paths in conflict). Submodules are left to git.
fn prep_plan(
    repo: &RepoRef,
    span: (&str, &str),
    got: &std::collections::BTreeMap<String, String>,
    mine: &dyn Fn(&str, &str) -> bool,
    received: &HashMap<String, Option<String>>,
) -> Result<(Vec<Prepped>, Vec<String>), SvcError> {
    let top = &repo.top;
    let args = ["diff-tree", "-r", "-z", "--no-renames", span.0, span.1];
    let raw = syncgit::sgit_ok(top, "diff-tree", &args, None, syncgit::LONG)?;
    let scan = syncgit::scan(top, "")?;
    let mut dirty: HashSet<&str> = HashSet::new();
    let mut unmerged: HashSet<&str> = HashSet::new();
    for e in &scan.entries {
        dirty.insert(e.path.as_str());
        if let Some(o) = &e.orig {
            dirty.insert(o.as_str());
        }
        if matches!(e.kind, crate::gitparse::Kind::Unmerged) {
            unmerged.insert(e.path.as_str());
        }
    }
    let mut changed = parse_diff(&raw);
    changed.retain(|c| dirty.contains(c.path.as_str()));
    let rels: Vec<String> = changed.iter().map(|c| c.path.clone()).collect();
    let here = work_files(repo, &rels)?;
    let index = index_entries(top, &rels)?;
    let regular = |m: &str| matches!(m, "000000" | "100644" | "100755");
    let (mut paths, mut conflicts) = (Vec::new(), Vec::new());
    for c in changed {
        let (m1, m2) = (c.modes.0.as_str(), c.modes.1.as_str());
        if m1 == "160000" || m2 == "160000" {
            continue;
        }
        let w = here.oids.get(&c.path).cloned();
        let exec = w.as_ref().and_then(|_| exec_of(&repo.abs(&c.path)));
        let odd = here.odd.contains(&c.path) || unmerged.contains(c.path.as_str());
        let how = if odd || !regular(m1) || !regular(m2) {
            None
        } else {
            let tip = c.to.as_ref();
            prep_rule(&c.path, w.as_deref(), exec, tip, got, mine, received)
        };
        match how {
            Some(how) => paths.push(Prepped {
                index: index.get(&c.path).cloned(),
                rel: c.path,
                how,
                here: w,
                tip: c.to,
            }),
            None => conflicts.push(c.path),
        }
    }
    Ok((paths, conflicts))
}

/// The exec bit of a file where git keeps it (unix); `None` elsewhere.
#[cfg(unix)]
fn exec_of(abs: &Path) -> Option<bool> {
    Some(exec_bit(abs))
}

#[cfg(not(unix))]
fn exec_of(_abs: &Path) -> Option<bool> {
    None
}

/// Stages the planned paths, writing the tip's version first where rule 2 holds; each path is
/// logged (`stage` line, its bytes backed up) before anything changes.
fn prep_write(repo: &RepoRef, paths: &[Prepped], batch: &mut Batch) -> Result<(), SvcError> {
    let zero = syncgit::zero_oid(&repo.hash);
    let mut input = String::new();
    for p in paths {
        let abs = repo.abs(&p.rel);
        let shown = display(&abs);
        let current = match std::fs::read(&abs) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(SvcError::io("read", &shown, &e)),
        };
        let reset = p.how == PrepHow::Reset;
        if reset {
            // Rule 2 only for the version it was decided on.
            let now = match &current {
                Some(bytes) => {
                    let mode = HashMode::AsPath(&p.rel);
                    Some(syncgit::hash_bytes(&repo.top, bytes, mode)?)
                }
                None => None,
            };
            if now != p.here {
                let msg = format!("{shown} was changed since it was read");
                return Err(SvcError::new("E_CONFLICT", msg));
            }
        }
        let theirs = match (&p.tip, reset) {
            (Some((_, oid)), true) => Some(syncgit::os_form(&repo.top, &p.rel, oid)?),
            _ => None,
        };
        let kept = if reset { &theirs } else { &current };
        let after = kept.as_deref().map(|b| hex(&sha256(b)));
        let now = current.as_deref().map(|b| (b, exec_bit(&abs)));
        let index = p.index.as_ref().map(|(m, o)| (m.as_str(), o.as_str()));
        let how = if reset { "reset" } else { "staged" };
        batch.stage(&p.rel, how, now, index, after.as_deref())?;
        if reset {
            match (&theirs, &p.tip) {
                (Some(bytes), Some((mode, _))) => {
                    applylog::write_plain(&abs, bytes, mode == "100755")?;
                }
                _ => {
                    let removed = std::fs::remove_file(&abs);
                    removed.map_err(|e| SvcError::io("delete", &shown, &e))?;
                }
            }
        }
        match &p.tip {
            Some((mode, oid)) => input.push_str(&format!("{mode} {oid}\t{}\0", p.rel)),
            None => input.push_str(&format!("0 {zero}\t{}\0", p.rel)),
        }
    }
    applylog::index_info(repo, input.as_bytes())
}

/// ff-prep (C5.6) logged into `batch`: classifies every path first; with no conflict the tip's
/// versions are staged (and written where rule 2 holds). A failure halfway puts back what was
/// done.
fn prep_into(
    repo: &RepoRef,
    span: (&str, &str),
    got: &std::collections::BTreeMap<String, String>,
    mine: &dyn Fn(&str, &str) -> bool,
    received: &HashMap<String, Option<String>>,
    batch: &mut Batch,
) -> Result<FfPrep, SvcError> {
    let (paths, conflicts) = prep_plan(repo, span, got, mine, received)?;
    let mut prep = FfPrep::default();
    if !conflicts.is_empty() {
        prep.conflicts = conflicts;
        return Ok(prep);
    }
    if paths.is_empty() {
        return Ok(prep);
    }
    if let Err(e) = prep_write(repo, &paths, batch) {
        // What was done goes back; failing that, the batch stays for Undo get.
        let _ = applylog::roll_back(repo, &batch.id);
        return Err(e);
    }
    for p in paths {
        if p.how == PrepHow::Reset {
            prep.reset.push(p.rel.clone());
        }
        prep.staged.push(p.rel);
    }
    Ok(prep)
}

/// What [`follow_branch`] works with (C5.8).
pub(crate) struct FollowCx<'a> {
    pub core: &'a Arc<Core>,
    pub key: &'a crate::synckey::SyncKey,
    pub repo: &'a crate::syncgit::RepoRef,
    pub stream: &'a crate::syncfmt::StreamState,
    pub echo: &'a HashMap<String, Option<String>>,
    pub got: &'a std::collections::BTreeMap<String, String>,
    pub mine: &'a dyn Fn(&str, &str) -> bool,
    /// What the Get step received from the peer ([`ApplyReq::received`]).
    pub received: &'a HashMap<String, Option<String>>,
    pub peer_name: &'a str,
    /// [`follow_fetch`] ran before the repository lock: no other fetch under it (R3A4).
    pub fetched: bool,
}

/// The quiet fetch [`follow_branch`] would make, made before the repository lock is taken: at
/// the download proxy's pace it may take long (R3A4). `follow_branch` then runs with `fetched`.
pub(crate) fn follow_fetch(cx: &FollowCx<'_>) -> Result<(), SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    let top = &repo.top;
    let b = stream.branch.as_str();
    let full = format!("refs/heads/{b}");
    let named = !b.is_empty() && b != "(detached)" && !b.starts_with('-');
    if !named || repo.branch.as_deref() == Some(b) || !syncgit::ref_format_ok(top, &full)? {
        return Ok(());
    }
    if stream.commits.as_ref().is_some_and(|c| c.git_ref == full) {
        return Ok(());
    }
    // As follow_head and origin_tip: the peer's HEAD missing here, or for a peer without a
    // commit on it neither the branch nor `origin/<b>`.
    let remote = format!("refs/remotes/origin/{b}");
    let wanted = if stream.head.is_some() {
        peer_head(repo, stream, cx.peer_name).is_err()
    } else {
        let local = syncgit::rev_parse(top, &full)?;
        local.is_none() && syncgit::rev_parse(top, &remote)?.is_none()
    };
    if wanted {
        fetch_origin(cx, b)?;
    }
    Ok(())
}

/// The branch a followed peer is on now: `how` is "switched", "created", "fetched" or
/// "frombranch".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Followed {
    pub branch: String,
    pub how: &'static str,
    pub reset: Vec<String>,
}

/// Follows the peer's branch switch (C5.8), as the apply-log batch `follow`:
/// 1. the stream's commits are added here;
/// 2. the target: the local branch (fast-forwarded to the commits, or without them to the
///    peer's HEAD, fetched when missing), else a new branch at the commits, at `origin/<b>`
///    (fetched quietly) or at the peer's HEAD. A local branch with commits the peer never got is
///    not switched to: the commits go to `<b>-from-<slug>` ("frombranch");
/// 3. ff-prep of the paths the switch carries (logged);
/// 4. `git switch <b>` (never forced). A failure puts everything back.
///
/// Refused with `E_SYNC_BRANCH_BUSY` (b is checked out in another folder here), `E_SYNC_LOCAL`
/// (`paths`: changes here that are neither the peer's nor what it got) and `E_SYNC_NEEDS_BASE`.
/// A detached peer is never followed (`E_BADPARAM`).
pub(crate) fn follow_branch(cx: &FollowCx<'_>) -> Result<Followed, SvcError> {
    let (repo, stream, peer) = (cx.repo, cx.stream, cx.peer_name);
    let top = &repo.top;
    let b = stream.branch.as_str();
    let full = format!("refs/heads/{b}");
    let named = !b.is_empty() && b != "(detached)" && !b.starts_with('-');
    if !named || !syncgit::ref_format_ok(top, &full)? {
        return Err(SvcError::bad_param("branch"));
    }
    if repo.branch.as_deref() == Some(b) {
        return Ok(Followed {
            branch: b.to_string(),
            how: "switched",
            reset: Vec::new(),
        });
    }
    let mut worktrees = syncgit::worktree_branches(top)?.into_iter();
    if worktrees.any(|(dir, r)| r == full && !same_path(&dir, top)) {
        let msg = format!("{peer} is on {b}, which another folder here uses.");
        return Err(SvcError::new("E_SYNC_BRANCH_BUSY", msg));
    }
    let a = repo.branch.as_deref().unwrap_or("(detached)");
    let refuse = |rels: &[String]| {
        let msg = format!("{peer} switched to {b}. This copy has its own changes on {a}.");
        let paths: Vec<String> = rels.iter().map(|r| display(&repo.abs(r))).collect();
        SvcError::new("E_SYNC_LOCAL", msg).with_data(json!({ "paths": paths }))
    };
    let own = own_changes(cx)?;
    if !own.is_empty() {
        return Err(refuse(&own));
    }
    let Some(head) = repo.head.clone() else {
        return Err(SvcError::bad_param("HEAD"));
    };
    let tip = match &stream.commits {
        Some(c) if c.git_ref == full => {
            fetch_bundle(cx.core, cx.key, repo, stream, c)?;
            Some(c.tip.clone())
        }
        _ => None,
    };
    let local = syncgit::rev_parse(top, &full)?;
    let (target, how) = match (local.as_deref(), tip.as_deref()) {
        (Some(l), Some(t)) if l == t || syncgit::is_ancestor(top, l, t)? => {
            (t.to_string(), "switched")
        }
        (Some(_), Some(t)) => return diverged(cx, &head, t),
        // No commits: the peer's HEAD (its files are based on it), fetched when missing. A local
        // branch behind it is fast-forwarded to it, never switched to as it is.
        (Some(l), None) => {
            // A peer without a commit on it: the branch as it is here.
            let h = follow_head(cx, b)?.unwrap_or_else(|| l.to_string());
            if l != h && !syncgit::is_ancestor(top, l, &h)? {
                return diverged(cx, &head, &h);
            }
            (h, "switched")
        }
        (None, Some(t)) => (t.to_string(), "created"),
        // The new branch starts at the peer's HEAD too: an `origin/<b>` an earlier fetch left
        // behind it would drop the commits in between. It tracks `origin/<b>` when that is the
        // HEAD or behind it.
        (None, None) => match follow_head(cx, b)? {
            Some(h) => {
                let remote = format!("refs/remotes/origin/{b}");
                let tracks = match syncgit::rev_parse(top, &remote)? {
                    Some(o) => o == h || syncgit::is_ancestor(top, &o, &h)?,
                    None => false,
                };
                (h, if tracks { "fetched" } else { "created" })
            }
            None => match origin_tip(cx, b)? {
                Some(o) => (o, "fetched"),
                None => (peer_head(repo, stream, peer)?, "created"),
            },
        },
    };
    // Nothing moves when the switch would carry a path that cannot be readied.
    let span = (head.as_str(), target.as_str());
    let (paths, conflicts) = prep_plan(repo, span, cx.got, cx.mine, cx.received)?;
    if !conflicts.is_empty() {
        return Err(refuse(&conflicts));
    }
    let mut batch = Batch::of_kind(&repo.common, &repo.wt, None, "follow", span)?;
    if local.as_deref() != Some(target.as_str()) {
        move_ref(repo, &mut batch, &full, &target)?;
        if how == "fetched" {
            // The new branch tracks origin's (best effort).
            let upstream = format!("--set-upstream-to=origin/{b}");
            let args = ["branch", "-q", upstream.as_str(), b];
            syncgit::sgit(top, &args, None, syncgit::LONG)?;
        }
    }
    if !paths.is_empty() {
        if let Err(e) = prep_write(repo, &paths, &mut batch) {
            let _ = applylog::roll_back(repo, &batch.id);
            return Err(e);
        }
    }
    let before = match &repo.branch {
        Some(a) => format!("refs/heads/{a}"),
        None => head.clone(),
    };
    batch.ref_line("HEAD", Some(&before), &full, "switch")?;
    // The repository's own filters run (git-lfs); a switch cut off is put back like a failed one.
    let switched = match syncgit::checkout_git(top, &["switch", "-q", b]) {
        Ok(out) => out,
        Err(e) => {
            let _ = applylog::roll_back(repo, &batch.id);
            return Err(e);
        }
    };
    if switched.code != 0 {
        let _ = applylog::roll_back(repo, &batch.id);
        return Err(crate::git::git_fail("switch", &switched));
    }
    batch.finish(&stream.id, &stream.name, b)?;
    let reset: Vec<String> = paths
        .into_iter()
        .filter(|p| p.how == PrepHow::Reset)
        .map(|p| p.rel)
        .collect();
    Ok(Followed {
        branch: b.to_string(),
        how,
        reset,
    })
}

/// The paths changed here that are neither the peer's version (`echo`) nor this computer's
/// upload that the peer got (`mine` and `got`): a switch would carry them away (C5.8).
fn own_changes(cx: &FollowCx<'_>) -> Result<Vec<String>, SvcError> {
    let repo = cx.repo;
    let scan = syncgit::scan(&repo.top, "")?;
    let mut rels: Vec<String> = Vec::new();
    for e in scan.entries {
        // What `git switch` carries as it is and S1 never uploads either: a folder that is its
        // own repository (a nested worktree) and a submodule.
        if e.path.ends_with('/') || e.sub.starts_with('S') {
            continue;
        }
        rels.extend(e.orig);
        rels.push(e.path);
    }
    rels.sort();
    rels.dedup();
    let here = work_files(repo, &rels)?;
    let mut own = Vec::new();
    for rel in rels {
        let w = here.oids.get(&rel).map(String::as_str);
        let echoed = cx.echo.get(&rel).is_some_and(|e| e.as_deref() == w);
        let built_on = |w: &str| cx.got.get(&rel).is_some_and(|g| g == w) && (cx.mine)(&rel, w);
        if here.odd.contains(&rel) || !(echoed || w.is_some_and(built_on)) {
            own.push(rel);
        }
    }
    Ok(own)
}

/// A local branch with commits the peer never got: no switch; the peer's commits go to
/// `<b>-from-<slug>` (C5.8).
fn diverged(cx: &FollowCx<'_>, head: &str, tip: &str) -> Result<Followed, SvcError> {
    let (repo, stream) = (cx.repo, cx.stream);
    let mut batch = Batch::of_kind(&repo.common, &repo.wt, None, "follow", (head, tip))?;
    let (_, branch) = from_branch(repo, stream, &mut batch, &stream.branch, tip)?;
    batch.finish(&stream.id, &stream.name, &stream.branch)?;
    Ok(Followed {
        branch,
        how: "frombranch",
        reset: Vec::new(),
    })
}

/// The peer's HEAD commit here, fetched from origin when it is missing (C5.8); `None` for a peer
/// without a commit on it, `E_SYNC_NEEDS_BASE` when it cannot be found.
fn follow_head(cx: &FollowCx<'_>, b: &str) -> Result<Option<String>, SvcError> {
    let (repo, stream, peer) = (cx.repo, cx.stream, cx.peer_name);
    match peer_head(repo, stream, peer) {
        Ok(h) => Ok(Some(h)),
        Err(_) if stream.head.is_none() => Ok(None),
        Err(e) => {
            if !fetch_origin(cx, b)? {
                return Err(e);
            }
            peer_head(repo, stream, peer).map(Some)
        }
    }
}

/// `origin/<b>` here, fetched quietly when missing (a failed fetch: not there).
fn origin_tip(cx: &FollowCx<'_>, b: &str) -> Result<Option<String>, SvcError> {
    let top = &cx.repo.top;
    let remote = format!("refs/remotes/origin/{b}");
    if let Some(oid) = syncgit::rev_parse(top, &remote)? {
        return Ok(Some(oid));
    }
    if !fetch_origin(cx, b)? {
        return Ok(None);
    }
    syncgit::rev_parse(top, &remote)
}

/// A quiet fetch of origin's `b` into `origin/<b>`, an https remote through the download proxy
/// (C4.1). False when it failed.
fn fetch_origin(cx: &FollowCx<'_>, b: &str) -> Result<bool, SvcError> {
    if cx.fetched {
        return Ok(false);
    }
    let top = &cx.repo.top;
    let spec = format!("+refs/heads/{b}:refs/remotes/origin/{b}");
    let proxy = origin_proxy(cx.core, top);
    let mut args: Vec<&str> = Vec::new();
    if let Some(flag) = proxy.as_deref() {
        args.extend(crate::gitclone::proxy_args(flag));
    }
    args.extend(["fetch", "--quiet", "--no-tags", "origin", spec.as_str()]);
    // At the download proxy's pace a fetch gets a clone's time.
    let timeout = match proxy {
        Some(_) => crate::gitclone::CLONE_TIMEOUT,
        None => syncgit::LONG,
    };
    let out = syncgit::sgit(top, &args, None, timeout)?;
    Ok(out.code == 0)
}

/// `http.proxy=…` when origin is an https remote: its downloads pass the download proxy (C4.1).
fn origin_proxy(core: &Arc<Core>, top: &Path) -> Option<String> {
    let url = syncgit::remote_url(top, None).ok().flatten()?;
    let scheme = url.get(..8).unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("https://") {
        return None;
    }
    crate::gitclone::proxy_flag(&url, crate::syncpace::proxy_port(core))
}

/// The peer's HEAD commit when it is here, else `E_SYNC_NEEDS_BASE`.
fn peer_head(repo: &RepoRef, stream: &StreamState, peer: &str) -> Result<String, SvcError> {
    let here = match stream.head.as_deref().filter(|h| syncgit::valid_oid(h)) {
        Some(h) => syncgit::rev_parse(&repo.top, &format!("{h}^{{commit}}"))?,
        None => None,
    };
    let b = &stream.branch;
    let msg = format!("the commits of {b} on {peer} are not here: fetch them first");
    here.ok_or_else(|| SvcError::new("E_SYNC_NEEDS_BASE", msg))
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
        // A local change in a file the commits touch (merge.autoStash on): a conflict (C5.6),
        // nothing moved or written.
        twrite(&dir, "a.txt", b"local edit\n");
        let out = get(&r).unwrap();
        assert_eq!(out["commits"]["how"], "conflict", "{out}");
        let conflicts = out["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1, "{out}");
        let path = conflicts[0]["path"].as_str().unwrap();
        assert!(path.ends_with("a.txt"), "{out}");
        let why = "changed here and in a commit on LAPTOP-A";
        assert_eq!(conflicts[0]["reason"], why);
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head0);
        assert_eq!(read(&dir, "a.txt"), b"local edit\n");
        assert_eq!(tgit(&dir, &["stash", "list"]), "", "no stash entry");
        assert_eq!(tgit(&dir, &["diff", "--cached", "--name-only"]), "");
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

    /// R3A1: each upload's bundle starts at the uploader's upstream, so after a first
    /// fast-forward the next bundle's base is behind HEAD here: it still fast-forwards. Commits
    /// that went another way are left where they are by the auto Get (no `-from-` branch).
    #[test]
    fn a_second_bundle_from_the_same_base_fast_forwards() {
        let Some((bare, src)) = syncgit::test_pushed("get-commits-two") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-commits-two-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-commits-two-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let mut auto = commits_req();
        auto.auto = true;
        let commit = |text: &str| {
            twrite(&src, "a.txt", text.as_bytes());
            tgit(&src, &["commit", "-q", "-am", text.trim()]);
            commits_stream(&src)
        };
        let s1 = commit("v1\n");
        let out = apply(&core, &w, &test_ref(&dir), &key, &s1, &auto).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        let s2 = commit("v2\n");
        let c2 = s2.commits.clone().unwrap();
        assert_eq!(
            Some(&c2.base),
            s1.commits.as_ref().map(|c| &c.base),
            "the same base"
        );
        let state = commits_state(&test_ref(&dir), &s2, &c2).unwrap();
        assert_eq!(state, ("ff", Some("main".to_string())));
        let out = apply(&core, &w, &test_ref(&dir), &key, &s2, &auto).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), c2.tip);
        assert_eq!(read(&dir, "a.txt"), b"v2\n");
        // A commit here, then the next upload: the auto Get moves nothing.
        twrite(&dir, "b.txt", b"local commit\n");
        tgit(&dir, &["add", "b.txt"]);
        tgit(&dir, &["commit", "-q", "-m", "local"]);
        let here = tgit(&dir, &["rev-parse", "HEAD"]);
        let s3 = commit("v3\n");
        let c3 = s3.commits.clone().unwrap();
        let out = apply(&core, &w, &test_ref(&dir), &key, &s3, &auto).unwrap();
        assert_eq!(out["commits"]["how"], "branch", "{out}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), here);
        let from = syncgit::rev_parse(&dir, "refs/heads/main-from-laptop-a").unwrap();
        assert_eq!(from, None, "no -from- branch");
        let state = commits_state(&test_ref(&dir), &s3, &c3).unwrap();
        assert_eq!(state, ("branch", Some("main-from-laptop-a".to_string())));
        // A Get by hand puts them on the `-from-` branch.
        let out = apply(&core, &w, &test_ref(&dir), &key, &s3, &commits_req()).unwrap();
        assert_eq!(out["commits"]["how"], "created", "{out}");
        for d in [&dir, &src, &bare, &base] {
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

    /// No path was uploaded from here.
    fn nobody(_rel: &str, _oid: &str) -> bool {
        false
    }

    /// E1's set-up for the tests after it.
    struct Copied {
        core: Arc<Core>,
        w: Workspace,
        dir: PathBuf,
        /// The stream with the source's commit of the copied files.
        commits: StreamState,
        head0: String,
        dirs: Vec<PathBuf>,
    }

    impl Copied {
        fn clean_up(&self) {
            for d in &self.dirs {
                let _ = std::fs::remove_dir_all(d);
            }
        }
    }

    /// The source changes a.txt and makes b.txt, this computer gets both, then the source
    /// commits them.
    fn copied_then_committed(name: &str) -> Option<Copied> {
        let (bare, src) = syncgit::test_pushed(name)?;
        let (core, base) = crate::svccore::test_core(&format!("{name}-core"));
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, &format!("{name}-b"));
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        twrite(&src, "a.txt", b"a, changed\n");
        twrite(&src, "b.txt", b"b, new\n");
        let files = stream(vec![
            put(&dir, "a.txt", Some(b"a.txt\n"), b"a, changed\n"),
            put(&dir, "b.txt", None, b"b, new\n"),
        ]);
        let both = req(Some(&["a.txt", "b.txt"]));
        let out = apply(&core, &w, &test_ref(&dir), &key, &files, &both).unwrap();
        assert_eq!(out["applied"].as_array().map(Vec::len), Some(2), "{out}");
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "The copied files"]);
        let commits = commits_stream(&src);
        let head0 = tgit(&dir, &["rev-parse", "HEAD"]);
        Some(Copied {
            core,
            w,
            dirs: vec![dir.clone(), src, bare, base],
            dir,
            commits,
            head0,
        })
    }

    /// E3: a copied file changed here again: the commits are a conflict on it (not E_GIT) and
    /// nothing here changes, not even the index.
    #[test]
    fn commit_after_copy_differing_local_edit_is_conflict() {
        let Some(c) = copied_then_committed("get-copy-edit") else {
            return;
        };
        let (dir, key) = (&c.dir, crate::synckey::test_key());
        twrite(dir, "a.txt", b"a, mine\n");
        let before = (mtime(dir, "a.txt"), mtime(dir, "b.txt"));
        let (r, repo) = (commits_req(), test_ref(dir));
        let out = match apply(&c.core, &c.w, &repo, &key, &c.commits, &r) {
            Ok(out) => out,
            Err(e) => panic!("{}: {}", e.code, e.message),
        };
        assert_eq!(out["commits"]["how"], "conflict", "{out}");
        let conflicts = out["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1, "{out}");
        let path = conflicts[0]["path"].as_str().unwrap();
        assert!(path.ends_with("a.txt"), "{out}");
        let why = "changed here and in a commit on LAPTOP-A";
        assert_eq!(conflicts[0]["reason"], why);
        assert_eq!(tgit(dir, &["rev-parse", "HEAD"]), c.head0);
        assert_eq!(read(dir, "a.txt"), b"a, mine\n");
        assert_eq!(read(dir, "b.txt"), b"b, new\n");
        assert_eq!(tgit(dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!((mtime(dir, "a.txt"), mtime(dir, "b.txt")), before);
        assert!(applylog::last_get(&repo.common, &repo.wt).is_some());
        let kinds = applylog::kinds(&repo.common, &repo.wt);
        assert_eq!(kinds, ["get"], "only the copy Get is logged");
        c.clean_up();
    }

    /// E4: Undo get after the fast-forward brings back what was here before it: HEAD, the
    /// copied bytes, a.txt changed but not staged, b.txt untracked.
    #[test]
    fn ffprep_is_undoable() {
        let Some(c) = copied_then_committed("get-copy-undo") else {
            return;
        };
        let (dir, key) = (&c.dir, crate::synckey::test_key());
        let (r, repo) = (commits_req(), test_ref(dir));
        let out = apply(&c.core, &c.w, &repo, &key, &c.commits, &r).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        let kinds = applylog::kinds(&repo.common, &repo.wt);
        assert_eq!(kinds, ["get", "ffprep", "get"]);
        let u = applylog::undo(&c.w, &test_ref(dir), None, false).unwrap();
        assert_eq!(u["skipped"].as_array().map(Vec::len), Some(0), "{u}");
        assert_eq!(tgit(dir, &["rev-parse", "HEAD"]), c.head0);
        assert_eq!(read(dir, "a.txt"), b"a, changed\n");
        assert_eq!(read(dir, "b.txt"), b"b, new\n");
        assert_eq!(tgit(dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(tgit(dir, &["diff", "--name-only"]), "a.txt");
        assert_eq!(tgit(dir, &["ls-files", "--", "b.txt"]), "");
        c.clean_up();
    }

    /// E2: ff-prep from HEAD to a pushed tip (before a pull): the copied files are staged, the
    /// fast-forward leaves a clean tree, and the log has an `ffprep` batch.
    #[test]
    fn ff_prep_to_a_pushed_tip_leaves_a_clean_tree() {
        let Some((bare, src)) = syncgit::test_pushed("get-prep-pull") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-prep-pull-core");
        let dir = clone_of(&bare, "get-prep-pull-b");
        for d in [&src, &dir] {
            twrite(d, "a.txt", b"a, changed\n");
            twrite(d, "b.txt", b"b, new\n");
        }
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "Pushed"]);
        tgit(&src, &["push", "-q"]);
        tgit(&dir, &["fetch", "-q"]);
        let tip = tgit(&dir, &["rev-parse", "origin/main"]);
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let repo = test_ref(&dir);
        let got = BTreeMap::new();
        // A tip that is not here: fetch first; nothing is logged.
        let away = "1".repeat(40);
        let res = ff_prep(&core, &repo, &head, &away, &got, &nobody, &HashMap::new());
        assert_eq!(res.err().unwrap().code, "E_SYNC_NEEDS_BASE");
        let prep = ff_prep(&core, &repo, &head, &tip, &got, &nobody, &HashMap::new()).unwrap();
        assert_eq!(prep.staged, ["a.txt", "b.txt"]);
        let quiet = prep.reset.is_empty() && prep.conflicts.is_empty();
        assert!(quiet, "{prep:?}");
        assert!(prep.batch.is_some());
        assert_eq!(applylog::kinds(&repo.common, &repo.wt), ["ffprep"]);
        tgit(&dir, &["merge", "-q", "--ff-only", "origin/main"]);
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// E10: this computer's upload, built on by the other computer's commit (`got`): the Get
    /// writes the commit's version and fast-forwards; Undo get puts the upload back. Without
    /// `mine` it is a conflict.
    #[test]
    fn commit_on_top_of_uploaded_content_fast_forwards() {
        let Some((bare, src)) = syncgit::test_pushed("get-built-on") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-built-on-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-built-on-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        twrite(&dir, "a.txt", b"a, uploaded\n");
        let up = oid_of(&dir, b"a, uploaded\n");
        twrite(&src, "a.txt", b"a, uploaded and changed\n");
        tgit(&src, &["commit", "-q", "-am", "Built on the upload"]);
        let mut s = commits_stream(&src);
        s.got.insert("a.txt".to_string(), up.clone());
        let head0 = tgit(&dir, &["rev-parse", "HEAD"]);
        let mut r = commits_req();
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "conflict", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"a, uploaded\n");
        r.mine.insert("a.txt".to_string(), vec![None, Some(up)]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(out["conflicts"].as_array().map(Vec::len), Some(0), "{out}");
        assert_eq!(read(&dir, "a.txt"), b"a, uploaded and changed\n");
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        let last = applylog::last_get(&test_ref(&dir).common, &test_ref(&dir).wt).unwrap();
        assert_eq!(last["files"], 1, "{last}");
        let u = applylog::undo(&w, &test_ref(&dir), None, false).unwrap();
        assert_eq!(u["skipped"].as_array().map(Vec::len), Some(0), "{u}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head0);
        assert_eq!(read(&dir, "a.txt"), b"a, uploaded\n");
        assert_eq!(tgit(&dir, &["diff", "--name-only"]), "a.txt");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2A1: the file here is the uploader's own older version (the Get step wrote it) and the
    /// uploader changed it again in a commit, then uploaded without it: the fast-forward writes
    /// the commit's version and the upload's other files go too. Without `received` it is a
    /// conflict and nothing is written.
    #[test]
    fn an_echo_of_the_uploader_fast_forwards() {
        let Some((bare, src)) = syncgit::test_pushed("get-echo-ff") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-echo-ff-core");
        let key = crate::synckey::test_key();
        let dir = clone_of(&bare, "get-echo-ff-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        twrite(&dir, "a.txt", b"a, v1\n");
        let v1 = oid_of(&dir, b"a, v1\n");
        twrite(&src, "a.txt", b"a, v2\n");
        tgit(&src, &["commit", "-q", "-am", "v2"]);
        let mut s = commits_stream(&src);
        let tip = s.commits.as_ref().unwrap().tip.clone();
        s.files
            .insert("p.txt".to_string(), put(&dir, "p.txt", None, b"p\n"));
        let mut r = commits_req();
        r.paths = Some(vec!["p.txt".to_string()]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "conflict", "{out}");
        assert_eq!(read(&dir, "a.txt"), b"a, v1\n");
        assert!(!dir.join("p.txt").exists());
        r.received.insert("a.txt".to_string(), Some(v1));
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(read(&dir, "a.txt"), b"a, v2\n");
        assert_eq!(read(&dir, "p.txt"), b"p\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// ff-prep's rules on known oids (C5.6).
    #[test]
    fn ff_prep_rules() {
        let (tip_oid, other) = ("e".repeat(40), "d".repeat(40));
        let tip = ("100644".to_string(), tip_oid.clone());
        let mut got = BTreeMap::new();
        got.insert("a.txt".to_string(), other.clone());
        let (t, g) = (Some(&tip), &got);
        let (w, o) = (Some(tip_oid.as_str()), Some(other.as_str()));
        let y: &dyn Fn(&str, &str) -> bool = &|_: &str, _: &str| true;
        let n: &dyn Fn(&str, &str) -> bool = &nobody;
        let none = HashMap::new();
        let e = &none;
        let stage = Some(PrepHow::Stage);
        assert_eq!(prep_rule("a.txt", w, None, t, g, n, e), stage);
        assert_eq!(prep_rule("a.txt", None, None, None, g, n, e), stage);
        // The exec bit counts where git keeps it.
        assert_eq!(prep_rule("a.txt", w, Some(true), t, g, n, e), None);
        assert_eq!(prep_rule("a.txt", w, Some(false), t, g, n, e), stage);
        // Rule 2 needs both: uploaded from here and built on by the commit.
        let reset = Some(PrepHow::Reset);
        assert_eq!(prep_rule("a.txt", o, None, t, g, y, e), reset);
        assert_eq!(prep_rule("a.txt", o, None, None, g, y, e), reset);
        assert_eq!(prep_rule("a.txt", o, None, t, g, n, e), None);
        assert_eq!(prep_rule("b.txt", o, None, t, g, y, e), None);
        assert_eq!(prep_rule("a.txt", None, None, t, g, y, e), None);
        // Rule 2b: the uploader's own older version, as the Get step wrote it here (or deleted).
        let mut echo = HashMap::new();
        echo.insert("b.txt".to_string(), Some(other.clone()));
        echo.insert("c.txt".to_string(), None);
        let r = &echo;
        assert_eq!(prep_rule("b.txt", o, None, t, g, n, r), reset);
        assert_eq!(prep_rule("c.txt", None, None, t, g, n, r), reset);
        assert_eq!(prep_rule("b.txt", w, Some(true), t, g, n, r), None);
        assert_eq!(prep_rule("c.txt", o, None, t, g, n, r), None);
        let zero = "0".repeat(40);
        let mut raw = format!(":100644 100644 {other} {tip_oid} M\0a.txt\0");
        raw.push_str(&format!(":000000 100755 {zero} {tip_oid} A\0new file\0"));
        let changed = parse_diff(raw.as_bytes());
        assert_eq!(changed.len(), 2);
        assert_eq!(changed[0].to, Some(tip.clone()));
        assert_eq!(changed[1].path, "new file");
        assert_eq!(changed[1].modes.0, "000000");
        let exec = ("100755".to_string(), tip_oid.clone());
        assert_eq!(changed[1].to, Some(exec));
    }

    /// E5: with `prev`, only what the uploader got from here counts as unchanged here, and it is
    /// the merge base; without it the 2.3 rule holds.
    #[test]
    fn prev_rule() {
        // The oids are only compared here.
        let (b, p, l, t) = ("b0", "c0", "d0", "e0");
        let entry = |op: &str, prev: Option<&str>| FileEntry {
            path: "a.txt".to_string(),
            op: op.to_string(),
            orig: (op == "rename").then(|| "old.txt".to_string()),
            mode: Some("100644".to_string()),
            oid: Some(t.to_string()),
            size: Some(1),
            chunk: None,
            objs: None,
            base: Some(BaseRef {
                oid: b.to_string(),
                size: 1,
                objs: None,
            }),
            prev: prev.map(str::to_string),
        };
        let who = "LAPTOP-A";
        let merge = |base: &str| Rule::Merge {
            mine: l.to_string(),
            base: Some(base.to_string()),
        };
        let put = entry("put", Some(p));
        assert_eq!(rule("a.txt", &put, Some(p), None, who), Rule::Clean);
        assert_eq!(rule("a.txt", &put, Some(t), None, who), Rule::Have);
        assert_eq!(rule("a.txt", &put, Some(l), None, who), merge(p));
        // A revert to HEAD here is a change against prev: merged from prev, not taken.
        let reverted = Rule::Merge {
            mine: b.to_string(),
            base: Some(p.to_string()),
        };
        assert_eq!(rule("a.txt", &put, Some(b), None, who), reverted);
        // No prev: 2.3.
        let old = entry("put", None);
        assert_eq!(rule("a.txt", &old, Some(b), None, who), Rule::Clean);
        assert_eq!(rule("a.txt", &old, Some(l), None, who), merge(b));
        // Deletes and renames.
        let del = entry("delete", Some(p));
        assert_eq!(rule("a.txt", &del, Some(p), None, who), Rule::Clean);
        assert_eq!(rule("a.txt", &del, None, None, who), Rule::Have);
        let gone = Rule::Conflict(format!("changed here, deleted on {who}"));
        assert_eq!(rule("a.txt", &del, Some(l), None, who), gone);
        let ren = entry("rename", Some(p));
        assert_eq!(rule("a.txt", &ren, None, Some(p), who), Rule::Clean);
        assert_eq!(rule("a.txt", &ren, None, Some(l), who), merge(p));
    }

    /// E6 (receiving side): restore entries carry no `prev`, and the 2.3 rule takes them where
    /// the file is still what the last set listed (a later edit here is merged, not lost).
    #[test]
    fn restore_entries_apply_clean_without_prev() {
        let (old, head, edited) = ("l0", "h0", "x0");
        let base = BaseRef {
            oid: old.to_string(),
            size: 5,
            objs: None,
        };
        let revert = FileEntry {
            path: "a.txt".to_string(),
            op: "put".to_string(),
            orig: None,
            mode: Some("100644".to_string()),
            oid: Some(head.to_string()),
            size: Some(5),
            chunk: Some(1024),
            objs: Some(Vec::new()),
            base: Some(base.clone()),
            prev: None,
        };
        let gone = FileEntry {
            path: "gone.txt".to_string(),
            op: "delete".to_string(),
            mode: None,
            oid: None,
            size: None,
            chunk: None,
            objs: None,
            base: Some(base),
            ..revert.clone()
        };
        let who = "LAPTOP-A";
        assert_eq!(rule("a.txt", &revert, Some(old), None, who), Rule::Clean);
        assert_eq!(rule("a.txt", &revert, Some(head), None, who), Rule::Have);
        let merge = Rule::Merge {
            mine: edited.to_string(),
            base: Some(old.to_string()),
        };
        assert_eq!(rule("a.txt", &revert, Some(edited), None, who), merge);
        assert_eq!(rule("gone.txt", &gone, Some(old), None, who), Rule::Clean);
        assert_eq!(rule("gone.txt", &gone, None, None, who), Rule::Have);
        let kept = rule("gone.txt", &gone, Some(edited), None, who);
        assert!(matches!(kept, Rule::Conflict(_)), "{kept:?}");
    }

    /// E5: the merge starts from `prev` when its blob is here (a HEAD-based merge would
    /// conflict); a `prev` that is not here is a conflict, never a merge from HEAD.
    #[test]
    fn prev_is_the_merge_base() {
        let Some(dir) = test_repo("get-prev", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-prev-core");
        let key = crate::synckey::test_key();
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let ten = lines(10, None);
        twrite(&dir, "a.txt", &ten);
        tgit(&dir, &["commit", "-q", "-am", "ten"]);
        // The uploader got line 1 = "prev" from here and changed line 5; line 1 changed here
        // again since.
        let prev = edit(1, "prev");
        let text = String::from_utf8(prev.clone()).unwrap();
        let theirs = text.replace("line 5\n", "theirs\n");
        twrite(&dir, "a.txt", &edit(1, "mine"));
        let mut a = put(&dir, "a.txt", Some(&ten), theirs.as_bytes());
        a.prev = Some(syncgit::hash_bytes(&dir, &prev, HashMode::Store).unwrap());
        let s = stream(vec![a.clone()]);
        let repo = test_ref(&dir);
        let one = req(Some(&["a.txt"]));
        let out = apply(&core, &w, &repo, &key, &s, &one).unwrap();
        assert_eq!(out["applied"][0]["how"], "merge", "{out}");
        let want = theirs.replace("prev\n", "mine\n");
        assert_eq!(read(&dir, "a.txt"), want.as_bytes());
        // Not here: a conflict.
        twrite(&dir, "a.txt", &edit(1, "mine"));
        a.prev = Some(oid_of(&dir, b"never here\n"));
        let s = stream(vec![a]);
        let got = states(&core, &repo, &s);
        assert_eq!(got["a.txt"], (State::Conflict, NO_BASE.to_string()));
        let out = apply(&core, &w, &repo, &key, &s, &one).unwrap();
        assert_eq!(out["conflicts"].as_array().map(Vec::len), Some(1), "{out}");
        assert_eq!(read(&dir, "a.txt"), edit(1, "mine"));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// E5b: the uploader built on X (prev) and this computer went back to HEAD since: its Get
    /// does not take that as "unchanged here" (2.3 did, and the revert was lost).
    #[test]
    fn a_revert_here_is_not_overwritten() {
        let Some(dir) = test_repo("get-revert", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-revert-core");
        let x = b"a.txt\nmore\n";
        let stored = syncgit::hash_bytes(&dir, x, HashMode::Store).unwrap();
        let theirs = b"a.txt\nmore\nand more\n";
        let mut e = put(&dir, "a.txt", Some(b"a.txt\n"), theirs);
        let repo = test_ref(&dir);
        let old = states(&core, &repo, &stream(vec![e.clone()]));
        assert_eq!(old["a.txt"].0, State::Clean, "2.3 takes it");
        e.prev = Some(stored);
        let now = states(&core, &repo, &stream(vec![e]));
        assert_ne!(now["a.txt"].0, State::Clean, "{now:?}");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// E9: the blobs Get downloads are stored here (a later `prev` can name them).
    #[test]
    fn get_stores_the_blobs_it_downloads() {
        let Some(dir) = test_repo("get-stores", &["a.txt"]) else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-stores-core");
        let key = crate::synckey::test_key();
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        let e = put(&dir, "a.txt", Some(b"a.txt\n"), b"theirs, stored\n");
        let t = e.oid.clone().unwrap();
        assert_eq!(syncgit::read_blob(&dir, &t).unwrap(), None);
        let s = stream(vec![e]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &req(None)).unwrap();
        assert_eq!(out["applied"].as_array().map(Vec::len), Some(1), "{out}");
        tgit(&dir, &["cat-file", "-e", &t]);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The source on a new branch `b` (its upstream main) with one more commit: its stream.
    fn branch_stream(src: &Path, b: &str) -> StreamState {
        tgit(src, &["checkout", "-q", "-b", b]);
        tgit(src, &["branch", "-q", "--set-upstream-to=origin/main"]);
        twrite(src, &format!("{b}.txt"), format!("on {b}\n").as_bytes());
        tgit(src, &["add", "-A"]);
        tgit(src, &["commit", "-q", "-m", "On the branch"]);
        let mut s = commits_stream(src);
        s.branch = b.to_string();
        if let Some(c) = s.commits.as_mut() {
            c.git_ref = format!("refs/heads/{b}");
        }
        s
    }

    /// `follow_branch` as WINDOWS-PC's Get step calls it.
    fn follow_with(
        core: &Arc<Core>,
        dir: &Path,
        s: &StreamState,
        echo: &HashMap<String, Option<String>>,
        mine: &dyn Fn(&str, &str) -> bool,
    ) -> Result<Followed, SvcError> {
        let key = crate::synckey::test_key();
        let repo = test_ref(dir);
        let cx = FollowCx {
            core,
            key: &key,
            repo: &repo,
            stream: s,
            echo,
            got: &s.got,
            mine,
            received: &HashMap::new(),
            peer_name: "WINDOWS-PC",
            fetched: false,
        };
        follow_branch(&cx)
    }

    fn on_branch(dir: &Path) -> String {
        tgit(dir, &["rev-parse", "--abbrev-ref", "HEAD"])
    }

    /// E8: the branch is made from the bundle, an existing one is fast-forwarded, one that is
    /// only on origin is fetched (and tracks it); each is switched to and logged.
    #[test]
    fn follow_creates_fast_forwards_or_fetches_the_branch() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-core");
        let dir = clone_of(&bare, "get-follow-b");
        let echo = HashMap::new();
        // An existing branch behind the commits: fast-forwarded.
        let s = branch_stream(&src, "feature");
        let tip = s.commits.as_ref().unwrap().tip.clone();
        tgit(&dir, &["branch", "-q", "feature"]);
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "switched"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        // Already there.
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!(f.how, "switched");
        // A new branch from the bundle.
        tgit(&dir, &["switch", "-q", "main"]);
        let s = branch_stream(&src, "second");
        let tip = s.commits.as_ref().unwrap().tip.clone();
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("second", "created"));
        assert_eq!(on_branch(&dir), "second");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(read(&dir, "second.txt"), b"on second\n");
        // Only on origin: fetched quietly, tracking it.
        tgit(&dir, &["switch", "-q", "main"]);
        tgit(&src, &["push", "-q", "origin", "second:pushed"]);
        let mut s = stream(Vec::new());
        s.branch = "pushed".to_string();
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("pushed", "fetched"));
        assert_eq!(on_branch(&dir), "pushed");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        let up = tgit(&dir, &["rev-parse", "--abbrev-ref", "pushed@{upstream}"]);
        assert_eq!(up, "origin/pushed");
        // Nowhere: the commits are needed first; a detached peer is never followed.
        tgit(&dir, &["switch", "-q", "main"]);
        s.branch = "nowhere".to_string();
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_SYNC_NEEDS_BASE", "{}", e.message);
        s.branch = "(detached)".to_string();
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_BADPARAM");
        let repo = test_ref(&dir);
        let kinds = applylog::kinds(&repo.common, &repo.wt);
        assert_eq!(kinds, ["follow", "follow", "follow"]);
        // Undo get goes back to main and removes the fetched branch.
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        tgit(&dir, &["switch", "-q", "pushed"]);
        let u = applylog::undo(&w, &repo, None, false).unwrap();
        assert_eq!(u["skipped"].as_array().map(Vec::len), Some(0), "{u}");
        assert_eq!(on_branch(&dir), "main");
        let gone = syncgit::rev_parse(&dir, "refs/heads/pushed").unwrap();
        assert_eq!(gone, None);
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// E8: a branch in use in another folder, changes of this copy's own, and a local branch
    /// with commits the peer never got (no switch, no ref moved: `<b>-from-<slug>`).
    #[test]
    fn follow_refuses_or_keeps_a_diverged_branch() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-no") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-no-core");
        let dir = clone_of(&bare, "get-follow-no-b");
        let s = branch_stream(&src, "feature");
        let tip = s.commits.as_ref().unwrap().tip.clone();
        // This computer has its own commit on feature.
        tgit(&dir, &["switch", "-q", "-c", "feature"]);
        twrite(&dir, "here.txt", b"here\n");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "Here"]);
        let ours = tgit(&dir, &["rev-parse", "HEAD"]);
        tgit(&dir, &["switch", "-q", "main"]);
        let mut echo = HashMap::new();
        // feature in use in a linked worktree.
        let linked = dir.with_file_name(format!("tp-svc-get-follow-no-l-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&linked);
        let linked_s = linked.to_string_lossy().into_owned();
        let add = ["worktree", "add", "-q", linked_s.as_str(), "feature"];
        tgit(&dir, &add);
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_SYNC_BRANCH_BUSY");
        let busy = "WINDOWS-PC is on feature, which another folder here uses.";
        assert_eq!(e.message, busy);
        let remove = ["worktree", "remove", "--force", linked_s.as_str()];
        tgit(&dir, &remove);
        // A change of this copy's own: refused, with its path.
        twrite(&dir, "own.txt", b"own\n");
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_SYNC_LOCAL");
        let text = "WINDOWS-PC switched to feature. This copy has its own changes on main.";
        assert_eq!(e.message, text);
        let paths = e.data.unwrap()["paths"].clone();
        assert_eq!(paths.as_array().map(Vec::len), Some(1), "{paths}");
        // The peer's version (echo) is not a change of this copy's own.
        echo.insert("own.txt".to_string(), Some(oid_of(&dir, b"own\n")));
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!(f.how, "frombranch");
        assert_eq!(f.branch, "feature-from-laptop-a");
        assert_eq!(on_branch(&dir), "main");
        assert_eq!(tgit(&dir, &["rev-parse", "feature"]), ours);
        assert_eq!(tgit(&dir, &["rev-parse", "feature-from-laptop-a"]), tip);
        assert_eq!(read(&dir, "own.txt"), b"own\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// E10b and "never forced": the source's upload (in `mine`) that the peer built its new
    /// branch on is carried over (the commit's version written); a path that is the peer's
    /// version but not the commit's stops the follow before anything moves.
    #[test]
    fn follow_carries_the_upload_the_peer_built_on() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-up") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-up-core");
        let dir = clone_of(&bare, "get-follow-up-b");
        twrite(&dir, "a.txt", b"a, uploaded\n");
        let up = oid_of(&dir, b"a, uploaded\n");
        twrite(&src, "a.txt", b"a, uploaded and changed\n");
        let mut s = branch_stream(&src, "feature");
        let tip = s.commits.as_ref().unwrap().tip.clone();
        // Echoed but not what the commit was built on: refused, nothing moved.
        let mut echo = HashMap::new();
        echo.insert("a.txt".to_string(), Some(up.clone()));
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_SYNC_LOCAL", "{}", e.message);
        assert_eq!(on_branch(&dir), "main");
        let made = syncgit::rev_parse(&dir, "refs/heads/feature").unwrap();
        assert_eq!(made, None);
        assert_eq!(read(&dir, "a.txt"), b"a, uploaded\n");
        // Uploaded from here and got there: followed.
        s.got.insert("a.txt".to_string(), up.clone());
        let mine = |rel: &str, oid: &str| rel == "a.txt" && oid == up;
        let f = follow_with(&core, &dir, &s, &HashMap::new(), &mine).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "created"));
        assert_eq!(f.reset, ["a.txt"]);
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(read(&dir, "a.txt"), b"a, uploaded and changed\n");
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A1: the commits are a conflict here, so no file of the upload is written either: their
    /// versions are based on the commits (a merge here dropped what the commits changed).
    #[test]
    fn a_commits_conflict_writes_no_file() {
        let Some((bare, src)) = syncgit::test_pushed("get-ff-hold") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-ff-hold-core");
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        twrite(&src, "r.txt", &ten);
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "ten"]);
        tgit(&src, &["push", "-q"]);
        let dir = clone_of(&bare, "get-ff-hold-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        // The source commits line 2 of r.txt (and a.txt), then edits line 9 of r.txt.
        let committed = edit(2, "committed");
        twrite(&src, "r.txt", &committed);
        twrite(&src, "a.txt", b"v1\n");
        tgit(&src, &["commit", "-q", "-am", "Change"]);
        let mut s = commits_stream(&src);
        let text = String::from_utf8(committed.clone()).unwrap();
        let theirs = text.replace("line 9\n", "theirs\n");
        let r = put(&dir, "r.txt", Some(committed.as_slice()), theirs.as_bytes());
        s.files.insert("r.txt".to_string(), r);
        // a.txt changed here: the commits are a conflict.
        twrite(&dir, "a.txt", b"local edit\n");
        let head0 = tgit(&dir, &["rev-parse", "HEAD"]);
        let mut one = commits_req();
        one.paths = Some(vec!["r.txt".to_string()]);
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &one).unwrap();
        assert_eq!(out["commits"]["how"], "conflict", "{out}");
        assert_eq!(out["applied"].as_array().map(Vec::len), Some(0), "{out}");
        assert_eq!(
            read(&dir, "r.txt"),
            ten,
            "r.txt was merged without the commit"
        );
        let skipped = out["skipped"].as_array().unwrap();
        let path = skipped[0]["path"].as_str().unwrap();
        assert!(path.ends_with("r.txt"), "{out}");
        assert_eq!(skipped[0]["reason"], "waits for the commits from LAPTOP-A");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head0);
        assert_eq!(read(&dir, "a.txt"), b"local edit\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2A4: the uploader's HEAD is not here (this copy has a commit of its own, so the commits
    /// do not come): a file that would merge against the uploader's HEAD version is a conflict
    /// that waits for them, and a clean file is written. With its HEAD here the file merges.
    #[test]
    fn a_merge_waits_for_the_uploader_head() {
        let Some((bare, src)) = syncgit::test_pushed("get-behind") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-behind-core");
        let key = crate::synckey::test_key();
        let ten = lines(10, None);
        twrite(&src, "r.txt", &ten);
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "ten"]);
        tgit(&src, &["push", "-q"]);
        let dir = clone_of(&bare, "get-behind-b");
        let w = crate::fs::test_workspace(vec![dir.clone()]);
        twrite(&dir, "here.txt", b"here\n");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "Here"]);
        // The source commits line 2 of r.txt, then edits line 9.
        let committed = edit(2, "committed");
        twrite(&src, "r.txt", &committed);
        tgit(&src, &["commit", "-q", "-am", "Change"]);
        let text = String::from_utf8(committed.clone()).unwrap();
        let theirs = text.replace("line 9\n", "theirs\n");
        let r = put(&dir, "r.txt", Some(committed.as_slice()), theirs.as_bytes());
        let mut s = stream(vec![r, put(&dir, "n.txt", None, b"new\n")]);
        s.head = Some(tgit(&src, &["rev-parse", "HEAD"]));
        let both = req(Some(&["r.txt", "n.txt"]));
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &both).unwrap();
        let conflicts = out["conflicts"].as_array().unwrap();
        assert_eq!(conflicts.len(), 1, "{out}");
        let reason = "waits for the commits from LAPTOP-A";
        assert_eq!(conflicts[0]["reason"], reason, "{out}");
        assert_eq!(read(&dir, "r.txt"), ten);
        assert_eq!(read(&dir, "n.txt"), b"new\n");
        s.head = Some(tgit(&dir, &["rev-parse", "HEAD"]));
        let out = apply(&core, &w, &test_ref(&dir), &key, &s, &both).unwrap();
        assert_eq!(out["conflicts"].as_array().map(Vec::len), Some(0), "{out}");
        assert_eq!(read(&dir, "r.txt"), edit(9, "theirs"));
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A8: the commit's version of a copied file, then the source's newer edit of it, in one Get:
    /// Undo get puts back what was here before it (it said "edited after Get").
    #[test]
    fn undo_after_a_fast_forward_and_a_newer_edit() {
        let Some(c) = copied_then_committed("get-undo-newer") else {
            return;
        };
        let (dir, key) = (&c.dir, crate::synckey::test_key());
        let mut s = c.commits.clone();
        let newer = put(dir, "a.txt", Some(b"a, changed\n"), b"a, changed again\n");
        s.files.insert("a.txt".to_string(), newer);
        let mut r = commits_req();
        r.paths = Some(vec!["a.txt".to_string()]);
        let out = apply(&c.core, &c.w, &test_ref(dir), &key, &s, &r).unwrap();
        assert_eq!(out["commits"]["how"], "ff", "{out}");
        assert_eq!(read(dir, "a.txt"), b"a, changed again\n");
        let u = match applylog::undo(&c.w, &test_ref(dir), None, false) {
            Ok(u) => u,
            Err(e) => panic!("{}: {}", e.code, e.message),
        };
        assert_eq!(u["skipped"].as_array().map(Vec::len), Some(0), "{u}");
        assert_eq!(tgit(dir, &["rev-parse", "HEAD"]), c.head0);
        assert_eq!(read(dir, "a.txt"), b"a, changed\n");
        assert_eq!(read(dir, "b.txt"), b"b, new\n");
        assert_eq!(tgit(dir, &["diff", "--cached", "--name-only"]), "");
        c.clean_up();
    }

    /// A3: ff-prep readies a fast-forward only: toward a tip beside HEAD (diverged) or behind it
    /// nothing is staged or written.
    #[test]
    fn ff_prep_only_readies_a_fast_forward() {
        let Some((bare, src)) = syncgit::test_pushed("get-prep-ff") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-prep-ff-core");
        let dir = clone_of(&bare, "get-prep-ff-b");
        let h0 = tgit(&dir, &["rev-parse", "HEAD"]);
        // The source pushes a.txt v2; this copy has a commit of its own and a.txt v2 unstaged.
        twrite(&src, "a.txt", b"v2\n");
        tgit(&src, &["commit", "-q", "-am", "Pushed"]);
        tgit(&src, &["push", "-q"]);
        tgit(&dir, &["fetch", "-q"]);
        twrite(&dir, "here.txt", b"here\n");
        tgit(&dir, &["add", "here.txt"]);
        tgit(&dir, &["commit", "-q", "-m", "Here"]);
        twrite(&dir, "a.txt", b"v2\n");
        let (repo, got) = (test_ref(&dir), BTreeMap::new());
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let tip = tgit(&dir, &["rev-parse", "origin/main"]);
        let prep = ff_prep(&core, &repo, &head, &tip, &got, &nobody, &HashMap::new()).unwrap();
        assert_eq!(prep, FfPrep::default());
        assert_eq!(tgit(&dir, &["diff", "--cached", "--name-only"]), "");
        let prep = ff_prep(&core, &repo, &head, &h0, &got, &nobody, &HashMap::new()).unwrap();
        assert_eq!(prep, FfPrep::default());
        assert!(applylog::kinds(&repo.common, &repo.wt).is_empty());
        assert_eq!(read(&dir, "a.txt"), b"v2\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A3: an ff-prep whose fast-forward did not happen (the pull failed) is put back; after the
    /// fast-forward it stays.
    #[test]
    fn an_ff_prep_without_its_fast_forward_is_put_back() {
        let Some((bare, src)) = syncgit::test_pushed("get-prep-back") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-prep-back-core");
        let dir = clone_of(&bare, "get-prep-back-b");
        for d in [&src, &dir] {
            twrite(d, "a.txt", b"a, changed\n");
        }
        tgit(&src, &["commit", "-q", "-am", "Pushed"]);
        tgit(&src, &["push", "-q"]);
        tgit(&dir, &["fetch", "-q"]);
        let (repo, got) = (test_ref(&dir), BTreeMap::new());
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let tip = tgit(&dir, &["rev-parse", "origin/main"]);
        let prep = ff_prep(&core, &repo, &head, &tip, &got, &nobody, &HashMap::new()).unwrap();
        assert_eq!(prep.staged, ["a.txt"]);
        let id = prep.batch.clone().unwrap();
        assert!(applylog::roll_back_unmoved(&repo, &id).unwrap());
        assert_eq!(tgit(&dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(tgit(&dir, &["diff", "--name-only"]), "a.txt");
        assert_eq!(read(&dir, "a.txt"), b"a, changed\n");
        let prep = ff_prep(&core, &repo, &head, &tip, &got, &nobody, &HashMap::new()).unwrap();
        let id = prep.batch.clone().unwrap();
        tgit(&dir, &["merge", "-q", "--ff-only", "origin/main"]);
        assert!(!applylog::roll_back_unmoved(&repo, &id).unwrap());
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), tip);
        assert_eq!(tgit(&dir, &["status", "--porcelain"]), "");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2A6: a file edited after the ff-prep (during the pull) stays as it is when the prep is
    /// put back: only its index entry goes back.
    #[test]
    fn putting_an_ff_prep_back_keeps_a_newer_edit() {
        let Some((bare, src)) = syncgit::test_pushed("get-prep-edit") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-prep-edit-core");
        let dir = clone_of(&bare, "get-prep-edit-b");
        for d in [&src, &dir] {
            twrite(d, "a.txt", b"a, changed\n");
        }
        tgit(&src, &["commit", "-q", "-am", "Pushed"]);
        tgit(&src, &["push", "-q"]);
        tgit(&dir, &["fetch", "-q"]);
        let (repo, got) = (test_ref(&dir), BTreeMap::new());
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let tip = tgit(&dir, &["rev-parse", "origin/main"]);
        let prep = ff_prep(&core, &repo, &head, &tip, &got, &nobody, &HashMap::new()).unwrap();
        assert_eq!(prep.staged, ["a.txt"]);
        twrite(&dir, "a.txt", b"a, edited during the pull\n");
        let id = prep.batch.clone().unwrap();
        assert!(applylog::roll_back_unmoved(&repo, &id).unwrap());
        assert_eq!(read(&dir, "a.txt"), b"a, edited during the pull\n");
        assert_eq!(tgit(&dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), head);
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A2: no commits in the upload and a local branch behind the peer's HEAD: the HEAD is
    /// fetched and the branch fast-forwarded to it before the switch (the Get after a switch to
    /// the old commit merged against the peer's HEAD and dropped the commits in between).
    #[test]
    fn follow_without_commits_goes_to_the_peer_head() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-head") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-head-core");
        let dir = clone_of(&bare, "get-follow-head-b");
        let echo = HashMap::new();
        // feature here at the first commit; the peer's feature is one commit further, pushed.
        tgit(&dir, &["branch", "-q", "feature"]);
        tgit(&src, &["checkout", "-q", "-b", "feature"]);
        twrite(&src, "a.txt", b"a, on feature\n");
        tgit(&src, &["commit", "-q", "-am", "On feature"]);
        tgit(&src, &["push", "-q", "origin", "feature"]);
        let f1 = tgit(&src, &["rev-parse", "HEAD"]);
        let mut s = stream(Vec::new());
        s.branch = "feature".to_string();
        s.head = Some(f1.clone());
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "switched"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), f1);
        assert_eq!(read(&dir, "a.txt"), b"a, on feature\n");
        // The peer's HEAD is nowhere: nothing moves.
        tgit(&dir, &["switch", "-q", "main"]);
        tgit(&dir, &["branch", "-q", "other"]);
        s.branch = "other".to_string();
        s.head = Some("1".repeat(40));
        let e = follow_with(&core, &dir, &s, &echo, &nobody).err().unwrap();
        assert_eq!(e.code, "E_SYNC_NEEDS_BASE", "{}", e.message);
        assert_eq!(on_branch(&dir), "main");
        // A local branch with a commit of its own: the peer's HEAD goes to `<b>-from-<slug>`.
        tgit(&dir, &["switch", "-q", "-c", "mine"]);
        twrite(&dir, "mine.txt", b"mine\n");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "Mine"]);
        let ours = tgit(&dir, &["rev-parse", "HEAD"]);
        tgit(&dir, &["switch", "-q", "main"]);
        s.branch = "mine".to_string();
        s.head = Some(f1.clone());
        let f = follow_with(&core, &dir, &s, &echo, &nobody).unwrap();
        assert_eq!(
            (f.branch.as_str(), f.how),
            ("mine-from-laptop-a", "frombranch")
        );
        assert_eq!(on_branch(&dir), "main");
        assert_eq!(tgit(&dir, &["rev-parse", "mine"]), ours);
        assert_eq!(tgit(&dir, &["rev-parse", "mine-from-laptop-a"]), f1);
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R3A4: the quiet fetch runs before the repository lock ([`follow_fetch`]); under the lock
    /// `follow_branch` fetches no more.
    #[test]
    fn follow_fetches_before_the_lock() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-pre") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-pre-core");
        let dir = clone_of(&bare, "get-follow-pre-b");
        tgit(&src, &["checkout", "-q", "-b", "feature"]);
        twrite(&src, "a.txt", b"a, F1\n");
        tgit(&src, &["commit", "-q", "-am", "F1"]);
        tgit(&src, &["push", "-q", "origin", "feature"]);
        let f1 = tgit(&src, &["rev-parse", "HEAD"]);
        let mut s = stream(Vec::new());
        s.branch = "feature".to_string();
        s.head = Some(f1.clone());
        let key = crate::synckey::test_key();
        let repo = test_ref(&dir);
        let none = HashMap::new();
        let mine: &dyn Fn(&str, &str) -> bool = &nobody;
        let mut cx = FollowCx {
            core: &core,
            key: &key,
            repo: &repo,
            stream: &s,
            echo: &none,
            got: &s.got,
            mine,
            received: &none,
            peer_name: "WINDOWS-PC",
            fetched: true,
        };
        // The fetch ran already (and found nothing): none under the lock.
        let e = follow_branch(&cx).err().unwrap();
        assert_eq!(e.code, "E_SYNC_NEEDS_BASE", "{}", e.message);
        assert!(syncgit::rev_parse(&dir, "refs/remotes/origin/feature")
            .unwrap()
            .is_none());
        cx.fetched = false;
        follow_fetch(&cx).unwrap();
        assert_eq!(tgit(&dir, &["rev-parse", "origin/feature"]), f1);
        cx.fetched = true;
        let f = follow_branch(&cx).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "fetched"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), f1);
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2A3: no local branch and no commits, and an `origin/<b>` an earlier fetch left behind the
    /// peer's pushed HEAD: the new branch starts at the peer's HEAD (fetched), not at the old
    /// `origin/<b>`, and tracks it.
    #[test]
    fn follow_never_starts_at_an_old_origin_branch() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-old") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-old-core");
        let dir = clone_of(&bare, "get-follow-old-b");
        tgit(&src, &["checkout", "-q", "-b", "feature"]);
        twrite(&src, "a.txt", b"a, F1\n");
        tgit(&src, &["commit", "-q", "-am", "F1"]);
        tgit(&src, &["push", "-q", "origin", "feature"]);
        tgit(&dir, &["fetch", "-q"]);
        let f1 = tgit(&src, &["rev-parse", "HEAD"]);
        assert_eq!(tgit(&dir, &["rev-parse", "origin/feature"]), f1);
        twrite(&src, "a.txt", b"a, F2\n");
        tgit(&src, &["commit", "-q", "-am", "F2"]);
        tgit(&src, &["push", "-q", "origin", "feature"]);
        let f2 = tgit(&src, &["rev-parse", "HEAD"]);
        let mut s = stream(Vec::new());
        s.branch = "feature".to_string();
        s.head = Some(f2.clone());
        let f = follow_with(&core, &dir, &s, &HashMap::new(), &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "fetched"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(tgit(&dir, &["rev-parse", "HEAD"]), f2);
        assert_eq!(read(&dir, "a.txt"), b"a, F2\n");
        let up = tgit(&dir, &["rev-parse", "--abbrev-ref", "feature@{upstream}"]);
        assert_eq!(up, "origin/feature");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A5: a folder that is its own repository (a nested worktree) is carried by the switch as it
    /// is: not a change of this copy's own.
    #[test]
    fn follow_carries_a_nested_repository() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-nested") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-nested-core");
        let dir = clone_of(&bare, "get-follow-nested-b");
        twrite(&dir, ".claude/worktrees/x/inner.txt", b"inner\n");
        tgit(
            &dir.join(".claude").join("worktrees").join("x"),
            &["init", "-q"],
        );
        let s = branch_stream(&src, "feature");
        let f = follow_with(&core, &dir, &s, &HashMap::new(), &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "created"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(read(&dir, ".claude/worktrees/x/inner.txt"), b"inner\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A6: the follow's `git switch` runs the repository's own filters (git-lfs writes its files,
    /// not their pointers). Here a required filter that cannot start: the switch stops and the
    /// follow is put back (with the sync flags the switch ran without the filter).
    #[test]
    fn follow_switch_runs_the_repository_filters() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-lfs") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-lfs-core");
        let dir = clone_of(&bare, "get-follow-lfs-b");
        let s = branch_stream(&src, "feature");
        twrite(&dir, ".git/info/attributes", b"feature.txt filter=tpx\n");
        tgit(&dir, &["config", "filter.tpx.smudge", "tp-no-such-filter"]);
        tgit(&dir, &["config", "filter.tpx.required", "true"]);
        let res = follow_with(&core, &dir, &s, &HashMap::new(), &nobody);
        assert!(res.is_err(), "the switch ran without the filter: {res:?}");
        assert_eq!(on_branch(&dir), "main");
        assert_eq!(
            syncgit::rev_parse(&dir, "refs/heads/feature").unwrap(),
            None
        );
        assert!(!dir.join("feature.txt").exists());
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2A5: commits from a bundle carry no LFS objects: an LFS smudge that cannot get one (here
    /// it cannot run at all, `required` as `git lfs install` sets it) leaves the file as stored
    /// and the switch goes on.
    #[test]
    fn follow_switch_keeps_a_missing_lfs_object_as_stored() {
        let Some((bare, src)) = syncgit::test_pushed("get-follow-nolfs") else {
            return;
        };
        let (core, base) = crate::svccore::test_core("get-follow-nolfs-core");
        let dir = clone_of(&bare, "get-follow-nolfs-b");
        let s = branch_stream(&src, "feature");
        twrite(&dir, ".git/info/attributes", b"feature.txt filter=lfs\n");
        let smudge = ["config", "filter.lfs.smudge", "tp-no-such-lfs-filter"];
        tgit(&dir, &smudge);
        tgit(&dir, &["config", "filter.lfs.required", "true"]);
        let f = follow_with(&core, &dir, &s, &HashMap::new(), &nobody).unwrap();
        assert_eq!((f.branch.as_str(), f.how), ("feature", "created"));
        assert_eq!(on_branch(&dir), "feature");
        assert_eq!(read(&dir, "feature.txt"), b"on feature\n");
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// A7: a checkout cut off (git ran past its time and was stopped) puts back what was
    /// readied: the fast-forward's staged paths and the follow's new branch.
    #[test]
    fn a_cut_off_checkout_is_put_back() {
        let Some(c) = copied_then_committed("get-cut") else {
            return;
        };
        let (dir, key) = (&c.dir, crate::synckey::test_key());
        let (src, bare) = (c.dirs[1].clone(), c.dirs[2].clone());
        let other = clone_of(&bare, "get-cut-f");
        let s = branch_stream(&src, "feature");
        *lock(&syncgit::CUT_CHECKOUTS) = Some(dir.clone());
        let res = apply(
            &c.core,
            &c.w,
            &test_ref(dir),
            &key,
            &c.commits,
            &commits_req(),
        );
        let e = res.err().unwrap();
        assert_eq!(e.code, "E_TIMEOUT", "{}", e.message);
        assert_eq!(tgit(dir, &["rev-parse", "HEAD"]), c.head0);
        assert_eq!(tgit(dir, &["diff", "--cached", "--name-only"]), "");
        assert_eq!(read(dir, "a.txt"), b"a, changed\n");
        assert_eq!(read(dir, "b.txt"), b"b, new\n");
        *lock(&syncgit::CUT_CHECKOUTS) = Some(other.clone());
        let res = follow_with(&c.core, &other, &s, &HashMap::new(), &nobody);
        *lock(&syncgit::CUT_CHECKOUTS) = None;
        let e = res.err().unwrap();
        assert_eq!(e.code, "E_TIMEOUT", "{}", e.message);
        assert_eq!(on_branch(&other), "main");
        assert_eq!(
            syncgit::rev_parse(&other, "refs/heads/feature").unwrap(),
            None
        );
        let _ = std::fs::remove_dir_all(&other);
        c.clean_up();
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
