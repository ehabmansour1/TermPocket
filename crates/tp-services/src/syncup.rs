//! Upload (M4 §5): the candidates from `git status`, normalised content, renames, bases, the
//! bundle of "Upload with commits", sealing and sending to the relay; Remove Upload (§5.10); and
//! the candidate pack of a live export (§7.4 step 3), which `synclive` seals and pages.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::SvcError;
use crate::fs::set_field;
use crate::git::{self, OnTimeout};
use crate::gitparse::{Entry, Kind};
use crate::search::glob_match;
use crate::svccore::Core;
use crate::syncfmt::{
    self, BaseRef, BlobPlan, Body, Commits, FileEntry, RepoInfo, Sealed, SetInfo, StreamInfo,
};
use crate::syncgit::{self, IndexChange, RepoRef, TreeItem};
use crate::synckey::SyncKey;
use crate::syncnet::{self, Limits};
use crate::syncstore;
use crate::util::{hex, lock, now_ms, random_bytes, sha256};

/// Larger files are not uploaded (D19).
pub(crate) const MAX_FILE: u64 = 8 * 1024 * 1024;
/// At most this many files per upload.
const MAX_FILES: usize = 2000;
/// A base above this size is not uploaded when HEAD is pushed (the other side can fetch it).
const PUSHED_BASE_CAP: u64 = 256 * 1024;
/// A live export carries at most this much (raw bytes; sealing adds a little).
const EXPORT_CAP: u64 = 64 * 1024 * 1024;
const LFS_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
/// Blobs up to this size are read to look for an LFS pointer.
const LFS_SNIFF: u64 = 1024;
/// Default excludes on the basename, compared in lowercase (D19).
const SECRET_GLOBS: [&str; 4] = [".env*", "*.pem", "*.key", "id_*"];
const PUT_WORKERS: usize = 3;
/// Bytes per `POST /log` request (bodies plus headers, estimated).
const REQUEST_BYTES: usize = 1024 * 1024;
/// Raw bytes of git blobs loaded at once while sealing.
const LOAD_BATCH: u64 = 48 * 1024 * 1024;
const SUBJECTS: usize = 20;
const SUBJECT_CHARS: usize = 200;
/// Restore entries per set (2.4, C5.4), and how long one is repeated in later sets.
const RESTORE_MAX: usize = 500;
const RESTORE_KEEP_MS: u64 = 7 * 24 * 3600 * 1000;
/// Paths held back by the secret glob that an upload's answer names.
const SECRET_SHOWN: usize = 20;
/// New content read back from a scratch object directory per upload (`store_blobs` false; the
/// rest is stored as before).
const SCRATCH_CAP: u64 = 32 * 1024 * 1024;
/// syncgit's sync flags (no fsmonitor, no safecrlf failure, no LFS filter), for the runs in a
/// scratch object directory: the oids must be the ones `hash_paths` gives.
const SCRATCH_FLAGS: [&str; 12] = [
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

/// What an upload does to a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Put,
    Delete,
    Rename,
}

impl Op {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Op::Put => "put",
            Op::Delete => "delete",
            Op::Rename => "rename",
        }
    }
}

/// A changed path that may be uploaded (before hashing).
#[derive(Debug, Clone)]
pub(crate) struct Cand {
    pub rel: String,
    pub op: Op,
    pub orig: Option<String>,
    /// The HEAD blob it replaces (for a rename: of `orig`).
    pub base: Option<String>,
    pub mode: String,
}

/// Candidates and the paths that are not uploaded, with why.
pub(crate) struct Candidates {
    pub list: Vec<Cand>,
    pub skipped: Vec<(String, &'static str)>,
}

/// A candidate after hashing: its normalised blob and the base's size.
#[derive(Debug, Clone)]
pub(crate) struct Ready {
    pub rel: String,
    pub op: Op,
    pub orig: Option<String>,
    pub mode: String,
    pub oid: Option<String>,
    pub size: u64,
    pub base: Option<(String, u64)>,
}

/// The files to upload and the paths left out.
pub(crate) struct Prepared {
    pub ready: Vec<Ready>,
    pub skipped: Vec<(String, &'static str)>,
}

/// Where the bytes of an object come from.
enum Src {
    Git(String),
    Bytes(Vec<u8>),
}

/// One blob (or bundle) cut into chunks, with its object ids.
struct Blob {
    plan: BlobPlan,
    src: Src,
}

/// The commits of "Upload with commits".
pub(crate) struct Bundle {
    pub bytes: Vec<u8>,
    pub base: String,
    pub tip: String,
    pub branch: String,
    pub count: u64,
    pub subjects: Vec<String>,
}

/// A raw blob of a live export: `o` = the oid, or `bundle:<sha256 hex>`.
pub(crate) struct PackBlob {
    pub o: String,
    pub bytes: Vec<u8>,
}

/// The records (bodies, not sealed yet) and blobs of a live export (M4 §10.3).
pub(crate) struct Pack {
    pub tags: Vec<String>,
    pub records: Vec<Body>,
    pub blobs: Vec<PackBlob>,
}

/// Counts of an object upload.
#[derive(Default)]
struct Sent {
    sent: u64,
    reused: u64,
    bytes: u64,
}

// ---- candidates (M4 §5.2) --------------------------------------------------------------------

/// The entry (or, for a rename, its original) is in `set`.
fn listed(set: &HashSet<String>, e: &Entry) -> bool {
    let orig = e.orig.as_ref();
    set.contains(&e.path) || orig.is_some_and(|o| set.contains(o))
}

/// The uploadable changes among status entries (only those in `only`, when given). LFS paths,
/// secrets (unless in `force`) and files over 8 MiB are moved to `skipped`.
pub(crate) fn candidates(
    repo: &RepoRef,
    entries: &[Entry],
    only: Option<&HashSet<String>>,
    force: &HashSet<String>,
) -> Result<Candidates, SvcError> {
    let mut list = Vec::new();
    let mut skipped = Vec::new();
    for e in entries {
        let wanted = only.is_none_or(|set| listed(set, e));
        if !wanted {
            continue;
        }
        match classify(repo, e) {
            Some(Ok(c)) => list.push(c),
            Some(Err(reason)) => skipped.push((e.path.clone(), reason)),
            None => {}
        }
    }
    let content: Vec<String> = list
        .iter()
        .filter(|c| c.op != Op::Delete)
        .map(|c| c.rel.clone())
        .collect();
    let lfs = syncgit::lfs_paths(&repo.top, &content)?;
    let mut kept = Vec::new();
    for c in list {
        let has_content = c.op != Op::Delete;
        if has_content && lfs.contains(&c.rel) {
            skipped.push((c.rel, "lfs"));
        } else if is_secret(&c.rel) && !force.contains(&c.rel) {
            skipped.push((c.rel, "secret"));
        } else if has_content && disk_size(repo, &c.rel) > MAX_FILE {
            skipped.push((c.rel, "large"));
        } else {
            kept.push(c);
        }
    }
    if kept.len() > MAX_FILES {
        let n = kept.len();
        let msg = format!("too many files to upload at once ({n}; limit {MAX_FILES})");
        return Err(SvcError::new("E_TOOBIG", msg));
    }
    Ok(Candidates {
        list: kept,
        skipped,
    })
}

fn classify(repo: &RepoRef, e: &Entry) -> Option<Result<Cand, &'static str>> {
    match e.kind {
        Kind::Ignored => None,
        Kind::Unmerged => Some(Err("unmerged")),
        Kind::Untracked => Some(untracked(repo, e)),
        Kind::Ordinary | Kind::Renamed => tracked(repo, e),
    }
}

fn untracked(repo: &RepoRef, e: &Entry) -> Result<Cand, &'static str> {
    // A folder that is its own repository is listed as one `dir/` entry (RV6).
    if e.path.ends_with('/') {
        return Err("submodule");
    }
    if bad_name(&e.path) {
        return Err("name");
    }
    let Ok(meta) = std::fs::symlink_metadata(repo.abs(&e.path)) else {
        return Err("unchanged");
    };
    if meta.is_symlink() {
        return Err("symlink");
    }
    if !meta.is_file() {
        return Err("submodule");
    }
    Ok(Cand {
        rel: e.path.clone(),
        op: Op::Put,
        orig: None,
        base: None,
        mode: exec_mode(&meta).to_string(),
    })
}

fn tracked(repo: &RepoRef, e: &Entry) -> Option<Result<Cand, &'static str>> {
    if e.sub.starts_with('S') {
        return Some(Err("submodule"));
    }
    if e.mode_w == "120000" || e.mode_h == "120000" {
        return Some(Err("symlink"));
    }
    if bad_name(&e.path) || e.orig.as_deref().is_some_and(bad_name) {
        return Some(Err("name"));
    }
    let base = nonzero(&e.oid_h);
    let meta = std::fs::symlink_metadata(repo.abs(&e.path)).ok();
    if meta.as_ref().is_some_and(std::fs::Metadata::is_symlink) {
        return Some(Err("symlink"));
    }
    let exists = meta.is_some();
    let mode = if e.mode_w == "100755" {
        "100755"
    } else {
        "100644"
    };
    let delete = |rel: &str| match &base {
        Some(b) => Ok(Cand {
            rel: rel.to_string(),
            op: Op::Delete,
            orig: None,
            base: Some(b.clone()),
            mode: mode.to_string(),
        }),
        // Staged as new, then deleted: nothing changed relative to HEAD.
        None => Err("unchanged"),
    };
    if e.kind == Kind::Renamed {
        let orig = e.orig.clone()?;
        if !exists {
            return Some(delete(&orig));
        }
        return Some(Ok(Cand {
            rel: e.path.clone(),
            op: Op::Rename,
            orig: Some(orig),
            base,
            mode: mode.to_string(),
        }));
    }
    // Removed from the index only: the file is also listed as untracked.
    if e.x == 'D' && e.y == '.' && exists {
        return None;
    }
    if e.y == 'D' || !exists {
        return Some(delete(&e.path));
    }
    Some(Ok(Cand {
        rel: e.path.clone(),
        op: Op::Put,
        orig: None,
        base,
        mode: mode.to_string(),
    }))
}

/// An oid that is not all zeros.
fn nonzero(oid: &str) -> Option<String> {
    let zero = oid.bytes().all(|b| b == b'0');
    (syncgit::valid_oid(oid) && !zero).then(|| oid.to_string())
}

/// Names `hash-object --stdin-paths` would misread (RV9): a newline or CR, a leading `"`, or not
/// UTF-8 (U+FFFD after gitparse's lossy decode).
pub(crate) fn bad_name(path: &str) -> bool {
    path.contains(['\n', '\r', '\u{FFFD}']) || path.starts_with('"')
}

/// The basename matches a default exclude (case-insensitive).
pub(crate) fn is_secret(rel: &str) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel).to_lowercase();
    let name: Vec<char> = name.chars().collect();
    SECRET_GLOBS.iter().any(|g| {
        let pattern: Vec<char> = g.to_lowercase().chars().collect();
        glob_match(&pattern, &name)
    })
}

fn disk_size(repo: &RepoRef, rel: &str) -> u64 {
    std::fs::symlink_metadata(repo.abs(rel)).map_or(0, |m| m.len())
}

#[cfg(unix)]
fn exec_mode(meta: &std::fs::Metadata) -> &'static str {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o111 != 0 {
        return "100755";
    }
    "100644"
}

#[cfg(not(unix))]
fn exec_mode(_meta: &std::fs::Metadata) -> &'static str {
    "100644"
}

