//! Worktrees (2.4, C6.1-C6.3, C6.6): the main checkouts and the published linked worktrees this
//! computer knows (`<data>/sync/checkouts.json`, 0600, at most 256), the worktrees that left
//! `git worktree list` here (tombstones, 7 days), worktree discovery, the worktree tag, and the
//! rules the mirror uses to place and to remove a copy of another computer's worktree.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::SvcError;
use crate::git::{self, RepoProbe};
use crate::search::{join_rel, rel_after};
use crate::svccore::Core;
use crate::syncfmt::valid_machine;
use crate::syncgit::{self, RepoRef, Wt};
use crate::synckey::{self, SyncKey};
use crate::syncstore;
use crate::util::{atomic_write, display, is_lower_hex, json_bytes, load_json, lock, mtime_ms};
use crate::util::{now_ms, path_starts_with, quarantine, same_path, str_of};

const CK_FILE: &str = "checkouts.json";
/// Checkouts kept.
const CKS_MAX: usize = 256;
/// Linked worktrees published per repository.
pub(crate) const PER_REPO: usize = 8;
/// A linked worktree made this recently is published even when it is empty (C6.1).
const FRESH_MS: u64 = 24 * 3600 * 1000;
/// Tombstones are kept this long, at most this many.
const GONE_KEEP_MS: u64 = 7 * 24 * 3600 * 1000;
const GONE_MAX: usize = 128;
/// The file is written when something changed, else at most this often (for `lastSeen`).
const SAVE_EVERY_MS: u64 = 10 * 60 * 1000;
/// `changes` is counted up to this.
const CHANGES_CAP: usize = 999;
/// A folder is looked at this long after an event …
const TRIGGER_DELAY: Duration = Duration::from_secs(2);
/// … and not again for 10 s (a change under `<common>/worktrees/`) or 10 minutes (a change
/// inside a nested worktree).
const SOON_GAP_MS: u64 = 10_000;
const LATE_GAP_MS: u64 = 10 * 60 * 1000;
/// A linked worktree locked this recently may still be in `git worktree add` (its checkout has
/// the same limit): its folder is looked at again every 5 s meanwhile (R4S2).
const LOCK_YOUNG: Duration = Duration::from_secs(10 * 60);
const RELOOK_EVERY: Duration = Duration::from_secs(5);
const LOOKED_MAX: usize = 1024;
const REL_MAX: usize = 1024;
/// Sibling folder names tried: `name`, `name (2)`, … `name (99)`.
const NAMES_MAX: u32 = 99;
const NOT_A_REPO: &str = "the copy is not a Git repository";

/// One known checkout of a repository.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CheckoutEntry {
    pub repo_key: String,
    pub wt: String,
    pub main: bool,
    pub main_wt: String,
    pub top: String,
    pub rel: Option<String>,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub tags: Vec<String>,
    pub wt_tag: Option<String>,
    pub origin: Option<(String, String)>,
    pub hash: String,
    pub ws: String,
    pub last_seen: u64,
    pub changes: u32,
    pub unpushed: u32,
    /// When this worktree was made here again with the id of a removed one (its tombstone
    /// went): a copy of it elsewhere on another branch may be of the removed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remade_at: Option<u64>,
    /// A copy kept here after the peer removed its worktree (the tombstone's time): never the
    /// copy of a worktree the peer makes again with that id; it goes with Remove here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_from: Option<u64>,
    /// The peer's copy this worktree was made again from ([Make it again]; its worktree id on
    /// that computer): the catalogue's `from`, so that computer takes its kept copy back (R3B1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_from: Option<String>,
    /// A copy: the `remadeAt` of the peer's worktree when it was copied or linked (0: never made
    /// again). Another one later: the worktree was made again, this copy is of the removed one
    /// (R3B4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_remade: Option<u64>,
}

/// A checkout as `checkouts.json` keeps it: published (the main one, or a linked worktree that
/// qualified on its last look) and its last activity (ms).
#[derive(Clone, Debug, Default)]
struct Rec {
    ck: CheckoutEntry,
    active: bool,
    at: u64,
}

/// A worktree that left `git worktree list` here (the catalogue's `gone`, C6.4).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Gone {
    pub wt: String,
    pub origin: (String, String),
    pub at: u64,
}

#[derive(Default)]
struct Store {
    loaded: bool,
    cks: BTreeMap<String, Rec>,
    gone: Vec<Gone>,
    saved_at: u64,
}

/// The stores, by file (one per Core; the tests run several).
static STORES: Mutex<BTreeMap<PathBuf, Store>> = Mutex::new(BTreeMap::new());
/// One look at a repository's worktrees at a time.
static ONE_LOOK: Mutex<()> = Mutex::new(());
/// Folders waiting for a look, and when each was last looked at.
static PENDING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static LOOKED: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());
static SWEEPING: AtomicBool = AtomicBool::new(false);

// ---- storage ---------------------------------------------------------------------------------

fn file_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(CK_FILE)
}

/// Runs `f` on the store of `core` (loaded on first use).
fn with_store<T>(core: &Core, f: impl FnOnce(&mut Store, &Path) -> T) -> T {
    let path = file_path(core);
    let mut all = lock(&STORES);
    let store = all.entry(path.clone()).or_default();
    if !store.loaded {
        store.loaded = true;
        load_into(core, &path, store);
    }
    f(store, &path)
}

fn load_into(core: &Core, path: &Path, s: &mut Store) {
    let value = match load_json(path) {
        Ok(Some(v)) => v,
        Ok(None) => return,
        Err(line) => {
            core.log(&line);
            return;
        }
    };
    if value.get("v").and_then(Value::as_u64) != Some(1) {
        core.log(&quarantine(path));
        return;
    }
    if let Some(cks) = value.get("cks").and_then(Value::as_object) {
        for (wt, v) in cks {
            if let Some(r) = rec_of(v).filter(|r| r.ck.wt == *wt) {
                s.cks.insert(wt.clone(), r);
            }
        }
    }
    let list = value.get("gone").and_then(Value::as_array);
    for g in list.map(Vec::as_slice).unwrap_or_default() {
        s.gone.extend(gone_of(g));
    }
    prune(s, now_ms());
}

fn save(core: &Core, path: &Path, s: &mut Store) {
    let mut cks = Map::new();
    for (wt, r) in &s.cks {
        cks.insert(wt.clone(), rec_json(r));
    }
    let gone: Vec<Value> = s.gone.iter().map(gone_json).collect();
    let v = json!({"v": 1, "cks": cks, "gone": gone});
    match atomic_write(path, &json_bytes(&v)) {
        Ok(()) => {
            owner_only(path);
            s.saved_at = now_ms();
        }
        Err(e) => core.log(&format!("sync: could not save {}: {e}", display(path))),
    }
}

/// Only the user may read the file (0600, C6.2).
#[cfg(unix)]
fn owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn owner_only(_path: &Path) {}

/// The tombstones of the last 7 days, the newest of them first, at most 128; checkouts beyond
/// 256 go, linked worktrees and the least recently seen first.
fn prune(s: &mut Store, now: u64) {
    s.gone.retain(|g| now.saturating_sub(g.at) < GONE_KEEP_MS);
    s.gone.sort_by_key(|g| std::cmp::Reverse(g.at));
    s.gone.truncate(GONE_MAX);
    let rank = |r: &Rec| (r.ck.main, r.ck.last_seen);
    while s.cks.len() > CKS_MAX {
        let oldest = s.cks.iter().min_by_key(|(_, r)| rank(r));
        let Some(wt) = oldest.map(|(wt, _)| wt.clone()) else {
            break;
        };
        s.cks.remove(&wt);
    }
}