// ---- normalised content, renames (M4 §5.3–5.4) -----------------------------------------------

/// Hashes the candidates as `git add` would (and stores the blobs), drops LFS pointers, files
/// over 8 MiB and puts equal to their base, then pairs deletes with new files into renames.
pub(crate) fn prepare(repo: &RepoRef, c: Candidates) -> Result<Prepared, SvcError> {
    Ok(prepare_with(repo, c, true)?.0)
}

/// [`prepare`]; with `store` false (2.4, C5.2) content git does not have yet is not stored but
/// returned (oid → normalised bytes), for the upload to send from memory.
fn prepare_with(
    repo: &RepoRef,
    c: Candidates,
    store: bool,
) -> Result<(Prepared, HashMap<String, Vec<u8>>), SvcError> {
    let Candidates { list, mut skipped } = c;
    let content: Vec<String> = list
        .iter()
        .filter(|c| c.op != Op::Delete)
        .map(|c| c.rel.clone())
        .collect();
    let oids = syncgit::hash_paths(&repo.top, &content, store)?;
    let by_rel: HashMap<String, String> = content.into_iter().zip(oids).collect();
    let mut wanted: Vec<String> = by_rel.values().cloned().collect();
    wanted.extend(list.iter().filter_map(|c| c.base.clone()));
    let mut sizes = syncgit::blob_sizes(&repo.top, &wanted)?;
    let loose = if store {
        HashMap::new()
    } else {
        loose_blobs(repo, &list, &by_rel, &mut sizes)?
    };
    let small: Vec<String> = by_rel
        .values()
        .filter(|o| !loose.contains_key(*o) && sizes.get(*o).is_some_and(|s| *s <= LFS_SNIFF))
        .cloned()
        .collect();
    let heads = syncgit::read_blobs(&repo.top, &small)?;
    let sniffed = |o: &String| loose.get(o).filter(|b| b.len() as u64 <= LFS_SNIFF);
    let head_of = |o: &String| heads.get(o).or_else(|| sniffed(o));
    let mut ready = Vec::new();
    for c in list {
        let oid = by_rel.get(&c.rel).cloned();
        let known = oid.as_ref().and_then(|o| sizes.get(o));
        let size = known.copied().unwrap_or(0);
        if let Some(o) = &oid {
            if size > MAX_FILE {
                skipped.push((c.rel, "large"));
                continue;
            }
            if head_of(o).is_some_and(|b| b.starts_with(LFS_POINTER)) {
                skipped.push((c.rel, "lfs"));
                continue;
            }
            // Only the index or the mode differs (or line endings git normalises).
            if c.op == Op::Put && c.base.as_deref() == Some(o.as_str()) {
                skipped.push((c.rel, "unchanged"));
                continue;
            }
        }
        let base = c.base.map(|b| {
            let s = sizes.get(&b).copied().unwrap_or(0);
            (b, s)
        });
        ready.push(Ready {
            rel: c.rel,
            op: c.op,
            orig: c.orig,
            mode: c.mode,
            oid,
            size,
            base,
        });
    }
    let ready = pair_renames(repo, ready)?;
    Ok((Prepared { ready, skipped }, loose))
}

/// The normalised content git does not have yet, hashed in a scratch object directory that is
/// removed after (2.4, C5.2): an upload without `store_blobs` adds no loose objects (Risk 8).
/// New files a delete may pair with, and renamed files (finding renames reads them both), are
/// stored as before, and so is content past [`SCRATCH_CAP`]. Adds every size. Keyed by oid.
fn loose_blobs(
    repo: &RepoRef,
    list: &[Cand],
    by_rel: &HashMap<String, String>,
    sizes: &mut HashMap<String, u64>,
) -> Result<HashMap<String, Vec<u8>>, SvcError> {
    let pairs = list.iter().any(|c| c.op == Op::Delete);
    let (mut scratch, mut stored) = (Vec::new(), Vec::new());
    let mut total = 0u64;
    for c in list {
        let Some(oid) = by_rel.get(&c.rel) else {
            continue;
        };
        if sizes.contains_key(oid) {
            continue;
        }
        let size = disk_size(repo, &c.rel);
        let pairable = pairs && (c.op == Op::Rename || (c.op == Op::Put && c.base.is_none()));
        if pairable || total + size > SCRATCH_CAP {
            stored.push(c.rel.clone());
        } else {
            total += size;
            scratch.push(c.rel.clone());
        }
    }
    let mut loose: HashMap<String, Vec<u8>> = HashMap::new();
    if !scratch.is_empty() {
        loose.extend(scratch_hash(repo, &scratch)?);
    }
    // Whatever the scratch run did not give back is stored as before.
    for rel in scratch {
        if by_rel.get(&rel).is_some_and(|o| !loose.contains_key(o)) {
            stored.push(rel);
        }
    }
    if !stored.is_empty() {
        syncgit::hash_paths(&repo.top, &stored, true)?;
        let oids = stored.iter().filter_map(|r| by_rel.get(r).cloned());
        let oids: Vec<String> = oids.collect();
        sizes.extend(syncgit::blob_sizes(&repo.top, &oids)?);
    }
    for (oid, bytes) in &loose {
        sizes.insert(oid.clone(), bytes.len() as u64);
    }
    Ok(loose)
}

/// Hashes working files into a fresh object directory under `termpocket/tmp` and reads them back
/// as (oid, bytes); the directory is removed after.
fn scratch_hash(repo: &RepoRef, rels: &[String]) -> Result<Vec<(String, Vec<u8>)>, SvcError> {
    let tmp = syncgit::tmp_dir(&repo.common);
    let dir = tmp.join(syncgit::tmp_name("objects-")?);
    std::fs::create_dir_all(&dir).map_err(internal)?;
    let found = scratch_run(repo, &dir, rels);
    remove_scratch(&dir);
    found
}

fn scratch_run(
    repo: &RepoRef,
    dir: &Path,
    rels: &[String],
) -> Result<Vec<(String, Vec<u8>)>, SvcError> {
    let env = [("GIT_OBJECT_DIRECTORY", dir.as_os_str())];
    let run = |name: &str, args: &[&str], input: &str| -> Result<Vec<u8>, SvcError> {
        let mut all: Vec<&str> = SCRATCH_FLAGS.to_vec();
        all.extend_from_slice(args);
        let (top, stdin) = (repo.top.as_path(), Some(input.as_bytes()));
        let out = git::run_git_env(top, &all, stdin, syncgit::LONG, OnTimeout::Kill, &env)?;
        if out.code != 0 {
            return Err(git::git_fail(name, &out));
        }
        Ok(out.stdout)
    };
    let hash = ["hash-object", "-w", "--stdin-paths"];
    let cat = ["cat-file", "--batch"];
    let mut out = Vec::new();
    for chunk in rels.chunks(500) {
        let mut names = String::new();
        for rel in chunk {
            names.push_str(rel);
            names.push('\n');
        }
        let hashed = run("hash-object", &hash, &names)?;
        let mut oids = String::new();
        for line in String::from_utf8_lossy(&hashed).lines() {
            oids.push_str(line.trim());
            oids.push('\n');
        }
        let raw = run("cat-file", &cat, &oids)?;
        let cut = || internal("git cat-file output was cut");
        out.extend(syncgit::parse_batch(&raw).ok_or_else(cut)?);
    }
    Ok(out)
}

/// Removes a scratch object directory (git makes objects read-only, which Windows may refuse
/// to delete).
fn remove_scratch(dir: &Path) {
    if std::fs::remove_dir_all(dir).is_ok() {
        return;
    }
    writable(dir);
    let _ = std::fs::remove_dir_all(dir);
}

/// Clears the read-only flag of every file under `dir`.
#[allow(clippy::permissions_set_readonly_false)] // git's own objects, deleted right after
fn writable(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            writable(&path);
        } else if let Ok(meta) = std::fs::metadata(&path) {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = std::fs::set_permissions(&path, perms);
        }
    }
}

/// Deletes and new files that git sees as renames become one `rename` (M4 §5.4). Only when there
/// is at least one of each.
fn pair_renames(repo: &RepoRef, ready: Vec<Ready>) -> Result<Vec<Ready>, SvcError> {
    let has_delete = ready.iter().any(|r| r.op == Op::Delete);
    let has_new = ready.iter().any(|r| r.op == Op::Put && r.base.is_none());
    if !has_delete || !has_new || repo.head.is_none() {
        return Ok(ready);
    }
    let mut changes: Vec<IndexChange> = Vec::new();
    for r in &ready {
        let oid = if r.op == Op::Delete {
            None
        } else {
            r.oid.clone()
        };
        changes.push(IndexChange {
            rel: r.rel.clone(),
            mode: r.mode.clone(),
            oid,
        });
        if let (Op::Rename, Some(orig)) = (r.op, &r.orig) {
            let gone = IndexChange {
                rel: orig.clone(),
                mode: r.mode.clone(),
                oid: None,
            };
            changes.push(gone);
        }
    }
    let pairs = syncgit::find_renames(repo, &changes)?;
    let mut out = ready;
    for (old, new) in pairs {
        let deleted = out.iter().position(|r| r.op == Op::Delete && r.rel == old);
        let added = out
            .iter()
            .position(|r| r.op == Op::Put && r.base.is_none() && r.rel == new);
        let (Some(di), Some(ai)) = (deleted, added) else {
            continue;
        };
        let base = out.get(di).and_then(|r| r.base.clone());
        if let Some(target) = out.get_mut(ai) {
            target.op = Op::Rename;
            target.orig = Some(old.clone());
            target.base = base;
        }
        out.remove(di);
    }
    Ok(out)
}

// ---- entries and objects (M4 §3.5, §5.6) -----------------------------------------------------

/// A base is uploaded unless it is over 8 MiB, or HEAD is pushed and it is over 256 KiB (the
/// other side can fetch it). A live export ignores the push rule.
pub(crate) fn keep_base(size: u64, pushed: bool, live: bool) -> bool {
    if size > MAX_FILE {
        return false;
    }
    live || !pushed || size <= PUSHED_BASE_CAP
}

/// How file entries are cut and which bases they carry.
#[derive(Clone, Copy)]
struct EntryOpts {
    chunk: u64,
    pushed: bool,
    live: bool,
}

/// The ids of a blob, adding it to `blobs` once.
fn add_blob(key: &SyncKey, blobs: &mut Vec<Blob>, o: &str, size: u64, chunk: u64) -> Vec<String> {
    if let Some(found) = blobs.iter().find(|b| b.plan.o == o) {
        return found.plan.ids.clone();
    }
    let plan = syncfmt::plan_blob(key, o, size, chunk);
    let ids = plan.ids.clone();
    let src = Src::Git(o.to_string());
    blobs.push(Blob { plan, src });
    ids
}

/// The `FileEntry` of every ready file (M4 §3.5); their blobs (and bases) go to `blobs`.
fn file_entries(
    key: &SyncKey,
    ready: &[Ready],
    opts: EntryOpts,
    blobs: &mut Vec<Blob>,
) -> Vec<FileEntry> {
    let chunk = opts.chunk;
    let mut out = Vec::with_capacity(ready.len());
    for r in ready {
        let mut e = FileEntry {
            path: r.rel.clone(),
            op: r.op.as_str().to_string(),
            orig: r.orig.clone(),
            mode: None,
            oid: None,
            size: None,
            chunk: None,
            objs: None,
            base: None,
            prev: None,
        };
        if let Some(oid) = &r.oid {
            let ids = add_blob(key, blobs, oid, r.size, chunk);
            e.mode = Some(r.mode.clone());
            e.oid = Some(oid.clone());
            e.size = Some(r.size);
            e.chunk = Some(chunk);
            e.objs = Some(ids);
        }
        if let Some((b, size)) = &r.base {
            let keep = keep_base(*size, opts.pushed, opts.live);
            let objs = keep.then(|| add_blob(key, blobs, b, *size, chunk));
            if objs.is_some() {
                // A delete's uploaded base is cut at this chunk size too.
                e.chunk = Some(chunk);
            }
            e.base = Some(BaseRef {
                oid: b.clone(),
                size: *size,
                objs,
            });
        }
        out.push(e);
    }
    out
}

/// The record body shared by every record of an upload (M4 §3.5), without kind-specific parts.
fn body_base(core: &Core, repo: &RepoRef, kind: &str) -> Result<Body, SvcError> {
    let machine = core.machine_id()?;
    let mut name = core.engine_host();
    if name.is_empty() {
        name = machine.clone();
    }
    let stream = StreamInfo {
        machine,
        name,
        wt: repo.wt.clone(),
        branch: repo.branch_label(),
        head: repo.head.clone(),
        upstream: repo.upstream.clone(),
        upstream_oid: repo.upstream_oid.clone(),
        pushed: repo.pushed(),
    };
    Ok(Body {
        v: 1,
        kind: kind.to_string(),
        at: now_ms(),
        stream,
        repo: RepoInfo {
            hash: repo.hash.clone(),
        },
        ..Body::default()
    })
}

fn internal(e: impl std::fmt::Display) -> SvcError {
    SvcError::new("E_IO", format!("sync: {e}"))
}

// ---- commits (M4 §5.7) -----------------------------------------------------------------------

/// The base of "Upload with commits": the upstream, else as the mirror's worktree catalogue
/// has it ([`syncgit::commits_base`]: a new branch without an upstream has one too).
fn commits_base(repo: &RepoRef) -> Result<Option<String>, SvcError> {
    if let Some(up) = &repo.upstream_oid {
        return Ok(Some(up.clone()));
    }
    if repo.head.is_none() {
        return Ok(None);
    }
    syncgit::commits_base(&repo.top)
}

/// `SyncRepo.commits`: whether "Upload with commits" is possible, and how many commits.
pub(crate) fn commits_info(repo: &RepoRef) -> Value {
    match commits_count(repo) {
        Ok((_, count)) => json!({"ok": true, "count": count}),
        Err(e) => json!({"ok": false, "count": 0, "reason": e.message}),
    }
}

/// The base and the number of commits to upload (E_BADPARAM with the reason when none).
fn commits_count(repo: &RepoRef) -> Result<(String, u64), SvcError> {
    if repo.branch.is_none() {
        let msg = "Upload with commits needs a branch";
        return Err(SvcError::new("E_BADPARAM", msg));
    }
    let none = || SvcError::new("E_BADPARAM", "there are no commits to upload");
    if repo.head.is_none() {
        return Err(none());
    }
    let Some(base) = commits_base(repo)? else {
        let msg = "Upload with commits needs an upstream branch";
        return Err(SvcError::new("E_BADPARAM", msg));
    };
    let count = match (&repo.upstream_oid, repo.ahead) {
        (Some(_), Some(ahead)) => u64::try_from(ahead).unwrap_or(0),
        _ => syncgit::rev_count(&repo.top, &format!("{base}..HEAD"))?,
    };
    if count == 0 {
        return Err(none());
    }
    Ok((base, count))
}

/// The bundle of the commits ahead of the base, with their subjects.
pub(crate) fn make_bundle(repo: &RepoRef) -> Result<Bundle, SvcError> {
    let (base, count) = commits_count(repo)?;
    let branch = repo.branch.clone().unwrap_or_default();
    let tip = repo.head.clone().unwrap_or_default();
    let bytes = syncgit::bundle_create(repo, &branch, &base)?;
    let range = format!("{base}..HEAD");
    let max = SUBJECTS.to_string();
    let mut args = vec!["log", "--no-show-signature", "--format=%s", "-n"];
    args.extend([max.as_str(), range.as_str()]);
    let out = syncgit::sgit_ok(&repo.top, "log", &args, None, syncgit::LONG)?;
    let listed = String::from_utf8_lossy(&out).into_owned();
    let subjects = listed.lines().map(subject).collect();
    Ok(Bundle {
        bytes,
        base,
        tip,
        branch,
        count,
        subjects,
    })
}

/// A commit subject as shown (trimmed, at most 200 characters).
fn subject(line: &str) -> String {
    line.trim().chars().take(SUBJECT_CHARS).collect()
}

/// The `commits` of a `bundle` record; the bundle goes to `blobs`.
fn bundle_commits(key: &SyncKey, b: Bundle, chunk: u64, blobs: &mut Vec<Blob>) -> Commits {
    let o = format!("bundle:{}", hex(&sha256(&b.bytes)));
    let size = b.bytes.len() as u64;
    let plan = syncfmt::plan_blob(key, &o, size, chunk);
    let ids = plan.ids.clone();
    blobs.push(Blob {
        plan,
        src: Src::Bytes(b.bytes),
    });
    Commits {
        id: o,
        size,
        chunk,
        objs: ids,
        base: b.base,
        tip: b.tip,
        git_ref: format!("refs/heads/{}", b.branch),
        count: u32::try_from(b.count).unwrap_or(u32::MAX),
        subjects: b.subjects,
    }
}

// ---- sending (M4 §5.8) -----------------------------------------------------------------------

/// `have` in batches, then the missing chunks sealed and `PUT` 3 at a time.
fn send_objects(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    blobs: &[Blob],
    limits: &Limits,
) -> Result<Sent, SvcError> {
    let mut all: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for b in blobs {
        for id in &b.plan.ids {
            if seen.insert(id.clone()) {
                all.push(id.clone());
            }
        }
    }
    let batch = usize::try_from(limits.have).unwrap_or(1024).max(1);
    let mut missing: HashSet<String> = HashSet::new();
    for ids in all.chunks(batch) {
        missing.extend(syncnet::have(core, ids)?);
    }
    let mut sent = put_ids(core, key, repo, blobs, &missing)?;
    sent.reused = (all.len() as u64).saturating_sub(sent.sent);
    Ok(sent)
}

/// Seals and uploads the chunks whose ids are in `ids`, loading git blobs ≤ 48 MiB at a time.
fn put_ids(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    blobs: &[Blob],
    ids: &HashSet<String>,
) -> Result<Sent, SvcError> {
    let mut sent = Sent::default();
    let needed: Vec<&Blob> = blobs
        .iter()
        .filter(|b| b.plan.ids.iter().any(|id| ids.contains(id)))
        .collect();
    let mut batch: Vec<&Blob> = Vec::new();
    let mut total = 0u64;
    for b in needed {
        if !batch.is_empty() && total + b.plan.size > LOAD_BATCH {
            put_batch(core, key, repo, &batch, ids, &mut sent)?;
            batch.clear();
            total = 0;
        }
        total += b.plan.size;
        batch.push(b);
    }
    if !batch.is_empty() {
        put_batch(core, key, repo, &batch, ids, &mut sent)?;
    }
    Ok(sent)
}

fn put_batch(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    batch: &[&Blob],
    ids: &HashSet<String>,
    sent: &mut Sent,
) -> Result<(), SvcError> {
    let oids: Vec<String> = batch
        .iter()
        .filter_map(|b| match &b.src {
            Src::Git(oid) => Some(oid.clone()),
            Src::Bytes(_) => None,
        })
        .collect();
    let loaded = syncgit::read_blobs(&repo.top, &oids)?;
    let mut jobs: Vec<(String, Vec<u8>)> = Vec::new();
    for b in batch {
        let bytes: &[u8] = match &b.src {
            Src::Git(oid) => loaded.get(oid).map_or(&[], Vec::as_slice),
            Src::Bytes(bytes) => bytes.as_slice(),
        };
        if bytes.len() as u64 != b.plan.size {
            let msg = format!("git returned {} bytes for {}", bytes.len(), b.plan.o);
            return Err(SvcError::new("E_GIT", msg));
        }
        for (i, id) in b.plan.ids.iter().enumerate() {
            if !ids.contains(id) {
                continue;
            }
            let i = u32::try_from(i).map_err(internal)?;
            let raw = chunk_of(bytes, b.plan.chunk, i);
            let sealed = syncfmt::seal_chunk(key, &b.plan, i, raw).map_err(internal)?;
            jobs.push((id.clone(), sealed));
        }
    }
    sent.bytes += run_puts(core, &jobs)?;
    sent.sent += jobs.len() as u64;
    Ok(())
}

/// Chunk `i` of a blob: `bytes[i*C .. min(len, (i+1)*C)]` (empty past the end).
pub(crate) fn chunk_of(bytes: &[u8], chunk: u64, i: u32) -> &[u8] {
    let start = u64::from(i).saturating_mul(chunk);
    let end = start.saturating_add(chunk);
    let len = bytes.len();
    let start = usize::try_from(start).unwrap_or(len).min(len);
    let end = usize::try_from(end).unwrap_or(len).min(len);
    bytes.get(start..end).unwrap_or_default()
}

/// `PUT`s the sealed chunks, three at a time (`put_obj` retries a busy relay); returns the bytes
/// sent. Stops at the first error.
fn run_puts(core: &Core, jobs: &[(String, Vec<u8>)]) -> Result<u64, SvcError> {
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<SvcError>> = Mutex::new(None);
    let work = || loop {
        if lock(&failed).is_some() {
            return;
        }
        let i = next.fetch_add(1, Ordering::SeqCst);
        let Some((id, bytes)) = jobs.get(i) else {
            return;
        };
        if let Err(e) = syncnet::put_obj(core, id, bytes) {
            let mut first = lock(&failed);
            if first.is_none() {
                *first = Some(e);
            }
            return;
        }
    };
    // The helpers upload in the caller's pace class (and its preempt flag).
    let cx = crate::syncpace::current();
    std::thread::scope(|s| {
        for _ in 1..PUT_WORKERS.min(jobs.len()) {
            let builder = std::thread::Builder::new().name("tp-sync-put".to_string());
            let cx = cx.clone();
            let paced = move || crate::syncpace::with_ctx(cx, work);
            if builder.spawn_scoped(s, paced).is_err() {
                break;
            }
        }
        work();
    });
    if let Some(e) = lock(&failed).take() {
        return Err(e);
    }
    Ok(jobs.iter().map(|(_, b)| b.len() as u64).sum())
}

/// What to post: an optional single record first (bundle or retract), then file entries packed
/// into records of `kind` on `base`.
struct PostPlan<'a> {
    first: Option<Body>,
    packed: Option<(Body, Vec<FileEntry>, &'a str)>,
}

/// Seals every record of the plan with dseqs from `first` on.
fn seal_plan(
    key: &SyncKey,
    dev: &str,
    tags: &[String],
    plan: &PostPlan<'_>,
    first: u64,
) -> Result<Vec<Sealed>, SvcError> {
    let mut out = Vec::new();
    let mut next = first;
    if let Some(body) = &plan.first {
        let sealed = syncfmt::seal_record(key, dev, next, tags, body);
        out.push(sealed.map_err(internal)?);
        next += 1;
    }
    if let Some((base, files, kind)) = &plan.packed {
        let packed = syncfmt::pack_records(key, dev, next, tags, base, files.clone(), kind);
        out.extend(packed.map_err(internal)?);
    }
    Ok(out)
}