/// An entry of `cks`: the checkout's fields (no nulls), `origin` as `{machine, wt}`, `active`
/// and `at`.
fn rec_json(r: &Rec) -> Value {
    let mut v = serde_json::to_value(&r.ck).unwrap_or_else(|_| json!({}));
    if let Some(map) = v.as_object_mut() {
        map.retain(|_, x| !x.is_null());
        if let Some(origin) = &r.ck.origin {
            map.insert("origin".to_string(), origin_json(origin));
        }
        map.insert("active".to_string(), Value::Bool(r.active));
        map.insert("at".to_string(), Value::from(r.at));
    }
    v
}

fn rec_of(v: &Value) -> Option<Rec> {
    let origin = v.get("origin").and_then(parse_origin);
    let mut plain = v.clone();
    let map = plain.as_object_mut()?;
    map.remove("origin");
    let active = map.remove("active").and_then(|a| a.as_bool());
    let at = map.remove("at").and_then(|a| a.as_u64());
    let mut ck: CheckoutEntry = serde_json::from_value(plain).ok()?;
    ck.origin = origin;
    let rec = Rec {
        ck,
        active: active.unwrap_or(false),
        at: at.unwrap_or(0),
    };
    valid_entry(&rec.ck).then_some(rec)
}

/// `{machine, wt}`.
pub(crate) fn origin_json(origin: &(String, String)) -> Value {
    json!({"machine": origin.0, "wt": origin.1})
}

/// `{machine, wt}` with a valid machine id and worktree id.
pub(crate) fn parse_origin(v: &Value) -> Option<(String, String)> {
    let machine = str_of(v, "machine");
    let wt = str_of(v, "wt");
    if !valid_machine(machine) || !valid_id(wt) {
        return None;
    }
    Some((machine.to_string(), wt.to_string()))
}

/// `{wt, origin, at}`.
pub(crate) fn gone_json(g: &Gone) -> Value {
    json!({"wt": g.wt, "origin": origin_json(&g.origin), "at": g.at})
}

/// A checked tombstone.
pub(crate) fn gone_of(v: &Value) -> Option<Gone> {
    let wt = str_of(v, "wt");
    let origin = v.get("origin").and_then(parse_origin)?;
    let at = v.get("at").and_then(Value::as_u64)?;
    if !valid_id(wt) {
        return None;
    }
    Some(Gone {
        wt: wt.to_string(),
        origin,
        at,
    })
}

/// `^[0-9a-f]{16}$` (a worktree id or a repoKey).
pub(crate) fn valid_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(is_lower_hex)
}

fn valid_entry(ck: &CheckoutEntry) -> bool {
    let main_ok = ck.main_wt.is_empty() || valid_id(&ck.main_wt);
    let top_ok = !ck.top.is_empty() && Path::new(&ck.top).is_absolute();
    valid_id(&ck.wt) && valid_id(&ck.repo_key) && main_ok && top_ok
}

// ---- the checkouts ---------------------------------------------------------------------------

/// Remembers a checkout (C6.2) as published.
pub(crate) fn note_checkout(core: &Core, ck: CheckoutEntry) {
    note(core, ck, true, 0);
}

/// Notes a checkout, published (`active`) or not; `at` = its last activity (0: as before, or
/// now). A checkout that is here is not gone: its tombstone goes (git gives a worktree made again
/// at a place, or moved, the id of the one it replaces). Saved when something changed (not
/// counting the times, nor counts that stay zero or non-zero), else at most every 10 minutes; a
/// change makes the catalogue due.
fn note(core: &Core, mut ck: CheckoutEntry, active: bool, at: u64) {
    if !valid_entry(&ck) {
        return;
    }
    let now = now_ms();
    if ck.last_seen == 0 {
        ck.last_seen = now;
    }
    let changed = with_store(core, |s, path| {
        let prev = s.cks.get(&ck.wt).cloned();
        if let Some(p) = &prev {
            keep_origin(&mut ck, &p.ck);
            if ck.ws.is_empty() {
                ck.ws.clone_from(&p.ck.ws);
            }
        }
        if !ck.main {
            ck.tags = ck.wt_tag.iter().cloned().collect();
        }
        let at = match (at, &prev) {
            (0, Some(p)) => p.at,
            (0, None) => now,
            (given, _) => given,
        };
        let tombstones = s.gone.len();
        s.gone.retain(|g| g.wt != ck.wt);
        let back = s.gone.len() != tombstones;
        if back {
            ck.remade_at = Some(now);
        } else if ck.remade_at.is_none() {
            ck.remade_at = prev.as_ref().and_then(|p| p.ck.remade_at);
        }
        if ck.kept_from.is_none() {
            ck.kept_from = prev.as_ref().and_then(|p| p.ck.kept_from);
        }
        if ck.made_from.is_none() {
            ck.made_from = prev.as_ref().and_then(|p| p.ck.made_from.clone());
        }
        if ck.peer_remade.is_none() {
            ck.peer_remade = prev.as_ref().and_then(|p| p.ck.peer_remade);
        }
        let kept = prev.as_ref().filter(|p| p.active == active);
        let same = !back && kept.is_some_and(|p| same_entry(&p.ck, &ck));
        s.cks.insert(ck.wt.clone(), Rec { ck, active, at });
        prune(s, now);
        if !same || now.saturating_sub(s.saved_at) >= SAVE_EVERY_MS {
            save(core, path, s);
        }
        !same
    });
    if changed {
        crate::syncmirror::catalog_dirty(core);
    }
}

/// The origin stays where the worktree was first published: an origin elsewhere (this is a
/// copy) is kept against an entry that names none, or names this checkout itself.
fn keep_origin(ck: &mut CheckoutEntry, prev: &CheckoutEntry) {
    let elsewhere = prev.origin.as_ref().is_some_and(|o| o.1 != prev.wt);
    let own = ck.origin.as_ref().is_none_or(|o| o.1 == ck.wt);
    if ck.origin.is_none() || (elsewhere && own) {
        ck.origin.clone_from(&prev.origin);
        ck.wt_tag.clone_from(&prev.wt_tag);
    }
}

/// The same entry, but for its times and for counts that stay zero or non-zero.
fn same_entry(a: &CheckoutEntry, b: &CheckoutEntry) -> bool {
    let mut a = a.clone();
    a.last_seen = b.last_seen;
    if (a.changes > 0) == (b.changes > 0) {
        a.changes = b.changes;
    }
    if (a.unpushed > 0) == (b.unpushed > 0) {
        a.unpushed = b.unpushed;
    }
    serde_json::to_value(&a).ok() == serde_json::to_value(b).ok()
}

/// Every known checkout, the most recently seen first.
pub(crate) fn known_checkouts(core: &Core) -> Vec<CheckoutEntry> {
    let mut list = with_store(core, |s, _| {
        let all = s.cks.values().map(|r| r.ck.clone());
        all.collect::<Vec<CheckoutEntry>>()
    });
    list.sort_by_key(|c| std::cmp::Reverse(c.last_seen));
    list
}

/// The known checkout of worktree `wt`.
pub(crate) fn checkout(core: &Core, wt: &str) -> Option<CheckoutEntry> {
    with_store(core, |s, _| s.cks.get(wt).map(|r| r.ck.clone()))
}

/// The published linked worktrees with their last activity, the most recent first (the
/// catalogue's `wts`).
pub(crate) fn published(core: &Core) -> Vec<(CheckoutEntry, u64)> {
    let mut list = with_store(core, |s, _| {
        let linked = s.cks.values().filter(|r| r.active && !r.ck.main);
        linked.map(|r| (r.ck.clone(), r.at)).collect::<Vec<_>>()
    });
    list.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    list
}

/// The tombstones of the last 7 days, the newest first.
pub(crate) fn tombstones(core: &Core) -> Vec<Gone> {
    let now = now_ms();
    let fresh = |g: &&Gone| now.saturating_sub(g.at) < GONE_KEEP_MS;
    with_store(core, |s, _| s.gone.iter().filter(fresh).cloned().collect())
}

/// Marks the copy `wt` as kept after the peer removed its worktree (tombstone time `at`).
pub(crate) fn mark_kept(core: &Core, wt: &str, at: u64) {
    let Some(rec) = with_store(core, |s, _| s.cks.get(wt).cloned()) else {
        return;
    };
    let mut ck = rec.ck;
    if ck.kept_from.is_none() {
        ck.kept_from = Some(at);
        note(core, ck, rec.active, rec.at);
    }
}

/// Changes checkout `wt` as `f` does (true: it changed): saved, and the catalogue is due.
fn update(core: &Core, wt: &str, f: impl FnOnce(&mut CheckoutEntry) -> bool) {
    let changed = with_store(core, |s, path| {
        let Some(rec) = s.cks.get_mut(wt) else {
            return false;
        };
        if !f(&mut rec.ck) {
            return false;
        }
        save(core, path, s);
        true
    });
    if changed {
        crate::syncmirror::catalog_dirty(core);
    }
}

/// The copy `wt` is of the peer's worktree as made at `made` (its `remadeAt`, 0: never made
/// again, R3B4). `unkeep`: the peer made its worktree again from this kept copy, which is that
/// worktree's copy again (R3B1).
pub(crate) fn note_generation(core: &Core, wt: &str, made: u64, unkeep: bool) {
    update(core, wt, |ck| {
        let kept = unkeep && ck.kept_from.is_some();
        if ck.peer_remade == Some(made) && !kept {
            return false;
        }
        ck.peer_remade = Some(made);
        if unkeep {
            ck.kept_from = None;
        }
        true
    });
}

/// Worktree `wt` was made again here from the peer's copy `from` (R3B1).
pub(crate) fn note_made_from(core: &Core, wt: &str, from: &str) {
    update(core, wt, |ck| {
        if ck.made_from.as_deref() == Some(from) {
            return false;
        }
        ck.made_from = Some(from.to_string());
        true
    });
}

/// Forgets checkout `wt` (a copy that was removed here), without a tombstone.
pub(crate) fn forget(core: &Core, wt: &str) {
    let removed = with_store(core, |s, path| {
        let removed = s.cks.remove(wt).is_some();
        if removed {
            save(core, path, s);
        }
        removed
    });
    if removed {
        crate::syncmirror::catalog_dirty(core);
    }
}

/// A look of sync at a checkout (`syncgit::remember`): a main checkout is noted as published; a
/// known linked worktree gets its branch and HEAD.
pub(crate) fn note_ref(core: &Core, repo: &RepoRef, ws: &str) {
    let Ok(machine) = core.machine_id() else {
        return;
    };
    let main_wt = synckey::worktree_id(&machine, &repo.common);
    let prev = with_store(core, |s, _| s.cks.get(&repo.wt).cloned());
    if repo.wt != main_wt {
        let Some(rec) = prev else {
            return;
        };
        let mut ck = rec.ck;
        ck.branch.clone_from(&repo.branch);
        ck.head.clone_from(&repo.head);
        ck.detached = repo.branch.is_none();
        ck.last_seen = 0;
        note(core, ck, rec.active, rec.at);
        return;
    }
    let (changes, unpushed) = prev.map_or((0, 0), |r| (r.ck.changes, r.ck.unpushed));
    let ck = CheckoutEntry {
        repo_key: repo.repo_key.clone(),
        wt: repo.wt.clone(),
        main: true,
        main_wt,
        top: display(&repo.top),
        rel: None,
        branch: repo.branch.clone(),
        head: repo.head.clone(),
        detached: repo.branch.is_none(),
        tags: repo.tags.clone(),
        wt_tag: None,
        origin: None,
        hash: repo.hash.clone(),
        ws: ws.to_string(),
        last_seen: 0,
        changes,
        unpushed,
        remade_at: None,
        kept_from: None,
        made_from: None,
        peer_remade: None,
    };
    note_checkout(core, ck);
}

/// A copy of another computer's worktree was made (or found) at `top` (C6.6): it is noted with
/// that worktree's origin and tag, as published.
pub(crate) fn note_copy(
    core: &Core,
    top: &Path,
    origin: &(String, String),
    wt_tag: &str,
    rel: Option<&str>,
) -> Result<CheckoutEntry, SvcError> {
    let machine = core.machine_id()?;
    let ctx = Ctx {
        machine,
        key: None,
        main_wt: String::new(),
        main_top: None,
        used: Vec::new(),
        windows: Vec::new(),
        now: now_ms(),
    };
    let Some((mut ck, look)) = look_at(core, top, &ctx, false)? else {
        return Err(not_a_repo());
    };
    let RepoProbe::Repo(loc) = git::repo_loc(top) else {
        return Err(not_a_repo());
    };
    ck.main_wt = synckey::worktree_id(&ctx.machine, &loc.common);
    ck.origin = Some(origin.clone());
    ck.wt_tag = Some(wt_tag.to_string());
    ck.rel = rel.map(str::to_string);
    note(core, ck.clone(), true, look.at);
    Ok(ck)
}

fn not_a_repo() -> SvcError {
    SvcError::new("E_NOREPO", NOT_A_REPO)
}

// ---- discovery (C6.1) ------------------------------------------------------------------------

/// What one look at a linked worktree found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Look {
    changes: u32,
    unpushed: u32,
    /// A terminal or Claude's folder is inside it; a window shows it.
    used: bool,
    window: bool,
    /// When its folder was made, and its last activity (ms).
    created: u64,
    at: u64,
}

/// A linked worktree is published when it has changes, commits on no remote, a terminal, Claude
/// or a window in it, or when it was made in the last 24 hours.
fn qualifies(l: &Look, now: u64) -> bool {
    let fresh = now.saturating_sub(l.created) < FRESH_MS;
    l.changes > 0 || l.unpushed > 0 || l.used || l.window || fresh
}

/// The published ones of a repository's linked worktrees (indexes): those that qualify, the
/// newest activity first, at most 8.
fn pick(looks: &[Look], now: u64) -> Vec<usize> {
    let mut picked: Vec<(usize, u64)> = Vec::new();
    for (i, l) in looks.iter().enumerate() {
        if qualifies(l, now) {
            picked.push((i, l.at));
        }
    }
    picked.sort_by_key(|&(_, at)| std::cmp::Reverse(at));
    picked.into_iter().take(PER_REPO).map(|(i, _)| i).collect()
}

/// The folders of running terminals (`cwd` and the current folder).
pub(crate) fn terminal_folders(core: &Core) -> Vec<PathBuf> {
    let mut used: Vec<PathBuf> = Vec::new();
    let Value::Array(list) = crate::ptysess::list(core, None) else {
        return used;
    };
    let exited = Value::Bool(true);
    for s in list.iter().filter(|s| s.get("exited") != Some(&exited)) {
        for k in ["cwd", "cwdNow"] {
            let dir = Path::new(str_of(s, k));
            if dir.is_absolute() {
                used.push(dir.to_path_buf());
            }
        }
    }
    used
}