/// Seals and posts the records under the post lock (RV1): dseqs reserved (and persisted) first;
/// `E_MISSING` uploads the missing objects and retries once; `E_STALE` before anything was
/// posted raises the floor, renumbers and retries once. Returns `(dseq, seq)` per record.
fn post_records(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    plan: &PostPlan<'_>,
    blobs: &[Blob],
    limits: &Limits,
) -> Result<Vec<(u64, u64)>, SvcError> {
    let _post = syncstore::post_lock(core);
    let dev = syncnet::net_state(core).dev;
    if dev.is_empty() {
        let msg = "your server cannot be reached: this computer has no Upload/Get identity yet";
        return Err(SvcError::new("E_SYNC_OFFLINE", msg));
    }
    // The number of records does not depend on the dseqs (they are only in the AAD).
    let count = seal_plan(key, &dev, &repo.tags, plan, 1)?.len();
    let mut sealed = renumber(core, key, &dev, repo, plan, count)?;
    let max_records = usize::try_from(limits.records).unwrap_or(64).max(1);
    let mut seqs: Vec<u64> = Vec::new();
    let mut posted = 0usize;
    let mut stale_retry = true;
    let mut missing_retry = true;
    while posted < sealed.len() {
        let end = group_end(&sealed, posted, max_records);
        let Some(group) = sealed.get(posted..end) else {
            break;
        };
        match syncnet::post_log(core, group) {
            Ok(got) => {
                seqs.extend(got);
                posted = end;
            }
            Err(e) if missing_retry && e.code == "E_MISSING" => {
                missing_retry = false;
                let ids: HashSet<String> = missing_ids(&e).into_iter().collect();
                put_ids(core, key, repo, blobs, &ids)?;
            }
            Err(e) if stale_retry && posted == 0 && e.code == "E_STALE" => {
                stale_retry = false;
                syncstore::set_dseq_floor(core, last_dseq(&e))?;
                sealed = renumber(core, key, &dev, repo, plan, count)?;
            }
            Err(e) => return Err(e),
        }
    }
    let dseqs = sealed.iter().map(|s| s.dseq);
    Ok(dseqs.zip(seqs).collect())
}

/// Reserves `count` dseqs and seals the plan with them.
fn renumber(
    core: &Core,
    key: &SyncKey,
    dev: &str,
    repo: &RepoRef,
    plan: &PostPlan<'_>,
    count: usize,
) -> Result<Vec<Sealed>, SvcError> {
    let first = syncstore::next_dseqs(core, count as u64)?;
    let sealed = seal_plan(key, dev, &repo.tags, plan, first)?;
    if sealed.len() != count {
        return Err(internal("the records changed while they were sealed"));
    }
    Ok(sealed)
}

/// The end of the next `POST /log` group: ≤ `max` records and ≤ 1 MiB (estimated).
fn group_end(sealed: &[Sealed], from: usize, max: usize) -> usize {
    let mut bytes = 0usize;
    let mut end = from;
    for s in sealed.iter().skip(from) {
        let size = s.body.len() + 70 * s.objs.len() + 40 * s.tags.len() + 64;
        if end > from && (end - from >= max || bytes + size > REQUEST_BYTES) {
            break;
        }
        bytes += size;
        end += 1;
    }
    end
}

/// `E_MISSING {missing}`: the object ids the relay does not have.
fn missing_ids(e: &SvcError) -> Vec<String> {
    let list = e.data.as_ref().and_then(|d| d.get("missing"));
    let Some(list) = list.and_then(Value::as_array) else {
        return Vec::new();
    };
    let ids = list.iter().filter_map(Value::as_str);
    ids.map(str::to_string).collect()
}

/// `E_STALE {lastDseq}`.
fn last_dseq(e: &SvcError) -> u64 {
    let last = e.data.as_ref().and_then(|d| d.get("lastDseq"));
    last.and_then(Value::as_u64).unwrap_or(0)
}

// ---- Upload (M4 §5) --------------------------------------------------------------------------

/// What the last set listed for a path (2.4, C5.2): its oid and size, and since when it is a
/// restore entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Listed {
    pub oid: Option<String>,
    pub size: Option<u64>,
    #[serde(default)]
    pub restore_since: Option<u64>,
}

/// What an upload sends: paths (top-relative) or everything, the commits, forced secrets.
pub(crate) struct UploadReq {
    pub only: Option<HashSet<String>>,
    /// The one path of a per-file upload (an 8 MiB file is then an error, not a skip).
    pub single: Option<String>,
    pub all: bool,
    pub commits: bool,
    pub force: HashSet<String>,
    /// rel → the oid last received from the peer for it (`FileEntry.prev`; 2.4, C5.2).
    pub prev: HashMap<String, String>,
    /// What the last set listed; `None` for a manual Upload.
    pub listed: Option<BTreeMap<String, Listed>>,
    /// Uploaded content goes into the object store too (pair links).
    pub store_blobs: bool,
}

// ---- 2.4: restore entries, `prev`, `got`, `listed` (C5.1c, C5.2, C5.4) ----------------------

/// What a listed path is here now, for its restore entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Here {
    /// Clean against HEAD: HEAD's blob, mode and size.
    Head(String, String, u64),
    /// Neither in the work tree nor in HEAD (an untracked file that was deleted).
    Gone,
    /// Anything else: changed, left out (ignored, too large, LFS), not a regular file.
    Other,
}

/// A restore entry: HEAD's version (`None`: a delete) over what the last set listed (`None`: it
/// listed a delete), and since when the path has one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Restore {
    rel: String,
    head: Option<(String, String, u64)>,
    base: Option<(String, u64)>,
    since: u64,
}

/// The restore entries of a set (C5.4): each listed path the set does not carry that is clean
/// against HEAD (a put of HEAD's version, unless that is what was listed) or gone from the work
/// tree (a delete). Never one for a path that is still there but left out, nor for a secret
/// name; repeated for 7 days; the newest [`RESTORE_MAX`], at most `room`.
fn plan_restores(
    listed: &BTreeMap<String, Listed>,
    here: &HashMap<String, Here>,
    now: u64,
    room: usize,
) -> Vec<Restore> {
    let mut out: Vec<Restore> = Vec::new();
    for (rel, l) in listed {
        let since = l.restore_since;
        let old = since.is_some_and(|t| now.saturating_sub(t) > RESTORE_KEEP_MS);
        if old || is_secret(rel) {
            continue;
        }
        let base = l.oid.clone().map(|o| (o, l.size.unwrap_or(0)));
        let head = match here.get(rel) {
            Some(Here::Head(oid, mode, size)) => {
                if l.oid.as_ref() == Some(oid) || *size > MAX_FILE {
                    continue;
                }
                Some((oid.clone(), mode.clone(), *size))
            }
            Some(Here::Gone) if base.is_some() => None,
            _ => continue,
        };
        out.push(Restore {
            rel: rel.clone(),
            head,
            base,
            since: since.unwrap_or(now),
        });
    }
    // The oldest are dropped.
    out.sort_by(|a, b| b.since.cmp(&a.since).then_with(|| a.rel.cmp(&b.rel)));
    out.truncate(RESTORE_MAX.min(room));
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    out
}

/// What the listed paths outside this upload are here now: HEAD's entry, the work tree's oid
/// (hashed, not stored) and the LFS attribute.
fn here_now(repo: &RepoRef, rels: &[String]) -> Result<HashMap<String, Here>, SvcError> {
    let mut out = HashMap::new();
    if rels.is_empty() {
        return Ok(out);
    }
    let heads = head_items(repo, rels)?;
    let work = syncgit::local_oids(repo, rels)?;
    let lfs = syncgit::lfs_paths(&repo.top, rels)?;
    for rel in rels {
        let gone = std::fs::symlink_metadata(repo.abs(rel)).is_err();
        let now = work.get(rel).and_then(Option::as_deref);
        let here = match heads.get(rel) {
            Some(t) => {
                let regular = matches!(t.mode.as_str(), "100644" | "100755");
                if regular && now == Some(t.oid.as_str()) && !lfs.contains(rel) {
                    Here::Head(t.oid.clone(), t.mode.clone(), t.size.unwrap_or(0))
                } else {
                    Here::Other
                }
            }
            None if gone => Here::Gone,
            None => Here::Other,
        };
        out.insert(rel.clone(), here);
    }
    Ok(out)
}

/// HEAD's blobs at these paths (`ls-tree -l`; none without HEAD).
fn head_items(repo: &RepoRef, rels: &[String]) -> Result<HashMap<String, TreeItem>, SvcError> {
    let mut out = HashMap::new();
    let Some(head) = repo.head.as_deref() else {
        return Ok(out);
    };
    for chunk in rels.chunks(100) {
        let mut args = vec!["--literal-pathspecs", "ls-tree", "-l", "-z"];
        args.extend(["--full-name", head, "--"]);
        args.extend(chunk.iter().map(String::as_str));
        let raw = syncgit::sgit_ok(&repo.top, "ls-tree", &args, None, syncgit::LONG)?;
        for item in syncgit::parse_ls_tree(&raw) {
            if item.kind == "blob" {
                out.insert(item.path.clone(), item);
            }
        }
    }
    Ok(out)
}

/// The restore entries of a set upload for what the last set listed (its scope only).
fn restores_of(
    repo: &RepoRef,
    ready: &[Ready],
    listed: &BTreeMap<String, Listed>,
) -> Result<Vec<Restore>, SvcError> {
    let mut carried: HashSet<&str> = HashSet::new();
    for r in ready {
        carried.insert(r.rel.as_str());
        if let Some(o) = &r.orig {
            carried.insert(o.as_str());
        }
    }
    let rels: Vec<String> = listed
        .keys()
        .filter(|p| repo.inside(p) && !carried.contains(p.as_str()))
        .cloned()
        .collect();
    let here = here_now(repo, &rels)?;
    let room = MAX_FILES.saturating_sub(ready.len());
    Ok(plan_restores(listed, &here, now_ms(), room))
}

/// The file entries of restore entries: HEAD's version is uploaded (a put) or the path deleted,
/// over the listed base, whose objects are not uploaded again (`size` is there for 2.3 readers).
fn restore_entries(
    key: &SyncKey,
    restores: &[Restore],
    chunk: u64,
    blobs: &mut Vec<Blob>,
) -> Vec<FileEntry> {
    let mut out = Vec::with_capacity(restores.len());
    for r in restores {
        let base = r.base.as_ref();
        let base = base.map(|(oid, size)| BaseRef {
            oid: oid.clone(),
            size: *size,
            objs: None,
        });
        let mut e = FileEntry {
            path: r.rel.clone(),
            op: "delete".to_string(),
            orig: None,
            mode: None,
            oid: None,
            size: None,
            chunk: None,
            objs: None,
            base,
            prev: None,
        };
        if let Some((oid, mode, size)) = &r.head {
            e.op = "put".to_string();
            e.mode = Some(mode.clone());
            e.oid = Some(oid.clone());
            e.size = Some(*size);
            e.chunk = Some(chunk);
            e.objs = Some(add_blob(key, blobs, oid, *size, chunk));
        }
        out.push(e);
    }
    out
}