/// The roots of open windows (rooms with members).
pub(crate) fn window_roots(core: &Core) -> Vec<PathBuf> {
    let mut windows: Vec<PathBuf> = Vec::new();
    for w in core.loaded() {
        if core.room_size(&w.ws) > 0 {
            windows.extend(w.roots.iter().cloned());
        }
    }
    windows
}

/// The folders of terminals and Claude (`cwd`, the current folder, Claude's last folders), and
/// the roots of open windows.
pub(crate) fn folders_in_use(core: &Core) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut used = terminal_folders(core);
    used.extend(crate::syncclaude::last_cwds(core));
    (used, window_roots(core))
}

/// When the folder was made (its birth time; its mtime where the system keeps none), ms.
fn created_ms(path: &Path) -> u64 {
    let Ok(meta) = std::fs::metadata(path) else {
        return 0;
    };
    let made = meta.created().or_else(|_| meta.modified());
    let Ok(since) = made.map(|t| t.duration_since(UNIX_EPOCH)) else {
        return 0;
    };
    let ms = since.map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// The last activity of a checkout: the mtime of `<git_dir>/index`, else of `HEAD`.
fn activity_ms(git_dir: &Path) -> u64 {
    for name in ["index", "HEAD"] {
        if let Ok(meta) = std::fs::metadata(git_dir.join(name)) {
            return mtime_ms(&meta);
        }
    }
    0
}

/// What every look of one discovery shares.
struct Ctx {
    machine: String,
    key: Option<Arc<SyncKey>>,
    main_wt: String,
    main_top: Option<PathBuf>,
    used: Vec<PathBuf>,
    windows: Vec<PathBuf>,
    now: u64,
}

/// One checkout as a look found it: its entry (with origin, tag and `rel` for a linked
/// worktree) and the facts of C6.1. `None`: not a repository.
fn look_at(
    core: &Core,
    top: &Path,
    ctx: &Ctx,
    main: bool,
) -> Result<Option<(CheckoutEntry, Look)>, SvcError> {
    let RepoProbe::Repo(loc) = git::repo_loc(top) else {
        return Ok(None);
    };
    let found = syncgit::scan(&loc.top, "")?;
    let r = syncgit::repo_from(&ctx.machine, &loc, &found.info, ctx.key.as_deref())?;
    let changes = found.entries.len().min(CHANGES_CAP);
    let unpushed = syncgit::unpushed_count(&loc.top, "HEAD")?;
    let look = Look {
        changes: u32::try_from(changes).unwrap_or(u32::MAX),
        unpushed: u32::try_from(unpushed).unwrap_or(u32::MAX),
        used: ctx.used.iter().any(|u| path_starts_with(u, &loc.top)),
        window: ctx.windows.iter().any(|w| path_starts_with(w, &loc.top)),
        created: created_ms(&loc.top),
        at: activity_ms(&loc.git_dir),
    };
    let detached = r.branch.is_none();
    let mut ck = CheckoutEntry {
        repo_key: r.repo_key,
        wt: r.wt,
        main,
        main_wt: ctx.main_wt.clone(),
        top: display(&loc.top),
        rel: None,
        branch: r.branch,
        head: r.head,
        detached,
        tags: r.tags,
        wt_tag: None,
        origin: None,
        hash: r.hash,
        ws: ws_of(core, &loc.top),
        last_seen: ctx.now,
        changes: look.changes,
        unpushed: look.unpushed,
        remade_at: None,
        kept_from: None,
        made_from: None,
        peer_remade: None,
    };
    if !main {
        ck.tags = Vec::new();
        let prev = checkout(core, &ck.wt).and_then(|p| p.origin);
        let origin = prev.unwrap_or_else(|| (ctx.machine.clone(), ck.wt.clone()));
        ck.wt_tag = ctx.key.as_deref().map(|k| wt_tag(k, &origin));
        ck.origin = Some(origin);
        let main_top = ctx.main_top.as_deref();
        ck.rel = main_top.and_then(|m| nested_rel(m, &loc.top));
    }
    Ok(Some((ck, look)))
}

/// Looks at the worktrees of the repository holding `path` (C6.1). The main checkout and the
/// linked worktrees that qualify (at most 8, the newest activity first) are noted as published,
/// the other linked ones as not; a known linked worktree that left `git worktree list` becomes a
/// tombstone. Bare and prunable worktrees are skipped, and locked ones are never touched (one that
/// `git worktree add` is still making is locked until its files are there: a look then would note
/// a mirror's new copy as made here). Returns the published checkouts, the main one first. One
/// look at a time. Also whether it skipped a locked worktree that `git worktree add` may still
/// be making ([`young_lock`]): the folder is to be looked at again soon (R4S2).
fn discover_ex(core: &Core, path: &Path) -> Result<(Vec<CheckoutEntry>, bool), SvcError> {
    let _one = lock(&ONE_LOOK);
    let RepoProbe::Repo(loc) = git::repo_loc(path) else {
        return Ok((Vec::new(), false));
    };
    let listed = syncgit::worktrees(&loc.top)?;
    let machine = core.machine_id()?;
    let now = now_ms();
    let repo_key = syncgit::repo_key(&loc.common);
    bury_gone(core, &repo_key, &listed, &machine, now);
    let main_wt = synckey::worktree_id(&machine, &loc.common);
    let usable = |w: &&Wt| !w.bare && !w.prunable && !w.locked;
    let linked: Vec<&Wt> = listed.iter().filter(|w| !w.main).filter(usable).collect();
    let making = |w: &&Wt| w.locked && !w.main && !w.bare && !w.prunable;
    let fresh = |w: &Wt| young_lock(&loc.common, w, now);
    let young = listed.iter().filter(making).any(fresh);
    // Without linked worktrees a known repository costs one git run: sync's own looks note its
    // main checkout.
    if linked.is_empty() && checkout(core, &main_wt).is_some() {
        return Ok((Vec::new(), young));
    }
    let (used, windows) = folders_in_use(core);
    let ctx = Ctx {
        machine,
        key: syncstore::loaded_key(core),
        main_wt,
        main_top: listed.first().map(|w| w.path.clone()),
        used,
        windows,
        now,
    };
    let mut out: Vec<CheckoutEntry> = Vec::new();
    if let Some(m) = listed.iter().filter(|w| w.main).find(usable) {
        if let Some((ck, look)) = look_at(core, &m.path, &ctx, true)? {
            note(core, ck.clone(), true, look.at);
            out.push(ck);
        }
    }
    let mut looked: Vec<(CheckoutEntry, Look)> = Vec::new();
    for w in linked {
        match look_at(core, &w.path, &ctx, false) {
            Ok(Some(found)) => looked.push(found),
            Ok(None) => {}
            Err(e) => {
                let shown = display(&w.path);
                core.log(&format!("sync: worktree {shown}: {}", e.message));
            }
        }
    }
    let looks: Vec<Look> = looked.iter().map(|(_, l)| l.clone()).collect();
    let picked = pick(&looks, now);
    for (i, (ck, look)) in looked.iter().enumerate() {
        note(core, ck.clone(), picked.contains(&i), look.at);
    }
    for i in picked {
        if let Some((ck, _)) = looked.get(i) {
            out.push(ck.clone());
        }
    }
    Ok((out, young))
}

/// Tests: [`discover_ex`]'s published checkouts.
#[cfg(test)]
pub(crate) fn discover(core: &Core, path: &Path) -> Result<Vec<CheckoutEntry>, SvcError> {
    discover_ex(core, path).map(|(found, _)| found)
}

/// The lock of the linked worktree `w` is younger than [`LOCK_YOUNG`] (`now`, ms): `git worktree
/// add` keeps a new worktree locked until its files are checked out, which can take minutes
/// (R4S2). Its git folder is the one its `.git` file names, else `<common>/worktrees/<name>`.
fn young_lock(common: &Path, w: &Wt, now: u64) -> bool {
    let name = w.path.file_name().unwrap_or_default();
    let listed = common.join("worktrees").join(name);
    let admin = crate::syncpub::gitdir_of(&w.path).unwrap_or(listed);
    let Ok(meta) = std::fs::metadata(admin.join("locked")) else {
        return false;
    };
    Duration::from_millis(now.saturating_sub(mtime_ms(&meta))) < LOCK_YOUNG
}

/// The known linked worktrees of repository `repo_key` that left `git worktree list` become
/// tombstones; their links here (publish and pair) go with them.
fn bury_gone(core: &Core, repo_key: &str, listed: &[Wt], machine: &str, now: u64) {
    let buried = with_store(core, |s, path| {
        let here = |top: &str| listed.iter().any(|w| same_path(&w.path, Path::new(top)));
        let ours = |r: &&Rec| r.ck.repo_key == repo_key && !r.ck.main;
        let left = s.cks.values().filter(ours).filter(|r| !here(&r.ck.top));
        let gone: Vec<String> = left.map(|r| r.ck.wt.clone()).collect();
        for wt in &gone {
            let Some(r) = s.cks.remove(wt) else {
                continue;
            };
            let own = (machine.to_string(), wt.clone());
            let origin = r.ck.origin.unwrap_or(own);
            s.gone.retain(|g| g.wt != *wt);
            s.gone.push(Gone {
                wt: wt.clone(),
                origin,
                at: now,
            });
        }
        if !gone.is_empty() {
            prune(s, now);
            save(core, path, s);
        }
        gone
    });
    if buried.is_empty() {
        return;
    }
    for wt in &buried {
        crate::syncauto::drop_checkout_links(core, wt);
    }
    crate::syncmirror::catalog_dirty(core);
}

/// Discovery "at once" (C6.1, C6.8): a watcher event under `<common>/worktrees/` (`soon`), or
/// in a nested folder holding its own `.git` file. The look runs 2 s later on its own thread; a
/// folder is not looked at again for 10 s (`soon`) or 10 minutes. The linked worktrees found
/// are published when handoff is on. While a worktree there may still be in `git worktree add`
/// (locked, its lock younger than 10 minutes), the folder is looked at again every 5 s (R4S2).
pub(crate) fn trigger(core: &Arc<Core>, path: &Path, soon: bool) {
    let now = now_ms();
    let gap = if soon { SOON_GAP_MS } else { LATE_GAP_MS };
    let key = path.to_path_buf();
    let recent = |at: &u64| now.saturating_sub(*at) < gap;
    if lock(&LOOKED).get(&key).is_some_and(recent) {
        return;
    }
    if !lock(&PENDING).insert(key.clone()) {
        return;
    }
    let weak = Arc::downgrade(core);
    let folder = key.clone();
    let spawned = std::thread::Builder::new()
        .name("sync-wt".to_string())
        .spawn(move || look_soon(&weak, &folder));
    if spawned.is_err() {
        lock(&PENDING).remove(&key);
    }
}

fn look_soon(weak: &Weak<Core>, folder: &Path) {
    std::thread::sleep(TRIGGER_DELAY);
    let started = Instant::now();
    loop {
        {
            let mut looked = lock(&LOOKED);
            if looked.len() >= LOOKED_MAX {
                looked.clear();
            }
            looked.insert(folder.to_path_buf(), now_ms());
        }
        if !look_once(weak, folder) || started.elapsed() >= LOCK_YOUNG {
            break;
        }
        std::thread::sleep(RELOOK_EVERY);
    }
    lock(&PENDING).remove(folder);
}

/// One look of [`look_soon`]: true when it skipped a worktree that may still be in `git worktree
/// add`.
fn look_once(weak: &Weak<Core>, folder: &Path) -> bool {
    let Some(core) = weak.upgrade() else {
        return false;
    };
    if core.is_stopping() {
        return false;
    }
    match discover_ex(&core, folder) {
        Ok((found, young)) => {
            publish(&core, &found);
            young
        }
        Err(e) => {
            let shown = display(folder);
            core.log(&format!("sync: worktrees of {shown}: {}", e.message));
            false
        }
    }
}

/// Every 10 minutes (the mirror's thread, C6.1): a look at every known repository, one at a
/// time, on a thread of its own.
pub(crate) fn spawn_sweep(core: &Arc<Core>) {
    if SWEEPING.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("sync-wt-sweep".to_string())
        .spawn(move || {
            sweep(&weak);
            SWEEPING.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        SWEEPING.store(false, Ordering::SeqCst);
    }
}

fn sweep(weak: &Weak<Core>) {
    let Some(core) = weak.upgrade() else {
        return;
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for e in syncstore::known_repos(&core) {
        if core.is_stopping() {
            return;
        }
        let top = Path::new(&e.top);
        if !seen.insert(e.common.clone()) || !top.is_dir() {
            continue;
        }
        if let Ok((found, young)) = discover_ex(&core, top) {
            publish(&core, &found);
            if young {
                trigger(&core, top, true);
            }
        }
    }
}

/// Linked worktrees found are published now when handoff is on (the caps of C3 stay with the
/// publish links).
fn publish(core: &Arc<Core>, found: &[CheckoutEntry]) {
    if !crate::syncpub::flags(core).on {
        return;
    }
    publish_found(core, found);
}

/// Publishes the linked worktrees of `found` as they were noted (with their worktree tag), each in
/// its own folder (a hidden one when none is known yet, C3).
fn publish_found(core: &Arc<Core>, found: &[CheckoutEntry]) {
    for c in found.iter().filter(|c| !c.main) {
        if let Err(e) = publish_one(core, c) {
            let why = &e.message;
            core.log(&format!("sync: {} is not published: {why}", c.top));
        }
    }
}

fn publish_one(core: &Arc<Core>, found: &CheckoutEntry) -> Result<(), SvcError> {
    let mut ck = checkout(core, &found.wt).unwrap_or_else(|| found.clone());
    if !ck.tags.is_empty() && !crate::workspace::valid_ws(&ck.ws) {
        ck.ws = crate::workspace::open_hidden(core, Path::new(&ck.top))?;
        note_checkout(core, ck.clone());
    }
    crate::syncauto::ensure_publish(core, &ck)
}

// ---- rules -----------------------------------------------------------------------------------

/// The tag of a linked worktree's streams (C6.3): `vault_tag("wt\n" + originMachine + "\n" +
/// originWt)`, the same on every computer that has a copy.
pub(crate) fn wt_tag(key: &SyncKey, origin: &(String, String)) -> String {
    key.vault_tag(&format!("wt\n{}\n{}", origin.0, origin.1))
}

/// A `rel` that may be used here (C6.4): relative, '/'-separated, without empty, `.`, `..` or
/// `.git` parts, drive letters, backslashes or control characters.
pub(crate) fn valid_rel(rel: &str) -> bool {
    let part_ok = |p: &str| {
        let odd = p.contains(':') || p.chars().any(char::is_control);
        !p.is_empty() && p != "." && p != ".." && !p.eq_ignore_ascii_case(".git") && !odd
    };
    let shape = !rel.is_empty() && rel.len() <= REL_MAX && !rel.contains('\\');
    shape && !rel.starts_with('/') && rel.split('/').all(part_ok)
}

/// `top` relative to the main top when it is inside it, '/'-separated (C6.4 `rel`); `None` when
/// it is not nested, or its path cannot travel.
pub(crate) fn nested_rel(main_top: &Path, top: &Path) -> Option<String> {
    if same_path(main_top, top) || !path_starts_with(top, main_top) {
        return None;
    }
    Some(rel_after(top, main_top)).filter(|r| valid_rel(r))
}

/// The checkout at `top` is its repository's main one: its `.git` is the common dir (a folder,
/// or a `gitdir:` file naming it, as in a submodule), not a linked worktree's.
pub(crate) fn is_main_checkout(top: &Path, common: &Path) -> bool {
    let dot = top.join(".git");
    if dot.is_dir() {
        return true;
    }
    let Ok(text) = std::fs::read_to_string(&dot) else {
        return false;
    };
    let Some(target) = text.trim().strip_prefix("gitdir:") else {
        return false;
    };
    let target = Path::new(target.trim());
    let target = if target.is_absolute() {
        target.to_path_buf()
    } else {
        top.join(target)
    };
    let target = dunce::canonicalize(&target).unwrap_or(target);
    same_path(&target, common)
}

/// The id of the workspace whose only root is `top`, when it is known here ("" otherwise).
pub(crate) fn ws_of(core: &Core, top: &Path) -> String {
    let Ok(machine) = core.machine_id() else {
        return String::new();
    };
    let ws = crate::workspace::ws_id(&machine, &[crate::workspace::root_key(top)]);
    let meta = core.workspaces_dir().join(&ws).join("meta.json");
    if meta.is_file() {
        return ws;
    }
    String::new()
}

/// What is at a folder a copy could go to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// Nothing: the copy can be made there.
    Free,
    /// A worktree of the same repository on the same branch: it is used.
    Ours,
    /// Something else.
    Taken,
}

/// Where the copy of another computer's worktree goes (C6.6): `<main top>/<rel>` when `rel` is
/// given, else the sibling `<parent of main top>/<name>`, `<name> (2)`, … (the first free one,
/// or one that already holds this worktree). (folder, reused); `None`: no place for it.
pub(crate) fn plan_path(
    main_top: &Path,
    rel: Option<&str>,
    name: &str,
    slot: &dyn Fn(&Path) -> Slot,
) -> Option<(PathBuf, bool)> {
    if let Some(rel) = rel {
        if !valid_rel(rel) {
            return None;
        }
        let path = join_rel(main_top, rel);
        return match slot(&path) {
            Slot::Free => Some((path, false)),
            Slot::Ours => Some((path, true)),
            Slot::Taken => None,
        };
    }
    let parent = main_top.parent()?;
    for n in 1..=NAMES_MAX {
        let folder = if n == 1 {
            name.to_string()
        } else {
            format!("{name} ({n})")
        };
        let path = parent.join(folder);
        match slot(&path) {
            Slot::Free => return Some((path, false)),
            Slot::Ours => return Some((path, true)),
            Slot::Taken => {}
        }
    }
    None
}

/// The nested folder for a copy beside `<main top>/<rel>` when that one is taken: `<rel> (2)`,
/// `<rel> (3)`, … (the first free one, or one that already holds this worktree, R4B1). (folder,
/// reused, its `rel`); `None`: no place for it.
pub(crate) fn plan_beside(
    main_top: &Path,
    rel: &str,
    slot: &dyn Fn(&Path) -> Slot,
) -> Option<(PathBuf, bool, String)> {
    for n in 2..=NAMES_MAX {
        let beside = format!("{rel} ({n})");
        if !valid_rel(&beside) {
            return None;
        }
        let path = join_rel(main_top, &beside);
        match slot(&path) {
            Slot::Free => return Some((path, false, beside)),
            Slot::Ours => return Some((path, true, beside)),
            Slot::Taken => {}
        }
    }
    None
}

/// Whether `status --porcelain -z --ignored` output lets a copy go (C6.6): nothing but ignored
/// files of size 0. `size` is a path's size (`None`: a folder, or not there).
fn clean_for_removal(raw: &[u8], size: &dyn Fn(&str) -> Option<u64>) -> bool {
    for rec in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(rec);
        let Some(rel) = text.strip_prefix("!! ") else {
            return false;
        };
        if size(rel) != Some(0) {
            return false;
        }
    }
    true
}

/// A copy may be removed (C6.6): `git status --porcelain --ignored` lists nothing but ignored
/// empty files, and every commit of HEAD is on a remote or on the peer (`peer_head`: its last
/// HEAD there). Anything that cannot be checked keeps the copy.
pub(crate) fn safe_to_remove(top: &Path, peer_head: Option<&str>) -> Result<bool, SvcError> {
    let mut args = vec!["status", "--porcelain", "-z", "--ignored"];
    args.push("--untracked-files=all");
    let raw = syncgit::sgit_ok(top, "status", &args, None, syncgit::LONG)?;
    let size = |rel: &str| {
        let meta = std::fs::symlink_metadata(join_rel(top, rel)).ok()?;
        meta.is_file().then_some(meta.len())
    };
    if !clean_for_removal(&raw, &size) {
        return Ok(false);
    }
    let mut args = vec!["rev-list", "--count", "HEAD", "--not", "--remotes"];
    args.extend(peer_head.filter(|h| syncgit::valid_oid(h)));
    let out = syncgit::sgit(top, &args, None, syncgit::LONG)?;
    let count = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(out.code == 0 && count == "0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};
    use crate::syncgit::{test_pushed, tgit, twrite};

    const PEER: &str = "01PEERMACHINE0000000000000";

    fn entry(top: &Path, wt: &str, main: bool) -> CheckoutEntry {
        CheckoutEntry {
            repo_key: "1".repeat(16),
            wt: wt.to_string(),
            main,
            main_wt: "a".repeat(16),
            top: display(top),
            hash: "sha1".to_string(),
            ..CheckoutEntry::default()
        }
    }

    /// Reads the store again from its file.
    fn reload(core: &Core) {
        lock(&STORES).remove(&file_path(core));
    }

    /// The checkout on branch `b`.
    fn on<'a>(list: &'a [CheckoutEntry], b: &str) -> &'a CheckoutEntry {
        let hit = list.iter().find(|c| c.branch.as_deref() == Some(b));
        hit.unwrap()
    }

    #[test]
    fn checkouts_are_kept_and_read_back() {
        let (core, base) = test_core("syncwt-store");
        let top = base.join("app");
        let main = entry(&top, &"a".repeat(16), true);
        note_checkout(&core, main.clone());
        let wt = "b".repeat(16);
        let x = top.join(".claude").join("worktrees").join("x");
        let mut linked = entry(&x, &wt, false);
        linked.rel = Some(".claude/worktrees/x".to_string());
        linked.origin = Some((PEER.to_string(), "c".repeat(16)));
        linked.wt_tag = Some("d".repeat(32));
        linked.branch = Some("feature".to_string());
        note_checkout(&core, linked);
        // Invalid ones are not kept.
        note_checkout(&core, entry(&top, "nothex", false));
        let relative = entry(Path::new("relative"), &"e".repeat(16), false);
        note_checkout(&core, relative);
        let bytes = std::fs::read(file_path(&core)).unwrap();
        let raw: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(raw["v"], 1);
        let stored = &raw["cks"][wt.as_str()];
        let want = json!({"machine": PEER, "wt": "c".repeat(16)});
        assert_eq!(stored["origin"], want);
        let tags = json!(["d".repeat(32)]);
        assert_eq!(stored["tags"], tags, "a worktree has its tag only");
        assert_eq!(stored["mainWt"], "a".repeat(16));
        assert!(stored.get("head").is_none(), "no nulls");
        reload(&core);
        let known = known_checkouts(&core);
        assert_eq!(known.len(), 2);
        let back = checkout(&core, &wt).unwrap();
        assert_eq!(back.origin, Some((PEER.to_string(), "c".repeat(16))));
        assert_eq!(back.rel.as_deref(), Some(".claude/worktrees/x"));
        assert_eq!(back.branch.as_deref(), Some("feature"));
        assert!(checkout(&core, &main.wt).unwrap().main);
        // The origin of a copy is never replaced by the copy itself.
        let mut own = back.clone();
        own.origin = Some((TEST_MACHINE.to_string(), wt.clone()));
        own.wt_tag = Some("f".repeat(32));
        note_checkout(&core, own);
        let kept = checkout(&core, &wt).unwrap();
        assert_eq!(kept.origin, back.origin);
        assert_eq!(kept.wt_tag, back.wt_tag);
        assert_eq!(published(&core).len(), 1);
        forget(&core, &wt);
        assert!(checkout(&core, &wt).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rel_paths_and_places() {
        for ok in [".claude/worktrees/x", "wt", "a b/c"] {
            assert!(valid_rel(ok), "{ok}");
        }
        let bad_rels = "|/abs|a\\b|a//b|a/./b|../x|a/..|C:/x|.git/x|a/.GIT|a\u{1}b";
        for bad in bad_rels.split('|') {
            assert!(!valid_rel(bad), "{bad:?}");
        }
        let main = std::env::temp_dir().join("tp-svc-plan").join("app");
        let nested = main.join(".claude").join("worktrees").join("x");
        let rel = nested_rel(&main, &nested);
        assert_eq!(rel.as_deref(), Some(".claude/worktrees/x"));
        assert_eq!(nested_rel(&main, &main), None);
        assert_eq!(nested_rel(&main, &main.with_file_name("other")), None);
        // Nested: the same place under the main top here.
        let free = |_: &Path| Slot::Free;
        let planned = plan_path(&main, Some(".claude/worktrees/x"), "x", &free);
        assert_eq!(planned, Some((nested.clone(), false)));
        let ours = |_: &Path| Slot::Ours;
        let reused = plan_path(&main, Some("wt"), "wt", &ours);
        assert_eq!(reused, Some((main.join("wt"), true)));
        let taken = |_: &Path| Slot::Taken;
        assert_eq!(plan_path(&main, Some("wt"), "wt", &taken), None);
        assert_eq!(plan_path(&main, Some("../x"), "x", &free), None);
        // Beside a nested folder that is taken (a kept copy is in it, R4B1): the first free one.
        let two = main.join(".claude").join("worktrees").join("x (2)");
        let two_taken = |p: &Path| {
            if same_path(p, &two) {
                Slot::Taken
            } else {
                Slot::Free
            }
        };
        let beside = plan_beside(&main, ".claude/worktrees/x", &two_taken);
        let three = main.join(".claude").join("worktrees").join("x (3)");
        let want = (three, false, ".claude/worktrees/x (3)".to_string());
        assert_eq!(beside, Some(want));
        assert_eq!(plan_beside(&main, ".claude/worktrees/x", &taken), None);
        // A sibling: the first free name.
        let parent = main.parent().unwrap().to_path_buf();
        let busy = [parent.join("feature"), parent.join("feature (2)")];
        let slot = |p: &Path| {
            if busy.iter().any(|b| same_path(b, p)) {
                Slot::Taken
            } else {
                Slot::Free
            }
        };
        let planned = plan_path(&main, None, "feature", &slot);
        assert_eq!(planned, Some((parent.join("feature (3)"), false)));
        assert_eq!(plan_path(&main, None, "feature", &taken), None);
    }

    #[test]
    fn worktree_tags_are_the_same_on_both_sides() {
        let key = crate::synckey::test_key();
        let origin = (PEER.to_string(), "c".repeat(16));
        let tag = wt_tag(&key, &origin);
        let label = format!("wt\n{PEER}\n{}", "c".repeat(16));
        assert_eq!(tag, key.vault_tag(&label));
        assert_eq!(tag.len(), 32);
        let other = (TEST_MACHINE.to_string(), "c".repeat(16));
        assert_ne!(wt_tag(&key, &other), tag);
    }

    #[test]
    fn which_worktrees_are_published() {
        let now = 10 * FRESH_MS;
        let old = Look {
            created: 1,
            at: 5,
            ..Look::default()
        };
        assert!(!qualifies(&old, now), "clean, pushed, unused and old");
        let cases = [
            Look {
                changes: 1,
                ..old.clone()
            },
            Look {
                unpushed: 2,
                ..old.clone()
            },
            Look {
                used: true,
                ..old.clone()
            },
            Look {
                window: true,
                ..old.clone()
            },
            Look {
                created: now - 1000,
                ..old.clone()
            },
        ];
        for l in &cases {
            assert!(qualifies(l, now), "{l:?}");
        }
        // At most 8, the newest activity first.
        let mut looks: Vec<Look> = (0..12)
            .map(|i| Look {
                changes: 1,
                at: i,
                ..old.clone()
            })
            .collect();
        looks.push(old.clone());
        let picked = pick(&looks, now);
        assert_eq!(picked, vec![11, 10, 9, 8, 7, 6, 5, 4]);
    }

    #[test]
    fn only_empty_ignored_files_let_a_copy_go() {
        let sizes = |rel: &str| -> Option<u64> {
            match rel {
                "empty.log" => Some(0),
                ".env" => Some(12),
                _ => None,
            }
        };
        assert!(clean_for_removal(b"", &sizes));
        assert!(clean_for_removal(b"!! empty.log\0", &sizes));
        assert!(!clean_for_removal(b"!! .env\0", &sizes));
        let folder = clean_for_removal(b"!! build/\0", &sizes);
        assert!(!folder, "an ignored folder");
        assert!(!clean_for_removal(b"?? new.txt\0", &sizes));
        assert!(!clean_for_removal(b" M a.txt\0!! empty.log\0", &sizes));
    }

    #[test]
    fn discovery_notes_worktrees_and_buries_the_gone_ones() {
        let Some((bare, dir)) = test_pushed("syncwt-disc") else {
            return;
        };
        let (core, base) = test_core("syncwt-disc-core");
        crate::syncstore::test_set_key(&core);
        let key = crate::syncstore::key(&core).unwrap();
        let loc = syncgit::test_loc(&dir);
        assert!(is_main_checkout(&dir, &loc.common));
        // A nested worktree (as Claude makes them) and a sibling one.
        let nested = dir.join(".claude").join("worktrees").join("x");
        let nested_s = display(&nested);
        let args = ["worktree", "add", "-q", "-b", "x", nested_s.as_str()];
        tgit(&dir, &args);
        let sibling = dir.with_file_name(format!("tp-svc-syncwt-sib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sibling);
        let sibling_s = display(&sibling);
        let args = ["worktree", "add", "-q", "-b", "y", sibling_s.as_str()];
        tgit(&dir, &args);
        assert!(!is_main_checkout(&nested, &loc.common));
        twrite(&sibling, "b.txt", b"new\n");
        let found = discover(&core, &nested).unwrap();
        // Both were made just now: both are published, the main checkout first.
        assert_eq!(found.len(), 3, "{found:?}");
        assert!(found[0].main);
        let main_wt = found[0].wt.clone();
        let x = on(&found, "x");
        assert_eq!(x.rel.as_deref(), Some(".claude/worktrees/x"));
        assert_eq!(x.main_wt, main_wt);
        let origin = (TEST_MACHINE.to_string(), x.wt.clone());
        assert_eq!(x.origin.as_ref(), Some(&origin));
        assert_eq!(x.wt_tag, Some(wt_tag(&key, &origin)));
        let y = on(&found, "y");
        assert_eq!(y.rel, None);
        assert_eq!(y.changes, 1);
        assert_eq!(published(&core).len(), 2);
        // repos.json keeps naming the main checkout: no flipping to a worktree.
        let main_entry = syncstore::RepoEntry {
            tags: vec!["ab".repeat(16)],
            top: display(&dir),
            common: display(&loc.common),
            wt: main_wt.clone(),
            hash: "sha1".to_string(),
            ..syncstore::RepoEntry::default()
        };
        let linked_entry = syncstore::RepoEntry {
            top: display(&nested),
            wt: x.wt.clone(),
            ..main_entry.clone()
        };
        syncstore::note_repo(&core, &x.repo_key, main_entry.clone());
        syncstore::note_repo(&core, &x.repo_key, linked_entry.clone());
        let known = syncstore::known_repos(&core);
        assert_eq!(known[0].top, main_entry.top);
        assert_eq!(known[0].wt, main_wt);
        // … unless the stored folder is gone.
        let gone_top = syncstore::RepoEntry {
            top: display(&base.join("gone")),
            ..main_entry.clone()
        };
        let other_key = "0123456789abcdef";
        syncstore::note_repo(&core, other_key, gone_top);
        syncstore::note_repo(&core, other_key, linked_entry.clone());
        let known = syncstore::known_repos(&core);
        let hit = known.iter().find(|e| e.top == linked_entry.top);
        assert!(hit.is_some(), "{known:?}");
        // A removed worktree becomes a tombstone.
        let args = ["worktree", "remove", "--force", sibling_s.as_str()];
        tgit(&dir, &args);
        let again = discover(&core, &dir).unwrap();
        assert_eq!(again.len(), 2);
        let gone = tombstones(&core);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].wt, y.wt);
        assert_eq!(gone[0].origin, (TEST_MACHINE.to_string(), y.wt.clone()));
        assert!(checkout(&core, &y.wt).is_none());
        reload(&core);
        assert_eq!(tombstones(&core), gone);
        // A copy may go only without files or commits the peer does not have.
        assert!(safe_to_remove(&nested, None).unwrap());
        twrite(&dir, ".git/info/exclude", b".env\n");
        twrite(&nested, ".env", b"TOKEN=synthetic\n");
        let kept = safe_to_remove(&nested, None).unwrap();
        assert!(!kept, "an ignored .env");
        std::fs::remove_file(nested.join(".env")).unwrap();
        assert!(safe_to_remove(&nested, None).unwrap());
        twrite(&nested, "c.txt", b"c\n");
        tgit(&nested, &["add", "-A"]);
        tgit(&nested, &["commit", "-q", "-m", "on x"]);
        let kept = safe_to_remove(&nested, None).unwrap();
        assert!(!kept, "a commit on no remote");
        let head = tgit(&nested, &["rev-parse", "HEAD"]);
        let gone_ok = safe_to_remove(&nested, Some(&head)).unwrap();
        assert!(gone_ok, "the peer has it");
        let _ = std::fs::remove_dir_all(&sibling);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_worktree_made_again_is_not_gone() {
        let (core, base) = test_core("syncwt-again");
        let top = base.join("app");
        let x = top.join(".claude").join("worktrees").join("x");
        let linked = entry(&x, &"b".repeat(16), false);
        note_checkout(&core, linked.clone());
        // It left `git worktree list`: a tombstone.
        bury_gone(&core, &linked.repo_key, &[], TEST_MACHINE, now_ms());
        assert_eq!(tombstones(&core).len(), 1);
        assert!(checkout(&core, &linked.wt).is_none());
        // Made again at the same place, git gives it the same id: it is here, not gone, and
        // noted as made again (R2B2), also after a later look.
        note_checkout(&core, linked.clone());
        assert!(tombstones(&core).is_empty());
        reload(&core);
        assert!(tombstones(&core).is_empty(), "saved");
        assert!(checkout(&core, &linked.wt).is_some_and(|c| c.remade_at.is_some()));
        note_checkout(&core, linked.clone());
        assert!(checkout(&core, &linked.wt).is_some_and(|c| c.remade_at.is_some()));
        // R2B3: kept after a removal there, also after a later look and a reload.
        mark_kept(&core, &linked.wt, 7);
        note_checkout(&core, linked.clone());
        reload(&core);
        assert_eq!(
            checkout(&core, &linked.wt).and_then(|c| c.kept_from),
            Some(7)
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn found_worktrees_are_published_and_their_links_go_with_them() {
        let Some((bare, dir)) = test_pushed("syncwt-pub") else {
            return;
        };
        let (core, base) = test_core("syncwt-pub-core");
        crate::syncstore::test_set_key(&core);
        let wt_dir = dir.with_file_name(format!("tp-svc-syncwt-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt_dir);
        let wt_s = display(&wt_dir);
        let add = ["worktree", "add", "-q", "-b", "w", wt_s.as_str()];
        tgit(&dir, &add);
        let is_wt = |c: &CheckoutEntry| same_path(Path::new(&c.top), &wt_dir);
        // A locked worktree (`git worktree add` locks one until its files are there) is not
        // touched.
        tgit(&dir, &["worktree", "lock", wt_s.as_str()]);
        let (found, young) = discover_ex(&core, &dir).unwrap();
        assert!(found.iter().all(|c| c.main), "{found:?}");
        assert!(!known_checkouts(&core).iter().any(is_wt));
        // A young lock: the folder is looked at again soon (R4S2); an old one is not.
        assert!(young, "locked just now");
        let locked = crate::syncpub::gitdir_of(&wt_dir).unwrap().join("locked");
        let file = std::fs::File::options().write(true).open(&locked);
        let long_ago = std::time::SystemTime::now() - Duration::from_secs(11 * 60);
        file.unwrap().set_modified(long_ago).unwrap();
        let (found, young) = discover_ex(&core, &dir).unwrap();
        assert!(found.iter().all(|c| c.main) && !young, "{found:?}");
        tgit(&dir, &["worktree", "unlock", wt_s.as_str()]);
        let found = discover(&core, &dir).unwrap();
        let w = found.iter().find(|c| is_wt(c)).cloned().unwrap();
        // Published at once (C6.1): as noted, with its worktree tag, in a folder of its own.
        publish_found(&core, &found);
        let views = crate::syncauto::link_views(&core);
        let link = views.iter().find(|v| v.wt == w.wt);
        let kind = link.map(|v| v.kind.as_str());
        assert_eq!(kind, Some("publish"), "{views:?}");
        let noted = checkout(&core, &w.wt).unwrap();
        assert!(crate::workspace::valid_ws(&noted.ws), "{noted:?}");
        assert_eq!(noted.tags.len(), 1);
        // Removed: a tombstone, and its link goes with it.
        tgit(&dir, &["worktree", "remove", "--force", wt_s.as_str()]);
        discover(&core, &dir).unwrap();
        assert_eq!(tombstones(&core).len(), 1);
        let views = crate::syncauto::link_views(&core);
        assert!(!views.iter().any(|v| v.wt == w.wt), "{views:?}");
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&base);
    }
}