/// The `listed` answer: what this upload lists, a restore entry with its base and since when. A
/// set replaces the paths of its scope; a put adds to the map. A rename's original is listed as
/// deleted.
fn next_listed(
    old: &BTreeMap<String, Listed>,
    sub: &str,
    files: &[FileEntry],
    restores: &[Restore],
    all: bool,
) -> BTreeMap<String, Listed> {
    let mut out = old.clone();
    if all {
        out.retain(|p, _| !syncgit::in_sub(sub, p));
    }
    for f in files {
        if let Some(o) = &f.orig {
            out.insert(o.clone(), Listed::default());
        }
        let l = Listed {
            oid: f.oid.clone(),
            size: f.size,
            restore_since: None,
        };
        out.insert(f.path.clone(), l);
    }
    for r in restores {
        let (oid, size) = match &r.base {
            Some((o, s)) => (Some(o.clone()), Some(*s)),
            None => (None, None),
        };
        let l = Listed {
            oid,
            size,
            restore_since: Some(r.since),
        };
        out.insert(r.rel.clone(), l);
    }
    out
}

/// `FileEntry.prev` (C5.1): what this computer last got for the path (a rename: for its
/// original, which the receiver compares).
fn set_prev(files: &mut [FileEntry], prev: &HashMap<String, String>) {
    for f in files {
        let at = match (f.op.as_str(), &f.orig) {
            ("rename", Some(o)) => o.as_str(),
            _ => f.path.as_str(),
        };
        f.prev = prev.get(at).cloned();
    }
}

/// A record's `got` (C5.1c): `prev` at these paths.
fn got_at<'a>(
    prev: &HashMap<String, String>,
    paths: impl Iterator<Item = &'a str>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for p in paths {
        if let Some(oid) = prev.get(p) {
            out.insert(p.to_string(), oid.clone());
        }
    }
    out
}

/// The paths that differ between the bundle's base and its tip.
fn bundle_paths(repo: &RepoRef, b: &Bundle) -> Result<Vec<String>, SvcError> {
    let mut args = vec!["diff-tree", "-r", "-z", "--name-only"];
    args.extend(["--no-renames", b.base.as_str(), b.tip.as_str()]);
    let raw = syncgit::sgit_ok(&repo.top, "diff-tree", &args, None, syncgit::LONG)?;
    let names = raw.split(|c| *c == 0).filter(|n| !n.is_empty());
    let names = names.map(|n| String::from_utf8_lossy(n).into_owned());
    Ok(names.collect())
}

/// The first [`SECRET_SHOWN`] paths held back by the secret glob (C5.2).
fn secret_paths(skipped: &[(String, &'static str)]) -> Vec<String> {
    let mut out: Vec<String> = skipped
        .iter()
        .filter(|(_, r)| *r == "secret")
        .map(|(p, _)| p.clone())
        .collect();
    out.sort();
    out.truncate(SECRET_SHOWN);
    out
}

/// Adds `secret` and, when the upload was given what the last set listed, `listed` (C5.2).
fn with_lists(
    mut out: Value,
    secret: &[String],
    listed: Option<&BTreeMap<String, Listed>>,
) -> Value {
    set_field(&mut out, "secret", json!(secret));
    if let Some(l) = listed {
        set_field(&mut out, "listed", json!(l));
    }
    out
}

/// A repository whose lock is held, its status, the relay limits and the key.
pub(crate) struct UploadCtx<'a> {
    pub key: &'a SyncKey,
    pub repo: &'a RepoRef,
    pub entries: &'a [Entry],
    pub limits: &'a Limits,
}

/// Runs an upload. Returns the `sync.upload` result with top-relative paths (the handler makes
/// them absolute).
pub(crate) fn upload(core: &Core, cx: &UploadCtx<'_>, req: &UploadReq) -> Result<Value, SvcError> {
    let (key, repo, limits) = (cx.key, cx.repo, cx.limits);
    let cands = candidates(repo, cx.entries, req.only.as_ref(), &req.force)?;
    let bundle = if req.commits {
        Some(make_bundle(repo)?)
    } else {
        None
    };
    let (prepared, mut loose) = prepare_with(repo, cands, req.store_blobs)?;
    if let Some(one) = &req.single {
        too_big_single(repo, one, &prepared)?;
    }
    let mut skipped: Vec<(String, &'static str)> = prepared.skipped.clone();
    if let Some(only) = &req.only {
        let mut known: HashSet<&str> = skipped.iter().map(|(p, _)| p.as_str()).collect();
        for r in &prepared.ready {
            known.insert(r.rel.as_str());
            if let Some(o) = &r.orig {
                known.insert(o.as_str());
            }
        }
        let mut unchanged: Vec<String> = only
            .iter()
            .filter(|p| !known.contains(p.as_str()))
            .cloned()
            .collect();
        unchanged.sort();
        skipped.extend(unchanged.into_iter().map(|p| (p, "unchanged")));
    }
    let secret = secret_paths(&skipped);
    if prepared.ready.is_empty() && !req.all {
        let result = upload_result(&[], &skipped, &Sent::default(), 0, None);
        return Ok(with_lists(result, &secret, req.listed.as_ref()));
    }
    let restores = match &req.listed {
        Some(listed) if req.all => restores_of(repo, &prepared.ready, listed)?,
        _ => Vec::new(),
    };
    let chunk = limits.obj.saturating_sub(1024).max(1);
    let mut blobs: Vec<Blob> = Vec::new();
    let opts = EntryOpts {
        chunk,
        pushed: repo.pushed(),
        live: false,
    };
    let mut files = file_entries(key, &prepared.ready, opts, &mut blobs);
    let listed = req.listed.as_ref();
    let listed = listed.map(|old| next_listed(old, &repo.sub, &files, &restores, req.all));
    files.extend(restore_entries(key, &restores, chunk, &mut blobs));
    set_prev(&mut files, &req.prev);
    let changed = match &bundle {
        Some(b) => bundle_paths(repo, b)?,
        None => Vec::new(),
    };
    let commits = bundle.map(|b| bundle_commits(key, b, chunk, &mut blobs));
    // Content git does not keep (no `store_blobs`) is sent from memory.
    for b in &mut blobs {
        if let Some(bytes) = loose.remove(&b.plan.o) {
            b.src = Src::Bytes(bytes);
        }
    }
    let sent = send_objects(core, key, repo, &blobs, limits)?;
    let kind = if req.all { "set" } else { "put" };
    let mut base = body_base(core, repo, kind)?;
    base.got = got_at(&req.prev, files.iter().map(|f| f.path.as_str()));
    if req.all {
        base.set = Some(SetInfo {
            id: String::new(),
            part: 0,
            parts: 1,
            scope: repo.sub.clone(),
        });
    }
    let info_of = |c: &Commits| (u64::from(c.count), c.tip.clone());
    let commit_info = commits.as_ref().map(info_of);
    let first = match commits {
        Some(c) => {
            let mut b = body_base(core, repo, "bundle")?;
            b.commits = Some(c);
            // What the commits were built on (C5.1c): every path they change.
            b.got = got_at(&req.prev, changed.iter().map(String::as_str));
            Some(syncfmt::fit_got(key, b).map_err(internal)?)
        }
        None => None,
    };
    let plan = PostPlan {
        first,
        packed: Some((base, files, kind)),
    };
    let posted = post_records(core, key, repo, &plan, &blobs, limits)?;
    let (dseq, seq) = posted.last().copied().unwrap_or((0, 0));
    mark_uploads(core, repo, &prepared.ready, req.all, dseq, seq);
    let records = posted.len();
    let result = upload_result(&prepared.ready, &skipped, &sent, records, commit_info);
    let result = with_lists(result, &secret, listed.as_ref());
    let name = repo.top.file_name().map(|n| n.to_string_lossy());
    let name = name.unwrap_or_default();
    let (files, bytes, objs) = (prepared.ready.len(), sent.bytes, sent.sent);
    let msg = format!("sync: uploaded {files} files ({bytes} bytes, {objs} new objects)");
    core.log(&format!("{msg} for {name}"));
    if !restores.is_empty() {
        let n = restores.len();
        core.log(&format!("sync: {n} restore entries for {name}"));
    }
    Ok(result)
}

/// A per-file upload of a file over 8 MiB is an error.
fn too_big_single(repo: &RepoRef, one: &str, prepared: &Prepared) -> Result<(), SvcError> {
    let skipped = &prepared.skipped;
    let large = skipped.iter().any(|(p, r)| p == one && *r == "large");
    if !large {
        return Ok(());
    }
    let size = disk_size(repo, one);
    let mb = size.div_ceil(1024 * 1024);
    let msg = format!("{one} is too large to upload ({mb} MB; limit 8 MB)");
    Err(SvcError::new("E_TOOBIG", msg))
}

/// `uploads.json`: a whole-repository set replaces the worktree's marks; a set from a
/// sub-folder replaces only the marks under it (RV17).
fn mark_uploads(core: &Core, repo: &RepoRef, ready: &[Ready], all: bool, dseq: u64, seq: u64) {
    let mut files: Vec<(String, Option<String>, String)> = Vec::new();
    for r in ready {
        let op = r.op.as_str().to_string();
        files.push((r.rel.clone(), r.oid.clone(), op));
    }
    let kind = match (all, repo.sub.is_empty()) {
        (false, _) => "put".to_string(),
        (true, true) => "set".to_string(),
        (true, false) => format!("set:{}", repo.sub),
    };
    syncstore::record_upload(core, &repo.wt, &kind, &files, dseq, seq);
}

fn upload_result(
    ready: &[Ready],
    skipped: &[(String, &'static str)],
    sent: &Sent,
    records: usize,
    commits: Option<(u64, String)>,
) -> Value {
    let uploaded: Vec<Value> = ready
        .iter()
        .map(|r| json!({"path": r.rel, "op": r.op.as_str()}))
        .collect();
    let skipped: Vec<Value> = skipped
        .iter()
        .map(|(p, r)| json!({"path": p, "reason": r}))
        .collect();
    let mut out = json!({
        "uploaded": uploaded, "skipped": skipped,
        "objects": {"sent": sent.sent, "reused": sent.reused}, "bytes": sent.bytes,
        "records": records,
    });
    if let Some((count, tip)) = commits {
        set_field(&mut out, "commits", json!({"count": count, "tip": tip}));
    }
    out
}

// ---- Remove Upload (M4 §5.10) ----------------------------------------------------------------

/// One `retract` record for the paths this worktree uploaded: `(retracted, skipped)`.
pub(crate) fn retract(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    rels: &[String],
    limits: &Limits,
) -> Result<(Vec<String>, Vec<String>), SvcError> {
    let marks = syncstore::uploads_for(core, &repo.wt);
    let (mine, others): (Vec<String>, Vec<String>) =
        rels.iter().cloned().partition(|p| marks.contains_key(p));
    if mine.is_empty() {
        return Ok((mine, others));
    }
    let mut body = body_base(core, repo, "retract")?;
    body.paths = mine.clone();
    let plan = PostPlan {
        first: Some(body),
        packed: None,
    };
    let posted = post_records(core, key, repo, &plan, &[], limits)?;
    let (dseq, seq) = posted.last().copied().unwrap_or((0, 0));
    let files: Vec<(String, Option<String>, String)> = mine
        .iter()
        .map(|p| (p.clone(), None, "retract".to_string()))
        .collect();
    syncstore::record_upload(core, &repo.wt, "retract", &files, dseq, seq);
    Ok((mine, others))
}

// ---- unsaved buffers (auto-sync) -------------------------------------------------------------

/// One unsaved editor buffer of a linked repository: its top-relative path, its content and that
/// content's oid, the version it was edited from (oid, size) and the editor's origin.
pub(crate) struct BufferUp {
    pub rel: String,
    pub bytes: Vec<u8>,
    pub oid: String,
    pub base: Option<(String, u64)>,
    pub origin: String,
}

/// Uploads one `buffers` record with the repository's unsaved buffers (an empty list clears the
/// peer's). Returns how many buffers it carries (the newest first when they do not all fit).
pub(crate) fn upload_buffers(
    core: &Core,
    key: &SyncKey,
    repo: &RepoRef,
    limits: &Limits,
    list: Vec<BufferUp>,
) -> Result<usize, SvcError> {
    let chunk = limits.obj.saturating_sub(1024).max(1);
    let mut blobs: Vec<Blob> = Vec::new();
    let mut body = body_base(core, repo, "buffers")?;
    for b in list {
        let size = b.bytes.len() as u64;
        let plan = syncfmt::plan_blob(key, &b.oid, size, chunk);
        let base = b.base.map(|(oid, size)| BaseRef {
            oid,
            size,
            objs: None,
        });
        body.files.push(FileEntry {
            path: b.rel.clone(),
            op: "put".to_string(),
            orig: None,
            mode: Some("100644".to_string()),
            oid: Some(b.oid.clone()),
            size: Some(size),
            chunk: Some(chunk),
            objs: Some(plan.ids.clone()),
            base,
            prev: None,
        });
        if syncfmt::valid_origin(&b.origin) {
            body.origins.insert(b.rel, b.origin);
        }
        if !blobs.iter().any(|x| x.plan.o == b.oid) {
            let src = Src::Bytes(b.bytes);
            blobs.push(Blob { plan, src });
        }
    }
    let dev = syncnet::net_state(core).dev;
    let fitted = syncfmt::fit_buffers(key, &dev, &repo.tags, body);
    let body = fitted.map_err(internal)?;
    let oids = body.files.iter().filter_map(|f| f.oid.as_deref());
    let kept: HashSet<&str> = oids.collect();
    blobs.retain(|b| kept.contains(b.plan.o.as_str()));
    send_objects(core, key, repo, &blobs, limits)?;
    let count = body.files.len();
    let plan = PostPlan {
        first: Some(body),
        packed: None,
    };
    post_records(core, key, repo, &plan, &blobs, limits)?;
    Ok(count)
}

// ---- live export pack (M4 §7.4 step 3) -------------------------------------------------------

/// The Upload-all candidate set of one repository with base contents (≤ 8 MiB) and, when HEAD
/// is ahead and a base is found, the bundle. Records: the `bundle` body (if any), then one `set`
/// body (scope "") with every file entry, for `syncfmt::pack_records` to cut into parts. Holds
/// the repository's lock while it reads (D23). `branch`: the bundle is added only when it names
/// this repository's branch (or is absent).
pub(crate) fn export_pack(
    core: &Arc<Core>,
    repo: &RepoRef,
    branch: Option<&str>,
) -> Result<Pack, SvcError> {
    let key = syncstore::key(core)?;
    let _lock = crate::sync::lock_repo(&repo.repo_key, "export", &repo.top)?;
    syncgit::clean_tmp(&repo.common);
    let found = syncgit::scan(&repo.top, &repo.sub)?;
    let cands = candidates(repo, &found.entries, None, &HashSet::new())?;
    let prepared = prepare(repo, cands)?;
    let mut blobs: Vec<Blob> = Vec::new();
    let opts = EntryOpts {
        chunk: syncfmt::LIVE_CHUNK,
        pushed: false,
        live: true,
    };
    let files = file_entries(&key, &prepared.ready, opts, &mut blobs);
    let same_branch = branch.is_none_or(|b| repo.branch.as_deref() == Some(b));
    let bundle = if same_branch {
        match make_bundle(repo) {
            Ok(b) => Some(b),
            Err(e) if e.code == "E_BADPARAM" => None,
            Err(e) => return Err(e),
        }
    } else {
        None
    };
    let chunk = syncfmt::LIVE_CHUNK;
    let commits = bundle.map(|b| bundle_commits(&key, b, chunk, &mut blobs));
    let total: u64 = blobs.iter().map(|b| b.plan.size).sum();
    if total > EXPORT_CAP {
        let mb = total.div_ceil(1024 * 1024);
        let msg = format!("too much to send directly ({mb} MB): use Upload");
        return Err(SvcError::new("E_TOOBIG", msg));
    }
    let mut records: Vec<Body> = Vec::new();
    if let Some(c) = commits {
        let mut b = body_base(core, repo, "bundle")?;
        b.commits = Some(c);
        records.push(b);
    }
    let mut set = body_base(core, repo, "set")?;
    set.files = files;
    set.set = Some(SetInfo {
        id: hex(&random_bytes::<8>().map_err(internal)?),
        part: 0,
        parts: 1,
        scope: String::new(),
    });
    records.push(set);
    let oids: Vec<String> = blobs
        .iter()
        .filter_map(|b| match &b.src {
            Src::Git(oid) => Some(oid.clone()),
            Src::Bytes(_) => None,
        })
        .collect();
    let mut loaded = syncgit::read_blobs(&repo.top, &oids)?;
    let mut out = Vec::with_capacity(blobs.len());
    for b in blobs {
        let bytes = match b.src {
            Src::Git(oid) => loaded.remove(&oid).unwrap_or_default(),
            Src::Bytes(bytes) => bytes,
        };
        out.push(PackBlob { o: b.plan.o, bytes });
    }
    Ok(Pack {
        tags: repo.tags.clone(),
        records,
        blobs: out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syncgit::{test_ref, test_repo, tgit, twrite};
    use std::time::Duration;

    fn has(list: &[(String, &'static str)], path: &str, reason: &str) -> bool {
        list.iter().any(|(p, r)| p == path && *r == reason)
    }

    fn reasons(c: &Candidates) -> Vec<(String, &'static str)> {
        let mut out = c.skipped.clone();
        out.sort();
        out
    }

    fn ops(list: &[Cand]) -> Vec<(String, &'static str)> {
        let mut out: Vec<(String, &'static str)> = Vec::new();
        for c in list {
            out.push((c.rel.clone(), c.op.as_str()));
        }
        out.sort();
        out
    }

    fn cands(dir: &std::path::Path, force: &[&str]) -> Candidates {
        let repo = test_ref(dir);
        let found = syncgit::scan(&repo.top, &repo.sub).unwrap();
        let force: HashSet<String> = force.iter().map(|s| s.to_string()).collect();
        candidates(&repo, &found.entries, None, &force).unwrap()
    }

    fn prepared(dir: &std::path::Path) -> Prepared {
        let repo = test_ref(dir);
        let found = syncgit::scan(&repo.top, &repo.sub).unwrap();
        let c = candidates(&repo, &found.entries, None, &HashSet::new()).unwrap();
        prepare(&repo, c).unwrap()
    }

    fn git_code(dir: &std::path::Path, args: &[&str]) -> i32 {
        crate::git::git_op(dir, args).unwrap().code
    }

    #[test]
    fn names_secrets_and_bases() {
        for s in ["a\nb", "x\r", "\"q", "a\u{FFFD}"] {
            assert!(bad_name(s), "{s:?}");
        }
        assert!(!bad_name("normal name.txt"));
        for s in [
            ".env",
            ".env.local",
            "a/b/.ENV.prod",
            "server.pem",
            "x/a.KEY",
            "id_rsa",
        ] {
            assert!(is_secret(s), "{s}");
        }
        for s in [
            "env.txt",
            "key.txt",
            "a.pem.txt",
            "my_id_rsa",
            "src/.envrc.d/x",
        ] {
            assert!(!is_secret(s), "{s}");
        }
        assert!(keep_base(300 * 1024, false, false));
        assert!(!keep_base(300 * 1024, true, false));
        assert!(keep_base(100 * 1024, true, false));
        assert!(keep_base(300 * 1024, true, true));
        assert!(!keep_base(MAX_FILE + 1, false, true));
        assert_eq!(chunk_of(b"abcdefg", 3, 0), b"abc");
        assert_eq!(chunk_of(b"abcdefg", 3, 2), b"g");
        assert_eq!(chunk_of(b"abcdefg", 3, 5), b"");
        assert_eq!(chunk_of(b"", 3, 0), b"");
        assert_eq!(nonzero(&"0".repeat(40)), None);
        assert_eq!(nonzero(&"a".repeat(40)), Some("a".repeat(40)));
    }

    #[test]
    fn candidates_and_skips() {
        let files = ["mod.txt", "del.txt", "staged.txt", "keep.txt"];
        let Some(dir) = test_repo("up-cands", &files) else {
            return;
        };
        twrite(&dir, "mod.txt", b"changed\n");
        std::fs::remove_file(dir.join("del.txt")).unwrap();
        twrite(&dir, "staged.txt", b"staged only\n");
        tgit(&dir, &["add", "staged.txt"]);
        twrite(&dir, "new.txt", b"untracked\n");
        twrite(&dir, "gone-again.txt", b"x\n");
        tgit(&dir, &["add", "gone-again.txt"]);
        std::fs::remove_file(dir.join("gone-again.txt")).unwrap();
        for s in [".env.local", "id_rsa", "server.pem", "a.KEY"] {
            twrite(&dir, s, b"secret\n");
        }
        // A nested repository: one `dir/` entry, skipped; the rest of the batch uploads (RV6).
        twrite(&dir, "nested/inner.txt", b"inner\n");
        tgit(&dir.join("nested"), &["init", "-q"]);
        // Too large (sparse, 8 MiB + 1).
        let big = std::fs::File::create(dir.join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        drop(big);
        // filter=lfs without git-lfs installed: skipped before any filter runs.
        let attrs = b"*.psd filter=lfs diff=lfs merge=lfs -text\n";
        twrite(&dir, ".gitattributes", attrs);
        twrite(&dir, "art.psd", b"not really a psd\n");
        let c = cands(&dir, &["id_rsa"]);
        let expected = vec![
            (".gitattributes".to_string(), "put"),
            ("del.txt".to_string(), "delete"),
            ("id_rsa".to_string(), "put"),
            ("mod.txt".to_string(), "put"),
            ("new.txt".to_string(), "put"),
            ("staged.txt".to_string(), "put"),
        ];
        assert_eq!(ops(&c.list), expected);
        let want = [
            (".env.local", "secret"),
            ("a.KEY", "secret"),
            ("art.psd", "lfs"),
            ("big.bin", "large"),
            ("gone-again.txt", "unchanged"),
            ("nested/", "submodule"),
            ("server.pem", "secret"),
        ];
        let want: Vec<(String, &'static str)> =
            want.iter().map(|(p, r)| (p.to_string(), *r)).collect();
        assert_eq!(reasons(&c), want);
        // Hashing: the rest uploads; a staged-only change is still a change of the working file.
        let p = prepared(&dir);
        let rels: Vec<&str> = p.ready.iter().map(|r| r.rel.as_str()).collect();
        assert!(rels.contains(&"staged.txt"), "{rels:?}");
        assert!(rels.contains(&"mod.txt"), "{rels:?}");
        let del = p.ready.iter().find(|r| r.rel == "del.txt").unwrap();
        assert_eq!(del.oid, None);
        let head_del = tgit(&dir, &["rev-parse", "HEAD:del.txt"]);
        let base = del.base.as_ref().map(|b| b.0.as_str());
        assert_eq!(base, Some(head_del.as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unmerged_and_submodule_entries_are_skipped() {
        let Some(dir) = test_repo("up-unmerged", &["a.txt"]) else {
            return;
        };
        tgit(&dir, &["checkout", "-q", "-b", "side"]);
        twrite(&dir, "a.txt", b"side\n");
        tgit(&dir, &["commit", "-q", "-am", "side"]);
        tgit(&dir, &["checkout", "-q", "main"]);
        twrite(&dir, "a.txt", b"main\n");
        tgit(&dir, &["commit", "-q", "-am", "main"]);
        assert_ne!(git_code(&dir, &["merge", "-q", "side"]), 0, "a conflict");
        // A submodule (gitlink) with a modified file inside.
        let dep = dir.join("lib").join("dep");
        twrite(&dir, "lib/dep/x.txt", b"x\n");
        tgit(&dep, &["init", "-q"]);
        tgit(&dep, &["add", "-A"]);
        tgit(&dep, &["commit", "-q", "-m", "dep"]);
        tgit(&dir, &["add", "lib/dep"]);
        twrite(&dir, "lib/dep/x.txt", b"changed\n");
        let c = cands(&dir, &[]);
        let skipped = reasons(&c);
        assert!(has(&skipped, "a.txt", "unmerged"), "{skipped:?}");
        assert!(has(&skipped, "lib/dep", "submodule"), "{skipped:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_only_names_links_and_modes() {
        use std::os::unix::fs::PermissionsExt;
        let Some(dir) = test_repo("up-unix", &["a.txt"]) else {
            return;
        };
        std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link")).unwrap();
        twrite(&dir, "new\nline.txt", b"x\n");
        twrite(&dir, "run.sh", b"#!/bin/sh\n");
        let exec = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(dir.join("run.sh"), exec).unwrap();
        let c = cands(&dir, &[]);
        let skipped = reasons(&c);
        assert!(has(&skipped, "link", "symlink"), "{skipped:?}");
        let is_new = |(p, r): &(String, &str)| p.starts_with("new") && *r == "name";
        assert!(skipped.iter().any(is_new), "{skipped:?}");
        let run = c.list.iter().find(|c| c.rel == "run.sh").unwrap();
        assert_eq!(run.mode, "100755");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quoted_names_and_lfs_pointers_are_not_uploaded() {
        let Some(dir) = test_repo("up-lfs", &["a.txt"]) else {
            return;
        };
        let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:abc\nsize 3\n";
        twrite(&dir, "model.bin", pointer);
        twrite(&dir, "ok.txt", b"fine\n");
        let c = cands(&dir, &[]);
        assert!(c.skipped.is_empty(), "{:?}", c.skipped);
        let p = prepared(&dir);
        assert!(p.skipped.contains(&("model.bin".to_string(), "lfs")));
        assert!(p.ready.iter().any(|r| r.rel == "ok.txt"));
        // A name starting with `"` (git quotes it in status; gitparse keeps it as is with -z).
        if std::fs::write(dir.join("\"quoted.txt"), b"x\n").is_ok() {
            let c = cands(&dir, &[]);
            let quoted = |(p, r): &(String, &str)| p.contains("quoted") && *r == "name";
            let found = c.skipped.iter().any(quoted);
            assert!(found, "{:?}", c.skipped);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalised_like_git_add_even_with_safecrlf() {
        let Some(dir) = test_repo("up-crlf", &["a.txt"]) else {
            return;
        };
        tgit(&dir, &["config", "core.autocrlf", "true"]);
        tgit(&dir, &["config", "core.safecrlf", "true"]);
        twrite(&dir, "a.txt", b"one\r\ntwo\r\n");
        twrite(&dir, "mixed.txt", b"one\r\ntwo\nthree\r\n");
        let p = prepared(&dir);
        let a = p.ready.iter().find(|r| r.rel == "a.txt").unwrap();
        let mixed = p.ready.iter().any(|r| r.rel == "mixed.txt");
        assert!(mixed, "mixed endings upload (RV8)");
        // The oid git add stores, in a separate index.
        let copy = dir.join(".git").join("tp-copy-index");
        let env = [("GIT_INDEX_FILE", copy.as_os_str())];
        let timeout = Duration::from_secs(20);
        let kill = crate::git::OnTimeout::Kill;
        let add = ["-c", "core.safecrlf=false", "add", "a.txt"];
        let out = crate::git::run_git_env(&dir, &add, None, timeout, kill, &env).unwrap();
        assert_eq!(out.code, 0, "{}", out.stderr);
        let ls = ["ls-files", "-s", "a.txt"];
        let staged = crate::git::run_git_env(&dir, &ls, None, timeout, kill, &env).unwrap();
        let listed = String::from_utf8_lossy(&staged.stdout).into_owned();
        let oid = listed.split(' ').nth(1).unwrap();
        assert_eq!(a.oid.as_deref(), Some(oid));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renames_are_paired() {
        let lines: String = (1..=20)
            .map(|i| format!("line {i} of the file\n"))
            .collect();
        let Some(dir) = test_repo("up-renames", &["other.txt"]) else {
            return;
        };
        twrite(&dir, "old.txt", lines.as_bytes());
        twrite(&dir, "exact.txt", b"exact content\nthat moves\n");
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "two"]);
        let old_blob = tgit(&dir, &["rev-parse", "HEAD:old.txt"]);
        std::fs::remove_file(dir.join("old.txt")).unwrap();
        let edited = lines.replace("line 7 ", "line seven ");
        twrite(&dir, "new.txt", edited.as_bytes());
        std::fs::rename(dir.join("exact.txt"), dir.join("moved.txt")).unwrap();
        let p = prepared(&dir);
        assert_eq!(p.ready.len(), 2, "{:?}", p.ready);
        let new = p.ready.iter().find(|r| r.rel == "new.txt").unwrap();
        assert_eq!(new.op, Op::Rename);
        assert_eq!(new.orig.as_deref(), Some("old.txt"));
        let base = new.base.as_ref().map(|b| b.0.as_str());
        assert_eq!(base, Some(old_blob.as_str()));
        let moved = p.ready.iter().find(|r| r.rel == "moved.txt").unwrap();
        assert_eq!(moved.op, Op::Rename);
        assert_eq!(moved.orig.as_deref(), Some("exact.txt"));
        // No delete: no rename step, a new file stays a put.
        twrite(&dir, "old.txt", lines.as_bytes());
        twrite(&dir, "exact.txt", b"exact content\nthat moves\n");
        let p = prepared(&dir);
        assert!(p.ready.iter().all(|r| r.op == Op::Put), "{:?}", p.ready);
        let tmp = syncgit::tmp_dir(&test_ref(&dir).common);
        let left = std::fs::read_dir(tmp).unwrap().count();
        assert_eq!(left, 0, "the temporary index is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_base_rule() {
        let Some((bare, dir)) = syncgit::test_pushed("up-base") else {
            return;
        };
        let big: Vec<u8> = (0..300 * 1024).map(|i| b'a' + (i % 26) as u8).collect();
        let small: Vec<u8> = (0..100 * 1024).map(|i| b'a' + (i % 26) as u8).collect();
        twrite(&dir, "big.txt", &big);
        twrite(&dir, "small.txt", &small);
        tgit(&dir, &["add", "-A"]);
        tgit(&dir, &["commit", "-q", "-m", "bases"]);
        tgit(&dir, &["push", "-q"]);
        twrite(&dir, "big.txt", b"now small\n");
        twrite(&dir, "small.txt", b"also small\n");
        let repo = test_ref(&dir);
        assert!(repo.pushed());
        let k = crate::synckey::test_key();
        let opts = |pushed| EntryOpts {
            chunk: syncfmt::LIVE_CHUNK,
            pushed,
            live: false,
        };
        let p = prepared(&dir);
        let mut blobs = Vec::new();
        let entries = file_entries(&k, &p.ready, opts(repo.pushed()), &mut blobs);
        let find = |list: &[FileEntry], rel: &str| list.iter().find(|e| e.path == rel).cloned();
        let big_base = find(&entries, "big.txt").unwrap().base.unwrap();
        assert_eq!((big_base.objs, big_base.size), (None, 300 * 1024));
        let small_e = find(&entries, "small.txt").unwrap();
        assert_eq!(small_e.base.unwrap().objs.map(|o| o.len()), Some(1));
        assert_eq!(small_e.objs.map(|o| o.len()), Some(1));
        assert_eq!(small_e.chunk, Some(syncfmt::LIVE_CHUNK));
        // Unpushed (a local commit): every base is included; a delete's base carries `chunk`.
        tgit(&dir, &["commit", "-q", "-am", "local"]);
        twrite(&dir, "big.txt", &big);
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        let repo = test_ref(&dir);
        assert!(!repo.pushed());
        let p = prepared(&dir);
        let mut blobs = Vec::new();
        let entries = file_entries(&k, &p.ready, opts(repo.pushed()), &mut blobs);
        let e = find(&entries, "big.txt").unwrap();
        assert!(e.base.unwrap().objs.is_some());
        let del = find(&entries, "a.txt").unwrap();
        assert_eq!(del.op.as_str(), "delete");
        assert_eq!(del.chunk, Some(syncfmt::LIVE_CHUNK));
        assert!(del.oid.is_none() && del.base.unwrap().objs.is_some());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn bundles_of_commits_ahead() {
        let Some((bare, dir)) = syncgit::test_pushed("up-bundle") else {
            return;
        };
        let e = make_bundle(&test_ref(&dir)).err().unwrap();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(e.message.contains("no commits"), "{}", e.message);
        for n in 1..=2 {
            twrite(&dir, "a.txt", format!("v{n}\n").as_bytes());
            tgit(&dir, &["commit", "-q", "-am", &format!("Change {n}")]);
        }
        let repo = test_ref(&dir);
        let b = make_bundle(&repo).unwrap();
        assert_eq!(b.count, 2);
        assert_eq!(b.subjects, ["Change 2", "Change 1"]);
        assert_eq!(b.tip, tgit(&dir, &["rev-parse", "HEAD"]));
        assert_eq!(commits_info(&repo), json!({"ok": true, "count": 2}));
        // A second clone (of the pushed state) verifies and unbundles it.
        let other = bare.with_file_name(format!("tp-svc-up-bundle-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&other);
        let bare_s = bare.to_string_lossy().into_owned();
        let other_s = other.to_string_lossy().into_owned();
        tgit(&dir, &["clone", "-q", bare_s.as_str(), other_s.as_str()]);
        let other_ref = test_ref(&other);
        assert!(syncgit::bundle_apply(&other_ref, &b.bytes).unwrap());
        assert!(syncgit::rev_parse(&other, &b.tip).unwrap().is_some());
        // No upstream and no origin/HEAD.
        let lone = test_repo("up-bundle-lone", &["a.txt"]).unwrap();
        let e = make_bundle(&test_ref(&lone)).err().unwrap();
        assert_eq!(e.code, "E_BADPARAM");
        assert!(e.message.contains("upstream"), "{}", e.message);
        assert_eq!(commits_info(&test_ref(&lone))["ok"], false);
        for d in [&dir, &bare, &other, &lone] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R2B1: a new branch without an upstream in a repository that was not cloned (no
    /// `origin/HEAD`): its commits go, based on the last commit that is on a remote.
    #[test]
    fn bundles_of_a_new_branch_without_an_upstream() {
        let Some((bare, dir)) = syncgit::test_pushed("up-bundle-new") else {
            return;
        };
        let pushed = tgit(&dir, &["rev-parse", "HEAD"]);
        tgit(&dir, &["checkout", "-q", "-b", "feat"]);
        for n in 1..=2 {
            twrite(&dir, "a.txt", format!("feat {n}\n").as_bytes());
            tgit(&dir, &["commit", "-q", "-am", &format!("Feat {n}")]);
        }
        let repo = test_ref(&dir);
        assert_eq!(commits_info(&repo), json!({"ok": true, "count": 2}));
        let b = make_bundle(&repo).unwrap();
        assert_eq!((b.base.as_str(), b.count), (pushed.as_str(), 2));
        for d in [&dir, &bare] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// What the last set listed: a synthetic oid and size for each path.
    fn listed_of(pairs: &[(&str, char)]) -> BTreeMap<String, Listed> {
        let each = |(p, c): &(&str, char)| {
            let l = Listed {
                oid: Some(c.to_string().repeat(40)),
                size: Some(5),
                restore_since: None,
            };
            (p.to_string(), l)
        };
        pairs.iter().map(each).collect()
    }

    /// E6 (C5.4): a revert to HEAD gets a put of HEAD's blob over what was listed, a deleted
    /// untracked file a delete over it; a path that is still there but left out (ignored, a
    /// secret, too large) gets none, nor one the set carries or listed as it is now; a restore
    /// entry is repeated for 7 days with its first time; `listed` keeps each base.
    #[test]
    fn restore_entries_for_reverts_and_deleted_files() {
        let Some(dir) = test_repo("up-restore", &["a.txt", "kept.txt"]) else {
            return;
        };
        let kept = tgit(&dir, &["rev-parse", "HEAD:kept.txt"]);
        let head_a = tgit(&dir, &["rev-parse", "HEAD:a.txt"]);
        twrite(&dir, ".gitignore", b"*.log\n");
        twrite(&dir, "ignored.log", b"now ignored\n");
        twrite(&dir, ".env", b"secret\n");
        twrite(&dir, "new.txt", b"carried\n");
        let big = std::fs::File::create(dir.join("big.bin")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        drop(big);
        let mut listed = listed_of(&[
            ("a.txt", '1'),
            ("gone.txt", '2'),
            ("ignored.log", '3'),
            (".env", '4'),
            ("big.bin", '5'),
            ("new.txt", '6'),
        ]);
        let mut same = listed_of(&[("kept.txt", '0')]);
        for l in same.values_mut() {
            l.oid = Some(kept.clone());
        }
        listed.extend(same);
        let now = now_ms();
        let day = 24 * 3600 * 1000;
        let mut aged = listed_of(&[("old.txt", '7'), ("recent.txt", '8')]);
        for l in aged.values_mut() {
            l.restore_since = Some(now - day);
        }
        if let Some(l) = aged.get_mut("old.txt") {
            l.restore_since = Some(now - 8 * day);
        }
        listed.extend(aged);
        let repo = test_ref(&dir);
        let found = syncgit::scan(&repo.top, &repo.sub).unwrap();
        let c = candidates(&repo, &found.entries, None, &HashSet::new()).unwrap();
        assert_eq!(secret_paths(&c.skipped), [".env"]);
        let (p, _) = prepare_with(&repo, c, false).unwrap();
        let restores = restores_of(&repo, &p.ready, &listed).unwrap();
        let rels: Vec<&str> = restores.iter().map(|r| r.rel.as_str()).collect();
        assert_eq!(rels, ["a.txt", "gone.txt", "recent.txt"]);
        let size_a = "a.txt\n".len() as u64;
        let put = (head_a.clone(), "100644".to_string(), size_a);
        assert_eq!(restores[0].head, Some(put));
        assert_eq!(restores[0].base, Some(("1".repeat(40), 5)));
        assert!(restores[0].since >= now);
        assert_eq!(restores[1].head, None);
        assert_eq!(restores[1].base, Some(("2".repeat(40), 5)));
        assert_eq!(restores[2].since, now - day, "its first time is kept");
        // The entries: HEAD's blob is uploaded, the listed base is not.
        let k = crate::synckey::test_key();
        let mut blobs = Vec::new();
        let entries = restore_entries(&k, &restores, syncfmt::LIVE_CHUNK, &mut blobs);
        let first = &entries[0];
        assert_eq!(first.op, "put");
        assert_eq!(first.oid.as_deref(), Some(head_a.as_str()));
        assert_eq!(first.objs.as_ref().map(Vec::len), Some(1));
        assert_eq!(blobs.len(), 1);
        let gone = &entries[1];
        assert_eq!(gone.op, "delete");
        assert!(gone.oid.is_none() && gone.objs.is_none());
        assert_eq!(gone.chunk, None);
        for e in &entries {
            let base = e.base.as_ref().unwrap();
            assert_eq!((base.size, base.objs.as_ref()), (5, None));
        }
        // `listed`: the set's files, then each restore entry with its base and since when.
        let opts = EntryOpts {
            chunk: syncfmt::LIVE_CHUNK,
            pushed: false,
            live: false,
        };
        let files = file_entries(&k, &p.ready, opts, &mut blobs);
        let next = next_listed(&listed, "", &files, &restores, true);
        let keys: Vec<&str> = next.keys().map(String::as_str).collect();
        let want = [".gitignore", "a.txt", "gone.txt", "new.txt", "recent.txt"];
        assert_eq!(keys, want);
        assert_eq!(next["a.txt"].oid, Some("1".repeat(40)));
        assert_eq!(next["recent.txt"].restore_since, Some(now - day));
        assert_eq!(next["new.txt"].restore_since, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E6: at most 500 restore entries, the newest; within the room left in the upload; none
    /// after 7 days.
    #[test]
    fn restore_entries_are_capped() {
        let now = 100 * RESTORE_KEEP_MS;
        let mut listed = BTreeMap::new();
        let mut here = HashMap::new();
        for i in 0..600u64 {
            let l = Listed {
                oid: Some(format!("{i:040}")),
                size: Some(1),
                restore_since: Some(now - i * 1000),
            };
            listed.insert(format!("f{i:03}.txt"), l);
            here.insert(format!("f{i:03}.txt"), Here::Gone);
        }
        let kept = plan_restores(&listed, &here, now, MAX_FILES);
        assert_eq!(kept.len(), RESTORE_MAX);
        assert_eq!(kept.last().map(|r| r.rel.as_str()), Some("f499.txt"));
        assert_eq!(plan_restores(&listed, &here, now, 10).len(), 10);
        let later = plan_restores(&listed, &here, now + RESTORE_KEEP_MS + 1, MAX_FILES);
        assert!(later.is_empty());
        // Listed as a delete: nothing to delete; a clean file is put back over no base.
        let listed = BTreeMap::from([("a.txt".to_string(), Listed::default())]);
        let mut here = HashMap::new();
        here.insert("a.txt".to_string(), Here::Gone);
        assert!(plan_restores(&listed, &here, now, MAX_FILES).is_empty());
        let (oid, mode) = ("e".repeat(40), "100644".to_string());
        let at_head = Here::Head(oid.clone(), mode.clone(), 3);
        here.insert("a.txt".to_string(), at_head);
        let back = plan_restores(&listed, &here, now, MAX_FILES);
        assert_eq!(back[0].head, Some((oid, mode, 3)));
        assert_eq!(back[0].base, None);
    }

    /// E9 (C5.2): without `store_blobs` new content is hashed in a scratch object directory; the
    /// repository gets no loose objects and the bytes come back for the upload. With it, git
    /// stores them as before.
    #[test]
    fn uploads_without_store_blobs_add_no_loose_objects() {
        let Some(dir) = test_repo("up-loose", &["a.txt"]) else {
            return;
        };
        twrite(&dir, "a.txt", b"changed here\n");
        twrite(&dir, "new.txt", b"a new file\n");
        let repo = test_ref(&dir);
        let before = tgit(&dir, &["count-objects"]);
        let c = cands(&dir, &[]);
        let (p, loose) = prepare_with(&repo, c, false).unwrap();
        assert_eq!(tgit(&dir, &["count-objects"]), before);
        assert_eq!(p.ready.len(), 2, "{:?}", p.ready);
        for r in &p.ready {
            let oid = r.oid.clone().unwrap();
            let bytes = &loose[&oid];
            assert_eq!(r.size, bytes.len() as u64);
            let again = syncgit::hash_bytes(&dir, bytes, syncgit::HashMode::Exact).unwrap();
            assert_eq!(again, oid);
            assert_ne!(git_code(&dir, &["cat-file", "-e", oid.as_str()]), 0);
        }
        let tmp = syncgit::tmp_dir(&repo.common);
        let left = std::fs::read_dir(&tmp).map(|d| d.count()).unwrap_or(0);
        assert_eq!(left, 0, "the scratch directory is removed");
        // With store_blobs (pair links, and 2.3): stored.
        let c = cands(&dir, &[]);
        let (p, loose) = prepare_with(&repo, c, true).unwrap();
        assert!(loose.is_empty());
        assert_ne!(tgit(&dir, &["count-objects"]), before);
        for r in &p.ready {
            let oid = r.oid.as_deref().unwrap();
            assert_eq!(git_code(&dir, &["cat-file", "-e", oid]), 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A4: without `store_blobs`, a staged rename edited after staging (next to a delete and a
    /// new file, so renames are looked for) is stored: finding renames reads it (it was hashed
    /// only into the scratch directory and the upload failed with E_GIT).
    #[test]
    fn a_renamed_and_edited_file_is_stored_for_rename_pairing() {
        let Some(dir) = test_repo("up-loose-ren", &["a.txt", "d.txt"]) else {
            return;
        };
        tgit(&dir, &["mv", "a.txt", "b.txt"]);
        twrite(&dir, "b.txt", b"a.txt\nedited after the move\n");
        std::fs::remove_file(dir.join("d.txt")).unwrap();
        twrite(&dir, "n.txt", b"something new\n");
        let repo = test_ref(&dir);
        let c = cands(&dir, &[]);
        let (p, _) = match prepare_with(&repo, c, false) {
            Ok(found) => found,
            Err(e) => panic!("{}: {}", e.code, e.message),
        };
        let moved = p.ready.iter().find(|r| r.rel == "b.txt").unwrap();
        assert_eq!(moved.op, Op::Rename, "{:?}", p.ready);
        assert_eq!(moved.orig.as_deref(), Some("a.txt"));
        let oid = moved.oid.as_deref().unwrap();
        assert_eq!(git_code(&dir, &["cat-file", "-e", oid]), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// E11 (C5.2): the answer names at most 20 paths held back by the secret glob, and `listed`
    /// when the upload was given the last set's.
    #[test]
    fn the_answer_lists_secret_paths() {
        let mut skipped: Vec<(String, &'static str)> = vec![("big.bin".to_string(), "large")];
        for i in 0..25 {
            skipped.push((format!("keys/k{i:02}.pem"), "secret"));
        }
        let secret = secret_paths(&skipped);
        assert_eq!(secret.len(), SECRET_SHOWN);
        assert_eq!(secret[0], "keys/k00.pem");
        assert!(secret.iter().all(|p| p.ends_with(".pem")));
        let listed = BTreeMap::from([("a.txt".to_string(), Listed::default())]);
        let out = with_lists(json!({"uploaded": []}), &secret, Some(&listed));
        assert_eq!(out["secret"].as_array().map(Vec::len), Some(SECRET_SHOWN));
        let want = json!({"oid": null, "size": null, "restoreSince": null});
        assert_eq!(out["listed"]["a.txt"], want);
        let out = with_lists(json!({}), &[], None);
        assert_eq!(out["secret"], json!([]));
        assert!(out.get("listed").is_none());
    }
}
