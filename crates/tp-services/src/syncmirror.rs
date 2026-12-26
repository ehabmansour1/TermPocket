//! The mirror (feature `syncMirror`, "work continues when the PC is off"): every computer keeps a
//! sealed catalogue of its repositories on the relay (a vault ref, relay 1.3); a computer that
//! mirrors another one finds or clones the repositories of that computer's catalogue and links
//! each copy to it for auto-sync.
//!
//! State: `<data>/sync/mirror.json` (the mirrored computers, the statuses of their repositories
//! and the version of this computer's catalogue). The thread `sync-mirror` puts the catalogue 10 s
//! after a change (on start, and again every 7 days), and runs a pass over the mirrored computers
//! on `sync.mirror.set`, on a vault push for one of their catalogues and every 10 minutes; a pass
//! works on one repository at a time. The lock `SyncCore::mirror` is a leaf.
//!
//! 2.4 (handoff, C6.4-C6.6): the catalogue lists its entries in priority order and adds the
//! published worktrees (`wts`) and the removed ones (`gone`); a pass copies only active entries
//! (unless `copyAll` or [Copy]), one clone a minute, makes the peer's worktrees in the copies and
//! removes a copy only on a tombstone, when it holds nothing the peer lacks.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::gitclone::{self, WtSpec};
use crate::params::opt_str;
use crate::svccore::{Caller, Core};
use crate::syncauto::{link_for_mirror_ex, LinkExtra, LinkView};
use crate::syncfmt::{self, clean_text, valid_machine, VAULT_BODY_MAX};
use crate::syncgit::{self, Wt};
use crate::synckey::SyncKey;
use crate::syncnet;
use crate::syncstore::{self, RepoEntry};
use crate::syncwt::{self, CheckoutEntry, Gone, Slot};
use crate::util::{
    atomic_write, display, hex, load_json, lock, now_ms, path_starts_with, same_path, sha256,
    str_of,
};
use crate::workspace::valid_ws;

const MIRROR_FILE: &str = "mirror.json";
/// The catalogue is put this long after a change …
const DEBOUNCE: Duration = Duration::from_secs(10);
/// … and again this often when nothing changed (the relay keeps it).
const KEEPALIVE_MS: u64 = 7 * 24 * 3600 * 1000;
/// Nothing happens before this long after the start (no keychain prompt at start).
const START_DELAY: Duration = Duration::from_secs(20);
/// The thread looks for work this often.
const SLICE: Duration = Duration::from_secs(1);
/// A pass runs at least this often; the sync key is asked for at most this often.
const PASS_EVERY: Duration = Duration::from_secs(600);
const KEY_EVERY: Duration = Duration::from_secs(600);
/// A failed put is tried again after this long (15 minutes when the relay refused it); a relay
/// without the vault after an hour.
const PUT_RETRY: Duration = Duration::from_secs(60);
const REFUSED_RETRY: Duration = Duration::from_secs(900);
const OLD_RELAY_RETRY: Duration = Duration::from_secs(3600);
/// Mirrored computers, and repositories per catalogue.
const PEERS_MAX: usize = 8;
const REPOS_MAX: usize = 128;
const NAME_MAX: usize = 64;
const TEXT_MAX: usize = 4096;
const BRANCH_MAX: usize = 255;
const NO_REMOTE: &str = "it has no remote to clone from";
const SELF: &str = "this computer cannot mirror itself";
const NO_HOME: &str = "give the folder for the copies (parent)";
const DAMAGED: &str = "the catalogue on your server cannot be read";
const NOT_COPIED: &str = "not copied yet";
const NO_COMMIT: &str = "the worktree's commit is not here yet";
const COPY_GONE: &str = "that copy is not here any more";
const NOT_A_WORKTREE: &str = "that copy is the repository's main checkout";
/// Worktrees and tombstones per catalogue (C6.4), entries asked for with [Copy].
const WTS_MAX: usize = 64;
const GONE_MAX: usize = 128;
const WANTED_MAX: usize = 256;
/// Without `copyAll`, entries used in the last 14 days are copied (and active ones, C6.6).
const ACTIVE_MS: u64 = 14 * 24 * 3600 * 1000;
/// Catalogue times are days: a repository in use does not change the catalogue every 10 minutes.
const DAY_MS: u64 = 24 * 3600 * 1000;
/// Clones (and the fetches of new worktrees) wait this long after each other (C6.6).
const CLONE_GAP: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 60 });

/// One repository of the mirror's last pass (`sync.mirror.get`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct RepoStatus {
    name: String,
    remote: String,
    /// waiting, cloning, copied, needs-token, error or skipped.
    state: String,
    ws: Option<String>,
    top: Option<String>,
    error: Option<String>,
    /// The repository's top folder on the peer (matches the catalogue entry across passes).
    peer_top: String,
    /// The key of the link this pass made.
    link: Option<String>,
    /// The peer's worktree id (`repos[].wt`, `wts[].wt`) and HEAD as last read.
    peer_wt: Option<String>,
    head: Option<String>,
    /// The key of the copy's link (also one made before).
    key: Option<String>,
    /// A problem row (C14): its kind, text, action and since when.
    problem: Option<String>,
    note: Option<String>,
    action: Option<String>,
    at: u64,
}

impl RepoStatus {
    fn of(repo: &CatRepo, state: &str) -> RepoStatus {
        RepoStatus {
            name: repo.name.clone(),
            remote: repo.remote.clone(),
            state: state.to_string(),
            peer_top: repo.top.clone(),
            peer_wt: repo.wt.clone(),
            head: repo.head.clone(),
            ..RepoStatus::default()
        }
    }

    fn failed(mut self, e: &SvcError) -> RepoStatus {
        self.state = state_of(e).to_string();
        self.error = Some(e.message.clone());
        let name = self.name.clone();
        match self.state.as_str() {
            "needs-token" => {
                let text = format!("{name}: not copied, it needs a GitHub sign-in.");
                self.problem("token", text, Some("signin"))
            }
            "error" => {
                let text = format!("{name}: not copied: {}", e.message);
                self.problem("clone", text, Some("retry"))
            }
            _ if e.message == NO_REMOTE => {
                let text = format!("{name}: not copied, it has no remote.");
                self.problem("noremote", text, None)
            }
            _ => self,
        }
    }

    /// "Not copied yet · [Copy]" (C6.6).
    fn not_copied(mut self) -> RepoStatus {
        self.state = "skipped".to_string();
        self.error = Some(NOT_COPIED.to_string());
        let text = format!("{}: not copied yet.", self.name);
        self.problem("notcopied", text, Some("copy"))
    }

    fn problem(mut self, kind: &str, text: String, action: Option<&str>) -> RepoStatus {
        self.problem = Some(kind.to_string());
        self.note = Some(text);
        self.action = action.map(str::to_string);
        self.at = now_ms();
        self
    }

    /// The same problem as on the last pass keeps its time (no change to save).
    fn since(mut self, prev: Option<&RepoStatus>) -> RepoStatus {
        let same = |p: &&RepoStatus| p.problem == self.problem && p.note == self.note;
        if let Some(p) = prev.filter(same) {
            self.at = p.at;
        }
        self
    }
}

/// The state of a repository that could not be mirrored.
fn state_of(e: &SvcError) -> &'static str {
    match e.code {
        "E_GIT_AUTH" => "needs-token",
        // A remote that cannot be cloned from here, or a copy linked to another computer.
        "E_BADPARAM" | "E_EXISTS" => "skipped",
        _ => "error",
    }
}

/// A mirrored computer (`mirror.json`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct PeerRec {
    machine_id: String,
    name: String,
    on: bool,
    /// Absolute: the clones go there.
    parent: String,
    since: u64,
    /// The keys of the links the mirror made (removed when it is turned off).
    links: Vec<String>,
    repos: Vec<RepoStatus>,
    /// Why its catalogue could not be read on the last pass.
    error: Option<String>,
    /// Its worktrees (C6.6) and tombstone rows, as the last pass left them.
    wts: Vec<RepoStatus>,
    /// The entries asked for with [Copy] (peer top folders, worktree ids).
    wanted: Vec<String>,
}

/// This computer's catalogue as last put.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
struct CatalogMark {
    ver: u64,
    at: u64,
    /// sha256 of the catalogue without its time.
    fp: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct MirrorFile {
    v: u32,
    peers: Vec<PeerRec>,
    catalog: CatalogMark,
}

/// The mirror's state (`SyncCore::mirror`).
#[derive(Default)]
pub(crate) struct MirrorState {
    loaded: bool,
    started: bool,
    peers: Vec<PeerRec>,
    catalog: CatalogMark,
    /// The catalogue changed at that time (it is put 10 s later).
    dirty: Option<Instant>,
    /// Repository top → (branch, HEAD) as last seen.
    heads: HashMap<String, (Option<String>, Option<String>)>,
    /// A pass is due; a pass is running.
    pass_due: bool,
    passing: bool,
    /// The relay keeps no copies (E_RELAY_OLD): why, and when to ask again.
    relay_note: Option<String>,
    old_until: Option<Instant>,
    /// When the last clone or fetch of a pass ended (they are 60 s apart, C6.6).
    last_download: Option<Instant>,
    /// The vault generation of the engine's last hello (R4S1).
    vault_gen: Option<u64>,
}

/// One repository of a catalogue.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CatRepo {
    /// The top folder's name (a folder name for the clone).
    name: String,
    /// Without credentials; "" without one.
    remote: String,
    /// The root commit.
    root: Option<String>,
    branch: Option<String>,
    head: Option<String>,
    /// The workspace that showed it there.
    ws: Option<String>,
    top: String,
    /// `[rootTag?, remoteTag?]`.
    tags: Vec<String>,
    /// 2.4: the main checkout's worktree id, its last upload, its last use (a day) and whether a
    /// terminal or a window has it open now.
    wt: Option<String>,
    last_up: Option<u64>,
    at: Option<u64>,
    active: bool,
}

/// One published worktree of a catalogue (C6.4).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CatWt {
    wt: String,
    origin: (String, String),
    wt_tag: String,
    main_wt: String,
    name: String,
    top: String,
    /// `/`-separated, relative to the main top, when nested.
    rel: Option<String>,
    branch: Option<String>,
    head: Option<String>,
    detached: bool,
    /// The merge-base with the upstream (or `origin/HEAD`) when commits are unpushed.
    base: Option<String>,
    unpushed: u32,
    changes: u32,
    ws: Option<String>,
    at: u64,
    last_up: Option<u64>,
    active: bool,
    /// The copy on the reading computer this worktree was made again from (R3B1).
    from: Option<String>,
    /// A copy kept after its worktree was removed (R3B3).
    kept: bool,
    /// When the worktree was made again with the id of a removed one (R3B4).
    remade: Option<u64>,
}

/// A computer's catalogue of repositories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Catalog {
    machine: String,
    name: String,
    os: String,
    at: u64,
    repos: Vec<CatRepo>,
    wts: Vec<CatWt>,
    gone: Vec<Gone>,
    /// The worktrees skipped for an unsafe `rel` (their names, for a problem row).
    bad: Vec<String>,
}

/// The vault label of a computer's catalogue.
fn catalog_label(machine: &str) -> String {
    format!("catalog\n{machine}")
}

// ---- storage ---------------------------------------------------------------------------------

fn file_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(MIRROR_FILE)
}

/// The state, with `mirror.json` loaded on first use.
fn state(core: &Core) -> MutexGuard<'_, MirrorState> {
    let mut st = lock(&core.sync.mirror);
    if !st.loaded {
        st.loaded = true;
        let file = load_file(core);
        st.peers = file.peers;
        st.catalog = file.catalog;
    }
    st
}

fn load_file(core: &Core) -> MirrorFile {
    let path = file_path(core);
    let value = match load_json(&path) {
        Ok(Some(v)) => v,
        Ok(None) => return MirrorFile::default(),
        Err(line) => {
            core.log(&line);
            return MirrorFile::default();
        }
    };
    let Ok(mut file) = serde_json::from_value::<MirrorFile>(value) else {
        core.log(&crate::util::quarantine(&path));
        return MirrorFile::default();
    };
    file.peers.retain(|p| valid_machine(&p.machine_id));
    file.peers.truncate(PEERS_MAX);
    for p in &mut file.peers {
        // A pass that was cut off.
        for r in &mut p.repos {
            if r.state == "cloning" {
                r.state = "waiting".to_string();
            }
        }
    }
    file
}

/// Writes `mirror.json` (with the state lock held: the writes stay in order).
fn save(core: &Core, st: &MirrorState) {
    let file = MirrorFile {
        v: 1,
        peers: st.peers.clone(),
        catalog: st.catalog.clone(),
    };
    let bytes = match serde_json::to_vec_pretty(&file) {
        Ok(bytes) => bytes,
        Err(e) => {
            core.log(&format!("sync-mirror: could not save its state: {e}"));
            return;
        }
    };
    if let Err(e) = atomic_write(&file_path(core), &bytes) {
        core.log(&format!("sync-mirror: could not save its state: {e}"));
    }
}

fn emit_changed(core: &Core) {
    core.emit_all("sync.mirror.changed", json!({}));
}

// ---- shapes ----------------------------------------------------------------------------------

fn repo_value(r: &RepoStatus) -> Value {
    let mut v = json!({"name": r.name, "remote": r.remote, "state": r.state});
    for (k, x) in [("ws", &r.ws), ("top", &r.top), ("error", &r.error)] {
        if let Some(x) = x {
            set_field(&mut v, k, Value::from(x.as_str()));
        }
    }
    v
}

fn peer_value(p: &PeerRec) -> Value {
    let repos: Vec<Value> = p.repos.iter().map(repo_value).collect();
    let mut v = json!({
        "machineId": p.machine_id, "name": p.name, "on": p.on, "parent": p.parent, "repos": repos,
    });
    if let Some(e) = &p.error {
        set_field(&mut v, "error", Value::from(e.as_str()));
    }
    v
}

/// The answer of `sync.mirror.get` (and `sync.mirror.set`).
fn mirror_value(st: &MirrorState) -> Value {
    let peers: Vec<Value> = st.peers.iter().map(peer_value).collect();
    let mut v = json!({ "peers": peers });
    if let Some(note) = &st.relay_note {
        set_field(&mut v, "error", Value::from(note.as_str()));
    }
    v
}

// ---- handlers --------------------------------------------------------------------------------

/// `sync.mirror.get {}` → `{peers:[{machineId, name, on, parent, repos:[{name, remote, state,
/// ws?, top?, error?}], error?}], error?}`.
pub(crate) fn get(core: &Arc<Core>, _p: &Value, _caller: &Caller) -> SvcResult {
    Ok(mirror_value(&state(core)))
}

/// `sync.mirror.set {peer:{machineId, name}, on, parent?}` → as `sync.mirror.get`. On: the
/// computer's repositories are copied here (into `parent`, by default `~/TermPocket
/// Projects/<name>`) and linked to it. Off: the links the mirror made go; the copies stay.
pub(crate) fn set(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let Some(peer) = p.get("peer").filter(|v| v.is_object()) else {
        return Err(SvcError::bad_param("peer"));
    };
    let machine = peer.get("machineId").and_then(Value::as_str);
    let Some(machine) = machine.filter(|m| valid_machine(m)) else {
        return Err(SvcError::bad_param("peer.machineId"));
    };
    if machine == core.machine_id()? {
        return Err(SvcError::new("E_BADPARAM", SELF));
    }
    let Some(on) = p.get("on").and_then(Value::as_bool) else {
        return Err(SvcError::bad_param("on"));
    };
    let name = clean_text(str_of(peer, "name").trim(), NAME_MAX);
    let name = name.trim().to_string();
    let given = opt_str(p, "parent")?.filter(|s| !s.is_empty());
    if given.is_some_and(|g| g.contains('\0') || !Path::new(g).is_absolute()) {
        return Err(SvcError::bad_param("parent"));
    }
    let (value, removed) = {
        let mut st = state(core);
        let s = &mut *st;
        let found = s.peers.iter().position(|r| r.machine_id == machine);
        let i = match found {
            Some(i) => i,
            None if s.peers.len() >= PEERS_MAX => {
                let msg = format!("at most {PEERS_MAX} computers can be mirrored");
                return Err(SvcError::new("E_LIMIT", msg));
            }
            None => {
                s.peers.push(PeerRec {
                    machine_id: machine.to_string(),
                    ..PeerRec::default()
                });
                s.peers.len() - 1
            }
        };
        let Some(rec) = s.peers.get_mut(i) else {
            return Err(SvcError::bad_param("peer"));
        };
        if !name.is_empty() {
            rec.name = name;
        }
        let shown = if rec.name.is_empty() {
            machine
        } else {
            rec.name.as_str()
        };
        let parent = match given {
            Some(g) => Some(g.to_string()),
            None if !rec.parent.is_empty() => Some(rec.parent.clone()),
            None => default_parent(shown).map(|p| display(&p)),
        };
        let Some(parent) = parent else {
            return Err(SvcError::new("E_BADPARAM", NO_HOME));
        };
        rec.parent = parent;
        let mut removed = Vec::new();
        if on && !rec.on {
            rec.since = now_ms();
        }
        if !on {
            removed = std::mem::take(&mut rec.links);
            rec.repos.clear();
            rec.wts.clear();
            rec.error = None;
        }
        rec.on = on;
        s.pass_due = s.pass_due || on;
        if on {
            // The relay may have been updated meanwhile: ask it again now, not within the hour.
            s.old_until = None;
        }
        save(core, s);
        (mirror_value(s), removed)
    };
    if !removed.is_empty() {
        crate::syncauto::unlink_keys(core, &removed);
    }
    let what = if on { "mirrors" } else { "stopped mirroring" };
    core.log(&format!("sync-mirror: {what} {machine}"));
    emit_changed(core);
    Ok(value)
}

/// `~/TermPocket Projects/<peer name>` (`%USERPROFILE%` on Windows).
fn default_parent(peer: &str) -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    let home = std::env::var_os(var).filter(|h| !h.is_empty())?;
    let folder = folder_name(peer).unwrap_or_else(|| "PC".to_string());
    Some(PathBuf::from(home).join("TermPocket Projects").join(folder))
}

// ---- hooks -----------------------------------------------------------------------------------

/// The known repositories changed (syncstore): the catalogue is put again.
pub(crate) fn catalog_dirty(core: &Core) {
    let mut st = lock(&core.sync.mirror);
    if st.dirty.is_none() {
        st.dirty = Some(Instant::now());
    }
}

/// A repository's branch and HEAD as a look at it found them (syncgit): a change is put in the
/// catalogue.
pub(crate) fn note_head(core: &Core, top: &str, branch: Option<&str>, head: Option<&str>) {
    let seen = (branch.map(str::to_string), head.map(str::to_string));
    {
        let mut st = lock(&core.sync.mirror);
        if st.heads.get(top) == Some(&seen) {
            return;
        }
        st.heads.insert(top.to_string(), seen);
        if st.dirty.is_none() {
            st.dirty = Some(Instant::now());
        }
    }
    // The server copy of that checkout is put again soon (PROTOCOL.md §10.15.2).
    crate::syncweb::note_head(core, top);
}

/// `{"op":"sync.vault","tag","ver","dev"}` from the engine (the relay's `{t:"vault"}`): a new
/// catalogue of a mirrored computer brings a pass. `{"op":"sync.vault","gen"}` (the vault
/// generation of the engine's hello): a new one brings a pass too, as the pushes sent while this
/// computer was away or asleep never came (R4S1).
pub(crate) fn on_vault_push(core: &Arc<Core>, msg: &Value) {
    if let Some(generation) = msg.get("gen").and_then(Value::as_u64) {
        let mut st = state(core);
        let mirrored = st.peers.iter().any(|p| p.on);
        if st.vault_gen != Some(generation) {
            st.vault_gen = Some(generation);
            if mirrored {
                st.pass_due = true;
            }
        }
        return;
    }
    let tag = str_of(msg, "tag");
    if !syncnet::valid_tag(tag) {
        return;
    }
    let Some(key) = syncstore::loaded_key(core) else {
        return;
    };
    let mut st = state(core);
    let ours = |p: &PeerRec| p.on && key.vault_tag(&catalog_label(&p.machine_id)) == tag;
    let hit = st.peers.iter().any(ours);
    if hit {
        st.pass_due = true;
    }
}

/// Starts the thread `sync-mirror` once.
pub(crate) fn start(core: &Arc<Core>) {
    {
        let mut st = state(core);
        if st.started {
            return;
        }
        st.started = true;
        // On start the catalogue is put once (the relay may have lost it).
        st.dirty = Some(Instant::now());
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("sync-mirror".to_string())
        .spawn(move || worker(&weak));
    if let Err(e) = spawned {
        state(core).started = false;
        core.log(&format!("sync-mirror: could not start: {e}"));
    }
}

// ---- the thread ------------------------------------------------------------------------------

fn worker(weak: &Weak<Core>) {
    let started = Instant::now();
    let mut next_key = started + START_DELAY;
    let mut next_pass = started + START_DELAY;
    let mut next_put = started + START_DELAY;
    let mut next_sweep = started + START_DELAY;
    let mut first_put = true;
    loop {
        std::thread::sleep(SLICE);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        let now = Instant::now();
        // Worktree discovery every 10 minutes while handoff is on (C6.1).
        if now >= next_sweep && crate::syncpub::flags(&core).on {
            next_sweep = now + PASS_EVERY;
            syncwt::spawn_sweep(&core);
        }
        if now < started + START_DELAY || syncnet::net_state(&core).state != "ok" {
            continue;
        }
        let key = match syncstore::loaded_key(&core) {
            Some(k) => k,
            None if now >= next_key => {
                next_key = now + KEY_EVERY;
                match syncstore::key(&core) {
                    Ok(k) => k,
                    Err(_) => continue,
                }
            }
            None => continue,
        };
        if state(&core).old_until.is_some_and(|t| now < t) {
            continue;
        }
        if now >= next_put && catalog_due(&core, now, first_put) {
            match publish(&core, &key, first_put) {
                Ok(()) => {
                    first_put = false;
                    // The relay keeps copies now (it was updated): `sync.mirror.get` says so.
                    if state(&core).relay_note.take().is_some() {
                        emit_changed(&core);
                    }
                }
                Err(e) => {
                    // A relay that cannot be reached is asked again soon; one that refused the
                    // catalogue (full, too large) is not asked every minute.
                    let offline = e.code == "E_SYNC_OFFLINE";
                    let wait = if offline { PUT_RETRY } else { REFUSED_RETRY };
                    next_put = now + wait;
                    put_failed(&core, &e, now);
                }
            }
        }
        let due = {
            let st = state(&core);
            let any = st.peers.iter().any(|p| p.on);
            any && !st.passing && (st.pass_due || now >= next_pass)
        };
        if due {
            next_pass = now + PASS_EVERY;
            spawn_pass(&core, key);
        }
    }
}

/// The catalogue is due: changed 10 s ago, the first put since the start, or 7 days old. Takes
/// the change.
fn catalog_due(core: &Core, now: Instant, first: bool) -> bool {
    let mut st = state(core);
    let waited = st.dirty.map(|d| now.saturating_duration_since(d));
    let changed = waited.is_some_and(|w| w >= DEBOUNCE);
    let stale = now_ms().saturating_sub(st.catalog.at) >= KEEPALIVE_MS;
    let due = changed || first || stale;
    if due {
        st.dirty = None;
    }
    due
}

/// A put failed: the change stays due; a relay without the vault is asked again in an hour.
fn put_failed(core: &Core, e: &SvcError, now: Instant) {
    let mut st = state(core);
    if st.dirty.is_none() {
        st.dirty = Some(now);
    }
    let old = e.code == "E_RELAY_OLD";
    let told = st.relay_note.as_deref() == Some(e.message.as_str());
    if old {
        st.old_until = Some(now + OLD_RELAY_RETRY);
        st.relay_note = Some(e.message.clone());
    }
    drop(st);
    if !told {
        core.log(&format!(
            "sync-mirror: the catalogue was not put: {}",
            e.message
        ));
    }
    if old && !told {
        emit_changed(core);
    }
}

/// Runs a pass over the mirrored computers on its own thread (one pass at a time).
fn spawn_pass(core: &Arc<Core>, key: Arc<SyncKey>) {
    {
        let mut st = state(core);
        if st.passing {
            return;
        }
        st.passing = true;
        st.pass_due = false;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("sync-mirror-pass".to_string())
        .spawn(move || run_pass(&weak, &key));
    if let Err(e) = spawned {
        state(core).passing = false;
        core.log(&format!("sync-mirror: could not start a pass: {e}"));
    }
}

fn run_pass(weak: &Weak<Core>, key: &SyncKey) {
    let Some(core) = weak.upgrade() else {
        return;
    };
    let machines: Vec<String> = {
        let st = state(&core);
        let on = st.peers.iter().filter(|p| p.on);
        on.map(|p| p.machine_id.clone()).collect()
    };
    // One `GET /vault` a pass: it names the sync device of each computer (relay 1.4).
    let listing = if machines.is_empty() {
        None
    } else {
        syncnet::vault_listing(&core).ok()
    };
    for machine in machines {
        if core.is_stopping() {
            break;
        }
        pass_peer(&core, key, &machine, listing.as_ref());
    }
    state(&core).passing = false;
}

// ---- this computer's catalogue ---------------------------------------------------------------

/// The folders in use here, for the C3 priority.
struct InUse {
    terminals: Vec<PathBuf>,
    windows: Vec<PathBuf>,
    claude: Vec<PathBuf>,
}

impl InUse {
    fn of(core: &Core) -> InUse {
        InUse {
            terminals: syncwt::terminal_folders(core),
            windows: syncwt::window_roots(core),
            claude: crate::syncclaude::last_cwds(core),
        }
    }

    /// The C3 rank of the checkout at `top` (`copy`: a mirror copy, linked to a peer).
    fn rank(&self, top: &Path, copy: bool) -> u8 {
        let inside = |list: &[PathBuf]| list.iter().any(|p| path_starts_with(p, top));
        let terminal = inside(&self.terminals);
        priority(terminal, inside(&self.windows), copy, inside(&self.claude))
    }
}

/// C3 priority, the lowest first: a live terminal folder, an open window, a mirror copy,
/// Claude's last folder, then the rest (by last use).
fn priority(terminal: bool, window: bool, copy: bool, claude: bool) -> u8 {
    let order = [terminal, window, copy, claude];
    let first = order.iter().position(|&hit| hit).unwrap_or(order.len());
    u8::try_from(first).unwrap_or(u8::MAX)
}

/// The day of a time (ms).
fn day(ms: u64) -> u64 {
    ms - ms % DAY_MS
}

/// The newest upload of the checkout `wt` in folder `ws` (its links).
fn last_up_of(views: &[LinkView], ws: &str, wt: &str) -> Option<u64> {
    let mine = views.iter().filter(|v| v.ws == ws && v.wt == wt);
    mine.filter_map(|v| v.last_up).max()
}

/// The checkout `wt` is a mirror copy (a pair link, not a publish link).
fn is_copy(views: &[LinkView], wt: &str) -> bool {
    views.iter().any(|v| v.wt == wt && v.kind != "publish")
}

/// This computer's catalogue: its known repositories that are still there, in C3 priority order
/// (then the most recently used first); with handoff on, also its published worktrees and
/// tombstones.
fn build_catalog(core: &Core) -> Result<Catalog, SvcError> {
    build_catalog_with(core, crate::syncpub::flags(core).on)
}

fn build_catalog_with(core: &Core, worktrees: bool) -> Result<Catalog, SvcError> {
    let machine = core.machine_id()?;
    let mut name = core.engine_host();
    if name.is_empty() {
        name = machine.clone();
    }
    let heads = lock(&core.sync.mirror).heads.clone();
    let in_use = InUse::of(core);
    let views = crate::syncauto::link_views(core);
    let mut ranked: Vec<(u8, u64, CatRepo)> = Vec::new();
    for e in syncstore::known_repos(core) {
        if ranked.len() >= REPOS_MAX {
            break;
        }
        let top = Path::new(&e.top);
        let Some(folder) = top.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        if !top.is_dir() {
            continue;
        }
        let (branch, head) = match heads.get(&e.top) {
            Some(seen) => seen.clone(),
            None => (
                e.branch.clone(),
                syncgit::rev_parse(top, "HEAD").ok().flatten(),
            ),
        };
        let raw = syncgit::remote_url(top, branch.as_deref()).ok().flatten();
        let remote = raw.map(|url| catalog_remote(&url));
        let rank = in_use.rank(top, is_copy(&views, &e.wt));
        let repo = CatRepo {
            name: folder,
            remote: remote.unwrap_or_default(),
            root: e.root.clone(),
            branch,
            head,
            ws: Some(e.ws.clone()).filter(|ws| valid_ws(ws)),
            top: e.top.clone(),
            tags: e.tags.clone(),
            wt: Some(e.wt.clone()).filter(|wt| syncwt::valid_id(wt)),
            last_up: last_up_of(&views, &e.ws, &e.wt),
            at: Some(day(e.last_seen)),
            active: rank < 2,
        };
        ranked.push((rank, e.last_seen, repo));
    }
    ranked.sort_by_key(|(rank, seen, _)| (*rank, Reverse(*seen)));
    let repos = ranked.into_iter().map(|(_, _, r)| r).collect();
    let (wts, gone) = if worktrees {
        let wts = catalog_wts(core, &in_use, &views);
        (wts, syncwt::tombstones(core))
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(Catalog {
        machine,
        name: clean_text(&name, NAME_MAX),
        os: std::env::consts::OS.to_string(),
        at: now_ms(),
        repos,
        wts,
        gone,
        bad: Vec::new(),
    })
}

/// The published worktrees of the catalogue (C6.4): at most 8 a repository and 64 in all, in C3
/// priority order (then the newest activity first).
fn catalog_wts(core: &Core, in_use: &InUse, views: &[LinkView]) -> Vec<CatWt> {
    let mut per_repo: HashMap<String, usize> = HashMap::new();
    let mut ranked: Vec<(u8, u64, CatWt)> = Vec::new();
    for (ck, at) in syncwt::published(core) {
        let (Some(origin), Some(wt_tag)) = (ck.origin.clone(), ck.wt_tag.clone()) else {
            continue;
        };
        let top = Path::new(&ck.top);
        let Some(name) = top.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let count = per_repo.entry(ck.repo_key.clone()).or_insert(0);
        if *count >= syncwt::PER_REPO || ranked.len() >= WTS_MAX || !top.is_dir() {
            continue;
        }
        *count += 1;
        let base = (ck.unpushed > 0).then(|| merge_base(top)).flatten();
        let rank = in_use.rank(top, is_copy(views, &ck.wt));
        let entry = CatWt {
            last_up: last_up_of(views, &ck.ws, &ck.wt),
            ws: Some(ck.ws).filter(|ws| valid_ws(ws)),
            wt: ck.wt,
            origin,
            wt_tag,
            main_wt: ck.main_wt,
            name,
            top: ck.top.clone(),
            rel: ck.rel,
            branch: ck.branch,
            head: ck.head,
            detached: ck.detached,
            base,
            unpushed: ck.unpushed,
            changes: ck.changes,
            at: day(at),
            active: rank < 2,
            from: ck.made_from,
            kept: ck.kept_from.is_some(),
            remade: ck.remade_at,
        };
        ranked.push((rank, at, entry));
    }
    ranked.sort_by_key(|(rank, at, _)| (*rank, Reverse(*at)));
    ranked.into_iter().map(|(_, _, w)| w).collect()
}

/// C6.4 `base`: [`syncgit::commits_base`], the same base "Upload with commits" bundles from (a
/// copy made at it gets the commits as a fast-forward).
fn merge_base(top: &Path) -> Option<String> {
    syncgit::commits_base(top).ok().flatten()
}

/// A remote URL as the catalogue carries it: never a password, and no user name except in an
/// `ssh://` address (there it is the account to sign in as, such as `git@`); `user@host:path`
/// and local paths stay as they are.
pub(crate) fn catalog_remote(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    if !scheme.to_ascii_lowercase().contains("ssh") {
        return syncgit::strip_userinfo(url);
    }
    let end = rest.find('/').unwrap_or(rest.len());
    let authority = rest.get(..end).unwrap_or_default();
    let Some(at) = authority.rfind('@') else {
        return url.to_string();
    };
    let user = authority.get(..at).unwrap_or_default();
    let user = user.split(':').next().unwrap_or_default();
    let host = rest.get(at + 1..).unwrap_or_default();
    if user.is_empty() {
        return format!("{scheme}://{host}");
    }
    format!("{scheme}://{user}@{host}")
}

/// A repository's JSON: the 2.3 fields as before, plus `wt`, `lastUp`, `at` and `active` (2.4).
fn repo_json(r: &CatRepo) -> Value {
    let mut v = json!({
        "name": r.name, "remote": r.remote, "root": r.root, "branch": r.branch, "head": r.head,
        "ws": r.ws, "top": r.top, "tags": r.tags,
    });
    if let Some(wt) = &r.wt {
        set_field(&mut v, "wt", Value::from(wt.as_str()));
    }
    for (k, x) in [("lastUp", r.last_up), ("at", r.at)] {
        if let Some(x) = x {
            set_field(&mut v, k, Value::from(x));
        }
    }
    if r.active {
        set_field(&mut v, "active", Value::Bool(true));
    }
    v
}

/// A worktree's JSON (C6.4): `{wt, origin:{machine, wt}, wtTag, mainWt, name, top, rel?,
/// branch?, head?, detached, base?, unpushed, changes, ws?, at, lastUp?, active?, from?, kept?,
/// remadeAt?}`.
fn wt_json(w: &CatWt) -> Value {
    let mut v = json!({
        "wt": w.wt, "origin": syncwt::origin_json(&w.origin), "wtTag": w.wt_tag,
        "mainWt": w.main_wt, "name": w.name, "top": w.top, "detached": w.detached,
        "unpushed": w.unpushed, "changes": w.changes, "at": w.at,
    });
    let texts = [
        ("rel", &w.rel),
        ("branch", &w.branch),
        ("head", &w.head),
        ("base", &w.base),
        ("ws", &w.ws),
    ];
    for (k, x) in texts {
        if let Some(x) = x {
            set_field(&mut v, k, Value::from(x.as_str()));
        }
    }
    if let Some(at) = w.last_up {
        set_field(&mut v, "lastUp", Value::from(at));
    }
    if w.active {
        set_field(&mut v, "active", Value::Bool(true));
    }
    if let Some(from) = &w.from {
        set_field(&mut v, "from", Value::from(from.as_str()));
    }
    if w.kept {
        set_field(&mut v, "kept", Value::Bool(true));
    }
    if let Some(at) = w.remade {
        set_field(&mut v, "remadeAt", Value::from(at));
    }
    v
}

/// The catalogue's JSON: `{v:1, machine:{id, name, os}, at, repos:[{name, remote, root, branch,
/// head, ws, top, tags, wt?, lastUp?, at?, active?}], wts?:[…], gone?:[{wt, origin, at}]}`.
fn catalog_json(c: &Catalog) -> Value {
    let repos: Vec<Value> = c.repos.iter().map(repo_json).collect();
    let machine = json!({"id": c.machine, "name": c.name, "os": c.os});
    let mut v = json!({"v": 1, "machine": machine, "at": c.at, "repos": repos});
    if !c.wts.is_empty() {
        let wts: Vec<Value> = c.wts.iter().map(wt_json).collect();
        set_field(&mut v, "wts", Value::Array(wts));
    }
    if !c.gone.is_empty() {
        let gone: Vec<Value> = c.gone.iter().map(syncwt::gone_json).collect();
        set_field(&mut v, "gone", Value::Array(gone));
    }
    v
}

/// The sealed catalogue and its fingerprint. Until it fits in a vault ref, worktrees go first
/// (the oldest `at` first), then repositories from the end; tombstones always stay.
fn seal_catalog(key: &SyncKey, tag: &str, mut c: Catalog) -> Result<(Vec<u8>, String), SvcError> {
    loop {
        let value = catalog_json(&c);
        let sealed = syncfmt::seal_vault(key, tag, value.to_string().as_bytes())?;
        let fits = sealed.len() <= VAULT_BODY_MAX;
        if fits || (c.repos.is_empty() && c.wts.is_empty()) {
            return Ok((sealed, fingerprint(value)));
        }
        if c.wts.is_empty() {
            let keep = c.repos.len() * 3 / 4;
            c.repos.truncate(keep);
        } else {
            drop_oldest(&mut c.wts);
        }
    }
}

/// Drops the quarter (at least one) of the worktrees with the oldest `at`; the others keep
/// their order.
fn drop_oldest(wts: &mut Vec<CatWt>) {
    let cut = (wts.len() / 4).max(1);
    let mut order: Vec<(u64, usize)> = wts.iter().enumerate().map(|(i, w)| (w.at, i)).collect();
    order.sort_unstable();
    let gone: BTreeSet<usize> = order.into_iter().take(cut).map(|(_, i)| i).collect();
    let mut i = 0;
    wts.retain(|_| {
        let keep = !gone.contains(&i);
        i += 1;
        keep
    });
}

/// The fingerprint of a catalogue: without its time, the upload times and the order of its
/// entries (the most recently used repository coming first is no change to put on the relay).
fn fingerprint(mut timeless: Value) -> String {
    set_field(&mut timeless, "at", Value::from(0));
    for (list, by) in [("repos", "top"), ("wts", "wt")] {
        let Some(items) = timeless.get_mut(list).and_then(Value::as_array_mut) else {
            continue;
        };
        for item in items.iter_mut() {
            if let Some(o) = item.as_object_mut() {
                o.remove("lastUp");
            }
        }
        items.sort_by_key(|r| str_of(r, by).to_string());
    }
    hex(&sha256(timeless.to_string().as_bytes()))
}

/// Puts the catalogue when it changed since the last put, when that is 7 days old, or `force`.
/// `E_STALE` (only after a lost `mirror.json`) is answered with the relay's version.
fn publish(core: &Core, key: &SyncKey, force: bool) -> Result<(), SvcError> {
    let catalog = build_catalog(core)?;
    let tag = key.vault_tag(&catalog_label(&catalog.machine));
    let count = catalog.repos.len();
    let (sealed, fp) = seal_catalog(key, &tag, catalog)?;
    let mark = state(core).catalog.clone();
    let old = now_ms().saturating_sub(mark.at) >= KEEPALIVE_MS;
    if !force && !old && mark.fp == fp {
        return Ok(());
    }
    let mut expect = mark.ver;
    for _ in 0..3 {
        match syncnet::vault_put(core, &tag, expect, &sealed, &[], &[])? {
            Ok(ver) => {
                let mut st = state(core);
                st.catalog = CatalogMark {
                    ver,
                    at: now_ms(),
                    fp,
                };
                save(core, &st);
                drop(st);
                core.log(&format!(
                    "sync-mirror: put the catalogue ({count} repositories)"
                ));
                return Ok(());
            }
            Err(ver) => expect = ver,
        }
    }
    let msg = "the catalogue on your server kept changing";
    Err(SvcError::new("E_STALE", msg))
}

// ---- another computer's catalogue ------------------------------------------------------------

/// A folder name for a clone: control characters and Windows' forbidden ones become '-', no
/// dots or spaces at the end, '_' before a device name; `None` when nothing is left.
fn folder_name(raw: &str) -> Option<String> {
    let bad = |c: char| c.is_control() || "<>:\"/\\|?*".contains(c);
    let cleaned: String = raw.chars().map(|c| if bad(c) { '-' } else { c }).collect();
    let cut: String = cleaned.trim().chars().take(NAME_MAX).collect();
    let name = cut.trim_end_matches(['.', ' ']);
    if name.is_empty() {
        return None;
    }
    let stem = name.split('.').next().unwrap_or_default();
    let base = stem.to_ascii_uppercase();
    let numbered = base.len() == 4 && base.as_bytes().get(3).is_some_and(u8::is_ascii_digit);
    let port = numbered && (base.starts_with("COM") || base.starts_with("LPT"));
    if port || matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return Some(format!("_{name}"));
    }
    Some(name.to_string())
}

/// Text without control characters, at most `max` bytes (`None` when it is longer or empty).
fn plain_text(v: &Value, key: &str, max: usize) -> Option<String> {
    let text = v.get(key)?.as_str()?;
    let ok = !text.is_empty() && text.len() <= max && !text.chars().any(char::is_control);
    ok.then(|| text.to_string())
}

/// One checked repository of a catalogue (`None`: dropped).
fn parse_repo(v: &Value) -> Option<CatRepo> {
    let name = folder_name(str_of(v, "name"))?;
    let top = plain_text(v, "top", TEXT_MAX)?;
    let list = v.get("tags").and_then(Value::as_array)?;
    let texts = list.iter().filter_map(Value::as_str);
    let valid = texts.filter(|t| syncnet::valid_tag(t));
    let tags: Vec<String> = valid.take(2).map(str::to_string).collect();
    if tags.is_empty() {
        return None;
    }
    let oid = |k: &str| plain_text(v, k, 64).filter(|o| syncgit::valid_oid(o));
    let ws = Some(str_of(v, "ws")).filter(|ws| valid_ws(ws));
    let wt = Some(str_of(v, "wt")).filter(|wt| syncwt::valid_id(wt));
    Some(CatRepo {
        name,
        remote: plain_text(v, "remote", TEXT_MAX).unwrap_or_default(),
        root: oid("root"),
        branch: plain_text(v, "branch", BRANCH_MAX),
        head: oid("head"),
        ws: ws.map(str::to_string),
        top,
        tags,
        wt: wt.map(str::to_string),
        last_up: v.get("lastUp").and_then(Value::as_u64),
        at: v.get("at").and_then(Value::as_u64),
        active: v.get("active").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// One read worktree of a catalogue: `None` when dropped, `Err(name)` when its `rel` is not a
/// safe relative path (a problem row, C6.4).
fn parse_wt(v: &Value) -> Option<Result<CatWt, String>> {
    let wt = str_of(v, "wt");
    let main_wt = str_of(v, "mainWt");
    let wt_tag = str_of(v, "wtTag");
    let ids = syncwt::valid_id(wt) && syncwt::valid_id(main_wt);
    if !ids || !syncnet::valid_tag(wt_tag) {
        return None;
    }
    let origin = v.get("origin").and_then(syncwt::parse_origin)?;
    let name = folder_name(str_of(v, "name"))?;
    let top = plain_text(v, "top", TEXT_MAX)?;
    let rel = plain_text(v, "rel", TEXT_MAX);
    if rel.as_deref().is_some_and(|r| !syncwt::valid_rel(r)) {
        return Some(Err(name));
    }
    let oid = |k: &str| plain_text(v, k, 64).filter(|o| syncgit::valid_oid(o));
    let count = |k: &str| {
        let n = v.get(k).and_then(Value::as_u64).unwrap_or(0);
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    let ws = Some(str_of(v, "ws")).filter(|ws| valid_ws(ws));
    Some(Ok(CatWt {
        wt: wt.to_string(),
        origin,
        wt_tag: wt_tag.to_string(),
        main_wt: main_wt.to_string(),
        name,
        top,
        rel,
        branch: plain_text(v, "branch", BRANCH_MAX),
        head: oid("head"),
        detached: v.get("detached").and_then(Value::as_bool).unwrap_or(false),
        base: oid("base"),
        unpushed: count("unpushed"),
        changes: count("changes"),
        ws: ws.map(str::to_string),
        at: v.get("at").and_then(Value::as_u64).unwrap_or(0),
        last_up: v.get("lastUp").and_then(Value::as_u64),
        active: v.get("active").and_then(Value::as_bool).unwrap_or(false),
        from: Some(str_of(v, "from"))
            .filter(|f| syncwt::valid_id(f))
            .map(str::to_string),
        kept: v.get("kept").and_then(Value::as_bool).unwrap_or(false),
        remade: v.get("remadeAt").and_then(Value::as_u64),
    }))
}

/// A catalogue as `machine` put it (`None`: not one, or another computer's). A 2.3 catalogue
/// has no `wts` and no `gone`.
fn parse_catalog(v: &Value, machine: &str) -> Option<Catalog> {
    if v.get("v").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    let m = v.get("machine")?;
    if str_of(m, "id") != machine {
        return None;
    }
    let list = v.get("repos")?.as_array()?;
    let repos = list.iter().filter_map(parse_repo).take(REPOS_MAX).collect();
    let empty = Vec::new();
    let (mut wts, mut bad) = (Vec::new(), Vec::new());
    let listed = v.get("wts").and_then(Value::as_array).unwrap_or(&empty);
    for item in listed.iter().take(WTS_MAX) {
        match parse_wt(item) {
            Some(Ok(w)) => wts.push(w),
            Some(Err(name)) => bad.push(name),
            None => {}
        }
    }
    let gone_list = v.get("gone").and_then(Value::as_array).unwrap_or(&empty);
    let gone = gone_list.iter().filter_map(syncwt::gone_of).take(GONE_MAX);
    Some(Catalog {
        machine: machine.to_string(),
        name: clean_text(str_of(m, "name"), NAME_MAX),
        os: clean_text(str_of(m, "os"), 16),
        at: v.get("at").and_then(Value::as_u64).unwrap_or(0),
        repos,
        wts,
        gone: gone.collect(),
        bad,
    })
}

/// The catalogue `machine` put (`None`: none yet).
fn read_catalog(
    core: &Core,
    key: &SyncKey,
    machine: &str,
    listing: Option<&syncnet::VaultListing>,
) -> Result<Option<Catalog>, SvcError> {
    let tag = key.vault_tag(&catalog_label(machine));
    let Some(found) = syncnet::vault_get(core, &tag)? else {
        return Ok(None);
    };
    // Relay 1.4 names the sync device of each computer (the pass's listing): a catalogue that
    // another device wrote (a browser, say) is not used. Without a listing (a passing error) it
    // is read as before.
    let theirs = Some(found.dev.as_str());
    if listing.is_some_and(|l| l.web && l.dev_of(machine) != theirs) {
        return Ok(None);
    }
    let plain = syncfmt::open_vault(key, &tag, &found.body)?;
    let damaged = || SvcError::new("E_SYNC_DAMAGED", DAMAGED);
    let value: Value = serde_json::from_slice(&plain).map_err(|_| damaged())?;
    parse_catalog(&value, machine).map(Some).ok_or_else(damaged)
}

// ---- a pass ----------------------------------------------------------------------------------

/// The record of a mirrored computer that is on.
fn peer_on(core: &Core, machine: &str) -> Option<PeerRec> {
    let st = state(core);
    let found = st.peers.iter().find(|p| p.machine_id == machine && p.on);
    found.cloned()
}

/// Changes the record of a mirrored computer; saves and announces when something changed.
fn note_peer(core: &Core, machine: &str, change: impl FnOnce(&mut PeerRec)) {
    let changed = {
        let mut st = state(core);
        let s = &mut *st;
        let Some(p) = s.peers.iter_mut().find(|p| p.machine_id == machine) else {
            return;
        };
        let before = p.clone();
        change(p);
        let changed = *p != before;
        if changed {
            save(core, s);
        }
        changed
    };
    if changed {
        emit_changed(core);
    }
}

/// What one pass over a mirrored computer shares.
struct PassCtx<'a> {
    peer: &'a PeerRec,
    known: &'a [RepoEntry],
    views: &'a [LinkView],
    /// This computer's id, `copyAll` (C6.6) and the time of the pass.
    me: String,
    copy_all: bool,
    now: u64,
}

impl PassCtx<'_> {
    /// The download policy for an entry (`what`: its peer top folder or worktree id).
    fn wants(&self, active: bool, at: Option<u64>, what: &str) -> bool {
        let asked = self.peer.wanted.iter().any(|w| w == what);
        wanted(self.copy_all, active, at, asked, self.now)
    }

    /// The peer's name as the problem rows show it.
    fn peer_name(&self) -> &str {
        if self.peer.name.is_empty() {
            &self.peer.machine_id
        } else {
            &self.peer.name
        }
    }
}

/// The download policy (C6.6): everything with `copyAll`; else the entries with a terminal or a
/// window, those used in the last 14 days, those asked for with [Copy], and those of a 2.3
/// catalogue (no `at`).
fn wanted(copy_all: bool, active: bool, at: Option<u64>, asked: bool, now: u64) -> bool {
    let recent = at.is_none_or(|at| now.saturating_sub(at) < ACTIVE_MS);
    copy_all || active || asked || recent
}

/// How long a download still waits (C6.6): `gap` after the last one, and while uploads wait for
/// the speed limit (`busy`).
fn download_wait(
    last: Option<Instant>,
    now: Instant,
    gap: Duration,
    busy: bool,
) -> Option<Duration> {
    if busy {
        return Some(SLICE);
    }
    let left = gap.saturating_sub(now.saturating_duration_since(last?));
    (!left.is_zero()).then_some(left)
}

/// Uploads other than seeding wait for the speed limit now (C4.2): downloads wait meanwhile.
fn uploads_busy(core: &Core) -> bool {
    crate::syncpace::uploads_waiting(core)
}

/// Waits for this pass's turn to download; false when TermPocket stops meanwhile.
fn wait_turn(core: &Core) -> bool {
    loop {
        let last = state(core).last_download;
        let busy = uploads_busy(core);
        let Some(left) = download_wait(last, Instant::now(), CLONE_GAP, busy) else {
            return true;
        };
        if core.is_stopping() {
            return false;
        }
        std::thread::sleep(left.min(SLICE));
    }
}

/// A download ended (the next one waits 60 s).
fn downloaded(core: &Core) {
    state(core).last_download = Some(Instant::now());
}

/// Mirrors one computer: reads its catalogue, then works through its repositories one at a time
/// (in the catalogue's priority order), then its worktrees and tombstones.
fn pass_peer(
    core: &Arc<Core>,
    key: &SyncKey,
    machine: &str,
    listing: Option<&syncnet::VaultListing>,
) {
    let Some(peer) = peer_on(core, machine) else {
        return;
    };
    let catalog = match read_catalog(core, key, machine, listing) {
        Ok(Some(c)) => c,
        Ok(None) => {
            note_peer(core, machine, |p| p.error = None);
            return;
        }
        Err(e) => {
            note_peer(core, machine, |p| p.error = Some(e.message));
            return;
        }
    };
    let known = syncstore::known_repos(core);
    let views = crate::syncauto::link_views(core);
    let cx = PassCtx {
        peer: &peer,
        known: &known,
        views: &views,
        me: core.machine_id().unwrap_or_default(),
        copy_all: crate::syncpub::flags(core).copy_all,
        now: now_ms(),
    };
    let pairs = peer.repos.iter().map(|r| (r.peer_top.as_str(), r));
    let before: HashMap<&str, &RepoStatus> = pairs.collect();
    let mut list: Vec<RepoStatus> = Vec::with_capacity(catalog.repos.len());
    for repo in &catalog.repos {
        let kept = before.get(repo.top.as_str()).copied().cloned();
        list.push(kept.unwrap_or_else(|| RepoStatus::of(repo, "waiting")));
    }
    let first = list.clone();
    note_peer(core, machine, |p| {
        if p.on {
            p.error = None;
            p.repos = first;
        }
    });
    for (i, repo) in catalog.repos.iter().enumerate() {
        if core.is_stopping() || peer_on(core, machine).is_none() {
            return;
        }
        let cloning = || note_peer(core, machine, |p| set_state(p, i, "cloning"));
        let prev = before.get(repo.top.as_str()).copied();
        let status = mirror_repo(core, &cx, repo, list.get(i), &cloning);
        let status = status.since(prev);
        if let Some(slot) = list.get_mut(i) {
            slot.clone_from(&status);
        }
        let mut orphan: Option<String> = None;
        note_peer(core, machine, |p| {
            if !p.on {
                // Turned off while this repository was being copied: its new link goes too.
                orphan = status.link;
                return;
            }
            if let Some(link) = &status.link {
                if !p.links.contains(link) {
                    p.links.push(link.clone());
                }
            }
            if let Some(slot) = p.repos.get_mut(i) {
                *slot = status;
            }
        });
        if let Some(key) = orphan {
            crate::syncauto::unlink_keys(core, &[key]);
            return;
        }
    }
    if core.is_stopping() {
        return;
    }
    let (mut rows, mut unlinked) = mirror_wts(core, &cx, &catalog, &list);
    keep_used(&mut unlinked, &rows);
    let (buried, gone) = bury(core, &cx, &catalog);
    rows.extend(buried);
    for key in gone {
        if !unlinked.contains(&key) {
            unlinked.push(key);
        }
    }
    if !unlinked.is_empty() {
        crate::syncauto::unlink_keys(core, &unlinked);
    }
    let mut orphans: Vec<String> = Vec::new();
    note_peer(core, machine, |p| {
        let made = rows.iter().filter_map(|r| r.link.clone());
        if !p.on {
            orphans = made.collect();
            return;
        }
        for link in made {
            if !p.links.contains(&link) {
                p.links.push(link);
            }
        }
        p.links.retain(|k| !unlinked.contains(k));
        p.wts = rows;
    });
    if !orphans.is_empty() {
        crate::syncauto::unlink_keys(core, &orphans);
    }
}

/// A link a row of this pass uses stays: one made again (a new copy in the folder of an old one,
/// R3B4), or one a later row took over (R4B2: it is not new then).
fn keep_used(unlinked: &mut Vec<String>, rows: &[RepoStatus]) {
    unlinked.retain(|k| !rows.iter().any(|r| r.key.as_ref() == Some(k)));
}

fn set_state(p: &mut PeerRec, i: usize, state: &str) {
    if let Some(r) = p.repos.get_mut(i) {
        r.state = state.to_string();
        r.error = None;
    }
}

/// A copy of the repository here: the copy linked to the peer's checkout (`linked`, C6.6), a
/// known repository with one of its tags (the same root commit or remote), else the folder this
/// mirror made last time. (top, the folder that showed it).
fn local_copy(
    linked: Option<(PathBuf, Option<String>)>,
    repo: &CatRepo,
    known: &[RepoEntry],
    prev: Option<&RepoStatus>,
) -> Option<(PathBuf, Option<String>)> {
    if linked.is_some() {
        return linked;
    }
    let same = |e: &&RepoEntry| e.tags.iter().any(|t| repo.tags.contains(t));
    let there = |e: &&RepoEntry| same(e) && Path::new(&e.top).is_dir();
    let hit = known.iter().find(there);
    if let Some(e) = hit {
        let ws = Some(e.ws.clone()).filter(|ws| valid_ws(ws));
        return Some((PathBuf::from(&e.top), ws));
    }
    let prev = prev?;
    let top = prev.top.as_ref().filter(|t| Path::new(t).is_dir())?;
    Some((PathBuf::from(top), prev.ws.clone()))
}

/// The copy here whose link takes the peer's checkout `peer_wt` (C6.6): (top, its folder).
fn linked_copy(
    core: &Core,
    cx: &PassCtx,
    peer_wt: Option<&str>,
) -> Option<(PathBuf, Option<String>)> {
    let peer_wt = peer_wt?;
    let theirs = |v: &&LinkView| v.peer_machine == cx.peer.machine_id;
    let mut found = cx.views.iter().filter(theirs);
    let hit = found.find(|v| v.peer_wt.as_deref() == Some(peer_wt))?;
    let top = local_top(core, cx.known, &hit.wt)?;
    Some((top, Some(hit.ws.clone()).filter(|ws| valid_ws(ws))))
}

/// The folder of the checkout `wt` here (checkouts.json, else repos.json), when it is there.
fn local_top(core: &Core, known: &[RepoEntry], wt: &str) -> Option<PathBuf> {
    let noted = syncwt::checkout(core, wt).map(|c| c.top);
    let repo = || known.iter().find(|e| e.wt == wt).map(|e| e.top.clone());
    let top = PathBuf::from(noted.or_else(repo)?);
    top.is_dir().then_some(top)
}

/// One repository of the peer's catalogue: a copy here (its linked copy, one found by its tags,
/// the one made last time, or a new clone on the peer's branch when the download policy wants
/// it), linked to the peer.
fn mirror_repo(
    core: &Arc<Core>,
    cx: &PassCtx,
    repo: &CatRepo,
    prev: Option<&RepoStatus>,
    cloning: &dyn Fn(),
) -> RepoStatus {
    let out = RepoStatus::of(repo, "waiting");
    let linked = linked_copy(core, cx, repo.wt.as_deref());
    let (top, ws) = match local_copy(linked, repo, cx.known, prev) {
        Some(found) => found,
        None if repo.remote.is_empty() => {
            let e = SvcError::new("E_BADPARAM", NO_REMOTE);
            return out.failed(&e);
        }
        None if !cx.wants(repo.active, repo.at, &repo.top) => return out.not_copied(),
        None => {
            if !wait_turn(core) {
                return out;
            }
            cloning();
            let parent = Path::new(&cx.peer.parent);
            let (name, remote) = (&repo.name, &repo.remote);
            let branch = repo.branch.as_deref();
            let proxy = crate::syncpace::proxy_port(core);
            let made = gitclone::clone_for_mirror(core, parent, name, remote, branch, proxy);
            downloaded(core);
            match made {
                Ok(top) => (top, None),
                Err(e) => return out.failed(&e),
            }
        }
    };
    let extra = LinkExtra {
        peer_wt: repo.wt.clone(),
        peer_top: Some(repo.top.clone()),
        ..LinkExtra::default()
    };
    let peer_ws = repo.ws.as_deref();
    let place = (top.as_path(), ws.as_deref());
    link_status(core, cx, out, place, peer_ws, extra)
}

/// Links the copy at `top` (in its folder `ws`) to the peer and says so in `out`.
fn link_status(
    core: &Arc<Core>,
    cx: &PassCtx,
    mut out: RepoStatus,
    (top, ws): (&Path, Option<&str>),
    peer_ws: Option<&str>,
    extra: LinkExtra,
) -> RepoStatus {
    match link_in(core, ws, top, cx.peer, peer_ws, extra) {
        Ok((ws, key, new)) => {
            out.state = "copied".to_string();
            out.ws = Some(ws);
            out.top = Some(display(top));
            out.link = new.then(|| key.clone());
            out.key = Some(key);
            out
        }
        Err(e) => {
            let mut failed = out.failed(&e);
            failed.top = Some(display(top));
            failed
        }
    }
}

/// Links the copy at `top` to the peer (C6.5), in the folder `ws` that showed it (else the copy
/// is opened as a folder of its own). (folder, link key, new).
fn link_in(
    core: &Arc<Core>,
    ws: Option<&str>,
    top: &Path,
    peer: &PeerRec,
    peer_ws: Option<&str>,
    extra: LinkExtra,
) -> Result<(String, String, bool), SvcError> {
    let root = display(top);
    let them = (peer.machine_id.as_str(), peer.name.as_str());
    if let Some(w) = ws.and_then(|ws| core.workspace_by_id(ws).ok()) {
        match link_for_mirror_ex(core, &w, &root, them, peer_ws, extra.clone()) {
            Ok((key, new)) => return Ok((w.ws.clone(), key, new)),
            Err(e) if e.code == "E_EXISTS" => return Err(e),
            Err(_) => {}
        }
    }
    // A copy's folder stays out of Recent and the switcher until it is opened (C3).
    let ws = crate::workspace::open_hidden(core, top)?;
    let w = core.workspace_by_id(&ws)?;
    let (key, new) = link_for_mirror_ex(core, &w, &root, them, peer_ws, extra)?;
    Ok((w.ws.clone(), key, new))
}

// ---- the peer's worktrees (C6.6) -------------------------------------------------------------

/// The status row of one of the peer's worktrees.
fn wt_status(w: &CatWt, state: &str) -> RepoStatus {
    RepoStatus {
        name: w.name.clone(),
        state: state.to_string(),
        peer_top: w.top.clone(),
        peer_wt: Some(w.wt.clone()),
        head: w.head.clone(),
        ..RepoStatus::default()
    }
}

/// The link of a worktree copy: the peer's worktree, its tag and origin (C6.5).
fn wt_extra(w: &CatWt) -> LinkExtra {
    LinkExtra {
        peer_wt: Some(w.wt.clone()),
        peer_top: Some(w.top.clone()),
        origin: Some(w.origin.clone()),
        tags: Some(vec![w.wt_tag.clone()]),
    }
}

/// The copy here of the repository whose main checkout is the peer's `main_wt` (this pass's
/// statuses of the catalogue's repositories).
fn main_copy(catalog: &Catalog, repos: &[RepoStatus], main_wt: &str) -> Option<PathBuf> {
    let same = |r: &CatRepo| r.wt.as_deref() == Some(main_wt);
    let i = catalog.repos.iter().position(same)?;
    let s = repos.get(i).filter(|s| s.state == "copied")?;
    s.top.as_deref().map(PathBuf::from)
}

/// The peer's worktrees, in the catalogue's order: one made here first is linked to its
/// checkout here (or reported gone); the others get a copy in the main copy of their
/// repository, when that is linked and the download policy wants them. (rows, the keys of the
/// links that went).
fn mirror_wts(
    core: &Arc<Core>,
    cx: &PassCtx,
    catalog: &Catalog,
    repos: &[RepoStatus],
) -> (Vec<RepoStatus>, Vec<String>) {
    let (mut rows, mut unlinked) = (Vec::new(), Vec::new());
    let before = &cx.peer.wts;
    for w in &catalog.wts {
        if core.is_stopping() {
            break;
        }
        let prev = before.iter().find(|s| s.peer_wt.as_ref() == Some(&w.wt));
        let home = w.origin.0 == cx.me;
        let here = syncwt::checkout(core, &w.origin.1).filter(|c| Path::new(&c.top).is_dir());
        let status = match (home, here) {
            (true, Some(ck)) if takes_link(cx, &ck, w) => {
                let out = wt_status(w, "waiting");
                let ws = Some(ck.ws.as_str()).filter(|ws| valid_ws(ws));
                let place = (Path::new(&ck.top), ws);
                link_status(core, cx, out, place, w.ws.as_deref(), wt_extra(w))
            }
            // A worktree made here again with the id of a removed one: the peer's copy on
            // another branch, or one it kept, is of the removed one (R2B2): a link to it goes
            // (R3B3).
            (true, Some(_)) => {
                let keys = crate::syncauto::link_keys_of(core, &cx.peer.machine_id, &w.wt);
                for key in keys {
                    if !unlinked.contains(&key) {
                        unlinked.push(key);
                    }
                }
                let (peer, name) = (cx.peer_name(), &w.name);
                let b = w.branch.as_deref().unwrap_or_default();
                let text = format!("{peer} has an older copy of worktree {name}, on branch {b}.");
                wt_status(w, "waiting").problem("worktree", text, None)
            }
            (true, None) if !cx.peer.wanted.contains(&w.wt) => {
                let (peer, name) = (cx.peer_name(), &w.name);
                let text = format!("{peer} has a copy of worktree {name}, which is gone here.");
                wt_status(w, "skipped").problem("worktree", text, Some("copy"))
            }
            _ => match main_copy(catalog, repos, &w.main_wt) {
                Some(main_top) => mirror_wt(core, cx, w, &main_top, prev, &mut unlinked),
                None => wt_status(w, "waiting"),
            },
        };
        rows.push(status.since(prev));
    }
    for name in &catalog.bad {
        let peer = cx.peer_name();
        let text = format!("Worktree {name} of {peer} was not copied: its folder is not safe.");
        let row = RepoStatus {
            name: name.clone(),
            state: "skipped".to_string(),
            ..RepoStatus::default()
        };
        let same = |s: &&RepoStatus| s.peer_wt.is_none() && s.name == *name;
        let prev = before.iter().find(same);
        rows.push(row.problem("worktree", text, None).since(prev));
    }
    (rows, unlinked)
}

/// The checkout `ck` made here takes the link to the peer's copy `w` of it when it has that link
/// already, when it is on the copy's branch (or the copy is detached), or when it was never made
/// again: git gives a new worktree the id of a removed one, and a copy of the old one must not
/// switch the new one to its branch. A copy that switched branches before its first link is
/// still this worktree's. A copy the peer kept is not, but for one this worktree was made again
/// from.
fn takes_link(cx: &PassCtx, ck: &CheckoutEntry, w: &CatWt) -> bool {
    // A copy the peer kept after this worktree was removed is of the removed one: it is taken
    // only on purpose, with [Make it again] (R3B3).
    if w.kept {
        let made_from = ck.made_from.as_deref() == Some(w.wt.as_str());
        return made_from || cx.peer.wanted.contains(&w.wt);
    }
    let theirs = |v: &LinkView| v.peer_machine == cx.peer.machine_id && v.wt == ck.wt;
    let to_copy = |v: &LinkView| v.peer_wt.as_deref() == Some(w.wt.as_str());
    let linked = cx.views.iter().any(|v| theirs(v) && to_copy(v));
    linked || w.detached || w.branch == ck.branch || ck.remade_at.is_none()
}

/// A worktree's path as git keeps it ('/'-separated, also on Windows): git finds a worktree
/// whose folders are gone only by that text.
fn git_form(path: &Path) -> PathBuf {
    if cfg!(windows) {
        return PathBuf::from(display(path).replace('\\', "/"));
    }
    path.to_path_buf()
}

/// A listed worktree whose folder is not there any more (deleted by hand): git keeps it until
/// it prunes it, but its folder may take a new worktree.
fn stale(l: &Wt) -> bool {
    let meta = std::fs::symlink_metadata(&l.path);
    !l.main && meta.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// What is at `p` for a new worktree on `branch`: free (missing or empty), a listed worktree on
/// that branch (reused), or taken.
fn slot_of(listed: &[Wt], p: &Path, branch: Option<&str>) -> Slot {
    let at_p = |l: &&Wt| same_path(&l.path, p) && !stale(l);
    if let Some(l) = listed.iter().find(at_p) {
        let same = branch.is_some() && l.branch.as_deref() == branch;
        return if same { Slot::Ours } else { Slot::Taken };
    }
    let empty = std::fs::read_dir(p).map(|mut entries| entries.next().is_none());
    match empty {
        Ok(true) => Slot::Free,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Slot::Free,
        _ => Slot::Taken,
    }
}

/// The copy here of the peer's worktree `w`: the kept copy it was made again from, else by its
/// link, by its origin (checkouts.json), or the folder of the last pass. `unlinked` gets the
/// keys of the links that went.
fn wt_copy(
    core: &Core,
    cx: &PassCtx,
    w: &CatWt,
    prev: Option<&RepoStatus>,
    unlinked: &mut Vec<String>,
) -> Option<(PathBuf, Option<String>)> {
    if let Some(found) = remade_from(core, w) {
        return Some(found);
    }
    let head = prev.and_then(|s| s.head.as_deref());
    if let Some(found) = linked_copy(core, cx, Some(&w.wt)) {
        if usable_copy(core, cx, w, &found.0, head, unlinked) {
            return Some(found);
        }
    }
    let same = |c: &CheckoutEntry| !c.main && c.origin.as_ref() == Some(&w.origin);
    let ours = |c: &CheckoutEntry| same(c) && c.kept_from.is_none();
    let there = |c: &CheckoutEntry| ours(c) && Path::new(&c.top).is_dir();
    for c in syncwt::known_checkouts(core).into_iter().filter(there) {
        if usable_copy(core, cx, w, Path::new(&c.top), head, unlinked) {
            let ws = Some(c.ws).filter(|ws| valid_ws(ws));
            return Some((PathBuf::from(c.top), ws));
        }
    }
    let prev = prev?;
    let top = prev.top.as_ref().filter(|t| Path::new(t).is_dir())?;
    if !usable_copy(core, cx, w, Path::new(top), head, unlinked) {
        return None;
    }
    Some((PathBuf::from(top), prev.ws.clone()))
}

/// The copy at `top` may be the one of the peer's worktree `w`: not a copy kept after the peer
/// removed a worktree with this id (R2B3), nor one of it from before it was made again there
/// ([`retired`], R3B4).
fn usable_copy(
    core: &Core,
    cx: &PassCtx,
    w: &CatWt,
    top: &Path,
    head: Option<&str>,
    unlinked: &mut Vec<String>,
) -> bool {
    !kept_copy(core, top) && !retired(core, cx, w, top, head, unlinked)
}

/// The peer made its worktree `w` again from this computer's kept copy ([Make it again], the
/// catalogue's `from`, R3B1): that copy is the worktree's copy again, no longer kept.
fn remade_from(core: &Core, w: &CatWt) -> Option<(PathBuf, Option<String>)> {
    let c = syncwt::checkout(core, w.from.as_deref()?)?;
    let ours = !c.main && c.origin.as_ref() == Some(&w.origin);
    if !ours || !Path::new(&c.top).is_dir() {
        return None;
    }
    syncwt::note_generation(core, &c.wt, w.remade.unwrap_or(0), true);
    let ws = Some(c.ws).filter(|ws| valid_ws(ws));
    Some((PathBuf::from(c.top), ws))
}

/// The copy at `top` is of the peer's worktree `w` from before it was made again there (R3B4:
/// it was copied with another `remadeAt`, so the peer's tombstone was never seen here). It goes
/// as [`bury`] does a removed one's: its links go, and it is removed when it holds nothing the
/// peer lacks (`head`: the peer's last HEAD there), else kept. A copy noted without a
/// `remadeAt` takes the current one.
fn retired(
    core: &Core,
    cx: &PassCtx,
    w: &CatWt,
    top: &Path,
    head: Option<&str>,
    unlinked: &mut Vec<String>,
) -> bool {
    let made = w.remade.unwrap_or(0);
    let at = |c: &CheckoutEntry| {
        let ours = !c.main && c.origin.as_ref() == Some(&w.origin);
        ours && same_path(Path::new(&c.top), top)
    };
    let Some(ck) = syncwt::known_checkouts(core).into_iter().find(at) else {
        return false;
    };
    match ck.peer_remade {
        None => {
            syncwt::note_generation(core, &ck.wt, made, false);
            false
        }
        Some(was) if was == made => false,
        Some(_) => {
            // Its links go now, not at the end of the pass: a new copy in its folder gets a link
            // of its own, with none of this one's state (R4B2).
            let keys = crate::syncauto::link_keys_of(core, &cx.peer.machine_id, &w.wt);
            crate::syncauto::unlink_keys(core, &keys);
            for key in keys {
                if !unlinked.contains(&key) {
                    unlinked.push(key);
                }
            }
            let name = display(Path::new(top.file_name().unwrap_or_default()));
            match remove_copy(core, &ck, top, head) {
                Ok(true) => core.log(&format!("sync-mirror: removed the old copy {name}")),
                Ok(false) => syncwt::mark_kept(core, &ck.wt, cx.now),
                Err(e) => {
                    core.log(&format!(
                        "sync-mirror: {name} was not removed: {}",
                        e.message
                    ));
                    syncwt::mark_kept(core, &ck.wt, cx.now);
                }
            }
            true
        }
    }
}

/// The folder `top` holds a copy kept after the peer removed its worktree. A kept copy whose
/// folder was deleted by hand is forgotten: its folder may take a new copy (R3B2).
fn kept_copy(core: &Core, top: &Path) -> bool {
    let kept = |c: &&CheckoutEntry| c.kept_from.is_some() && same_path(Path::new(&c.top), top);
    let mut found = false;
    for ck in syncwt::known_checkouts(core).iter().filter(kept) {
        if Path::new(&ck.top).is_dir() {
            found = true;
        } else {
            syncwt::forget(core, &ck.wt);
        }
    }
    found
}

/// Where a new copy goes: (folder, reused, its nested `rel`).
type Planned = (PathBuf, bool, Option<String>);

/// Where the copy of the peer's worktree `w` goes ([`syncwt::plan_path`]). A nested folder that
/// holds the copy kept after a removal there (the worktree was made again with that name) gets
/// the copy beside it, `<rel> (2)`, … (R4B1): its link names the peer's folder, so a terminal
/// there goes on in the new copy, not in the kept one. `Err(Some(folder))`: the kept copy is in
/// that folder and no folder beside it is free; `Err(None)`: no free folder.
fn plan_copy(
    core: &Core,
    main_top: &Path,
    w: &CatWt,
    slot: &dyn Fn(&Path) -> Slot,
) -> Result<Planned, Option<PathBuf>> {
    if let Some((path, reuse)) = syncwt::plan_path(main_top, w.rel.as_deref(), &w.name, slot) {
        return Ok((path, reuse, w.rel.clone()));
    }
    let Some(rel) = w.rel.as_deref().filter(|r| syncwt::valid_rel(r)) else {
        return Err(None);
    };
    let folder = crate::search::join_rel(main_top, rel);
    if !kept_copy(core, &folder) {
        return Err(None);
    }
    match syncwt::plan_beside(main_top, rel, slot) {
        Some((path, reuse, beside)) => Ok((path, reuse, Some(beside))),
        None => Err(Some(folder)),
    }
}

/// One of the peer's worktrees (C6.6): its copy here, else a new worktree of the main copy at
/// `main_top` (nested at `rel`, else beside the main copy), linked to the peer.
fn mirror_wt(
    core: &Arc<Core>,
    cx: &PassCtx,
    w: &CatWt,
    main_top: &Path,
    prev: Option<&RepoStatus>,
    unlinked: &mut Vec<String>,
) -> RepoStatus {
    let out = wt_status(w, "waiting");
    if let Some((top, ws)) = wt_copy(core, cx, w, prev, unlinked) {
        let place = (top.as_path(), ws.as_deref());
        return link_status(core, cx, out, place, w.ws.as_deref(), wt_extra(w));
    }
    if !cx.wants(w.active, Some(w.at), &w.wt) {
        return out.not_copied();
    }
    let listed = match syncgit::worktrees(main_top) {
        Ok(listed) => listed,
        Err(e) => return out.failed(&e),
    };
    let branch = w.branch.as_deref().filter(|_| !w.detached);
    // A copy kept after a removal there is never reused for a worktree made again.
    let slot = |p: &Path| {
        if kept_copy(core, p) {
            Slot::Taken
        } else {
            slot_of(&listed, p, branch)
        }
    };
    let (path, reuse, rel) = match plan_copy(core, main_top, w, &slot) {
        Ok(planned) => planned,
        // Its folder holds the copy kept after a removal there and no folder beside it is free:
        // told, with [Remove here] (R3B2). The row has that folder: [Remove here] removes the
        // kept copy there.
        Err(Some(folder)) => {
            let name = &w.name;
            let text = format!(
                "{name}: not copied: the kept copy of the removed worktree is in its folder."
            );
            let row = RepoStatus {
                top: Some(display(&folder)),
                ..out
            };
            return row.problem("worktree", text, Some("remove"));
        }
        Err(None) => {
            let e = SvcError::new("E_EXISTS", "no free folder for the worktree here");
            return out.failed(&e);
        }
    };
    // A worktree deleted by hand there is still listed: git forgets it before the new one.
    let old = |l: &Wt| stale(l) && same_path(&l.path, &path);
    let holds = |l: &Wt, b: &str| l.branch.as_deref() == Some(b) && !old(l);
    let in_use = |b: &&str| listed.iter().any(|l| holds(l, b));
    if let Some(b) = branch.filter(in_use).filter(|_| !reuse) {
        let text = format!("Waiting: branch {b} is in use in another folder here.");
        return out.problem("worktree", text, None);
    }
    if !reuse {
        if !wait_turn(core) {
            return out;
        }
        let spec = wt_spec(core, main_top, w);
        downloaded(core);
        let spec = match spec {
            Ok(spec) => spec,
            Err(e) => return out.failed(&e),
        };
        // git forgets the stale entry right before the new worktree is made (a discovery in a
        // gap would take it for a removal), named as git keeps it: its parent folder may be
        // gone too.
        if let Some(l) = listed.iter().find(|l| old(l)) {
            if let Err(e) = gitclone::worktree_remove(main_top, &git_form(&l.path)) {
                return out.failed(&e);
            }
        }
        if let Err(e) = gitclone::worktree_add(main_top, &path, &spec) {
            return out.failed(&e);
        }
    }
    let noted = syncwt::note_copy(core, &path, &w.origin, &w.wt_tag, rel.as_deref());
    let ck = match noted {
        Ok(ck) => ck,
        Err(e) => return out.failed(&e),
    };
    if w.origin.0 == cx.me {
        // This computer's worktree made again from the peer's copy ([Make it again]): the peer
        // takes that copy back (R3B1).
        syncwt::note_made_from(core, &ck.wt, &w.wt);
    } else {
        syncwt::note_generation(core, &ck.wt, w.remade.unwrap_or(0), false);
    }
    let place = (path.as_path(), None);
    let done = link_status(core, cx, out, place, w.ws.as_deref(), wt_extra(w));
    if reuse || done.state != "copied" {
        return done;
    }
    let peer = cx.peer_name();
    let text = match branch {
        Some(b) => format!("Made worktree {} on branch {b}, like on {peer}.", w.name),
        None => format!("Made worktree {}, like on {peer}.", w.name),
    };
    core.log(&format!("sync-mirror: {text}"));
    done.problem("worktree", text, Some("open"))
}

/// How to make the peer's worktree here (C6.6): its branch when it is here or on the remote
/// (after a quiet fetch), else a new branch at `base` (Get brings the commits) or, with no
/// commit of its own, at its HEAD; else its commit detached.
fn wt_spec(core: &Arc<Core>, main_top: &Path, w: &CatWt) -> Result<WtSpec, SvcError> {
    let commit = |oid: &str| {
        let spec = format!("{oid}^{{commit}}");
        matches!(syncgit::rev_parse(main_top, &spec), Ok(Some(_)))
    };
    if let Some(b) = w.branch.clone().filter(|_| !w.detached) {
        let proxy = crate::syncpace::proxy_port(core);
        let on_remote = match gitclone::fetch_quiet(core, main_top, &b, proxy) {
            Ok(found) => found,
            Err(e) if e.code == "E_GIT_NOREMOTE" => false,
            Err(e) => return Err(e),
        };
        let local = format!("refs/heads/{b}");
        if matches!(syncgit::rev_parse(main_top, &local), Ok(Some(_))) {
            return Ok(WtSpec::Local(b));
        }
        if on_remote {
            return Ok(WtSpec::Track(b));
        }
        if let Some(base) = w.base.clone().filter(|o| commit(o.as_str())) {
            return Ok(WtSpec::FromBase { branch: b, base });
        }
        // A new branch without a commit of its own yet is at the peer's HEAD: the copy is on it
        // from the start, so the copy's commits can go back as bundles.
        let fresh = w.base.is_none() && w.unpushed == 0;
        if let Some(head) = w.head.clone().filter(|o| fresh && commit(o.as_str())) {
            return Ok(WtSpec::FromBase {
                branch: b,
                base: head,
            });
        }
    }
    match w.head.clone().filter(|o| commit(o.as_str())) {
        Some(head) => Ok(WtSpec::Detached(head)),
        None => Err(SvcError::new("E_GIT", NO_COMMIT)),
    }
}

/// The peer's tombstones (C6.6): a copy here of a worktree the peer removed goes when it holds
/// nothing the peer lacks; else it is kept, with a problem row. A worktree missing from the
/// catalogue is never a reason, nor a tombstone of a worktree the catalogue lists again (made
/// again there). (rows, the keys of the links that went).
fn bury(core: &Core, cx: &PassCtx, catalog: &Catalog) -> (Vec<RepoStatus>, Vec<String>) {
    let (mut rows, mut unlinked) = (Vec::new(), Vec::new());
    let before = &cx.peer.wts;
    let peer = cx.peer_name();
    for g in &catalog.gone {
        let theirs = g.origin.0 == cx.peer.machine_id && g.origin.1 == g.wt;
        let again = catalog.wts.iter().any(|w| w.wt == g.wt);
        if !theirs || again || g.origin.0 == cx.me {
            continue;
        }
        let prev = before.iter().find(|s| s.peer_wt.as_ref() == Some(&g.wt));
        let copies = syncwt::known_checkouts(core);
        let ours = |c: &&CheckoutEntry| !c.main && c.origin.as_ref() == Some(&g.origin);
        for ck in copies.iter().filter(ours) {
            let top = PathBuf::from(&ck.top);
            let name = display(Path::new(top.file_name().unwrap_or_default()));
            let head = prev.and_then(|s| s.head.as_deref());
            match remove_copy(core, ck, &top, head) {
                Ok(true) => {
                    // The row of a kept copy has no link key: the links to that worktree go.
                    let keys = crate::syncauto::link_keys_of(core, &cx.peer.machine_id, &g.wt);
                    let row_key = prev.and_then(|s| s.key.clone());
                    for key in keys.into_iter().chain(row_key) {
                        if !unlinked.contains(&key) {
                            unlinked.push(key);
                        }
                    }
                    core.log(&format!("sync-mirror: removed worktree {name} ({peer})"));
                }
                Ok(false) => {
                    // Kept: its links go, and it is marked, so a worktree the peer makes again
                    // with this id gets a copy of its own (R2B3).
                    let keys = crate::syncauto::link_keys_of(core, &cx.peer.machine_id, &g.wt);
                    for key in keys {
                        if !unlinked.contains(&key) {
                            unlinked.push(key);
                        }
                    }
                    syncwt::mark_kept(core, &ck.wt, g.at);
                    rows.push(kept_row(ck, &g.wt, peer, before));
                }
                Err(e) => {
                    let why = e.message;
                    core.log(&format!("sync-mirror: {name} was not removed: {why}"));
                }
            }
        }
    }
    // A copy kept before stays told, also once the peer made a worktree with its id again.
    for ck in syncwt::known_checkouts(core) {
        let theirs = ck.origin.as_ref().filter(|o| o.0 == cx.peer.machine_id);
        let Some(origin) = theirs.filter(|_| ck.kept_from.is_some() && !ck.main) else {
            continue;
        };
        let at_top = |r: &RepoStatus| r.top.as_deref() == Some(ck.top.as_str());
        let told = rows.iter().any(at_top);
        if !told && Path::new(&ck.top).is_dir() {
            rows.push(kept_row(&ck, &origin.1, peer, before));
        }
    }
    (rows, unlinked)
}

/// The row of a copy kept here after the peer removed its worktree `peer_wt` (C6.6): [Remove
/// here]. Its time stays from the last pass (`before`, by its folder).
fn kept_row(ck: &CheckoutEntry, peer_wt: &str, peer: &str, before: &[RepoStatus]) -> RepoStatus {
    let top = PathBuf::from(&ck.top);
    let name = display(Path::new(top.file_name().unwrap_or_default()));
    let text = format!(
        "{peer} removed worktree {name}. The copy here has files that are not on {peer}, so it \
         was kept."
    );
    let row = RepoStatus {
        name,
        state: "copied".to_string(),
        top: Some(ck.top.clone()),
        peer_wt: Some(peer_wt.to_string()),
        ws: Some(ck.ws.clone()).filter(|ws| valid_ws(ws)),
        ..RepoStatus::default()
    };
    let same = |s: &&RepoStatus| s.top.as_deref() == Some(ck.top.as_str());
    let prev = before.iter().find(same);
    row.problem("worktree", text, Some("remove")).since(prev)
}

/// Removes the copy at `top` when it holds nothing the peer lacks (its last HEAD there:
/// `peer_head`). False: kept.
fn remove_copy(
    core: &Core,
    ck: &CheckoutEntry,
    top: &Path,
    peer_head: Option<&str>,
) -> Result<bool, SvcError> {
    if !top.is_dir() {
        syncwt::forget(core, &ck.wt);
        return Ok(true);
    }
    if !syncwt::safe_to_remove(top, peer_head)? {
        return Ok(false);
    }
    // `git worktree list` names the main checkout first.
    let listed = syncgit::worktrees(top)?;
    let Some(main) = listed.iter().find(|w| w.main && !w.bare) else {
        return Ok(false);
    };
    gitclone::worktree_remove(&main.path, top)?;
    syncwt::forget(core, &ck.wt);
    Ok(true)
}

// ---- for sync.handoff (S3) -------------------------------------------------------------------

/// The mirror's problem rows (C14) for `sync.handoff.get`: `{kind, project?:{name, ws, top},
/// text, action?, machineId, entry?, at}`, the repositories, then the worktrees. `entry` names
/// the catalogue entry of computer `machineId` ([`want_copy`], [`remove_here`]): a repository's
/// top folder there, or a worktree's id.
pub(crate) fn problems(core: &Core) -> Vec<Value> {
    let st = state(core);
    let mut rows = Vec::new();
    for p in st.peers.iter().filter(|p| p.on) {
        for r in &p.repos {
            let entry = Some(r.peer_top.as_str()).filter(|t| !t.is_empty());
            rows.extend(problem_row(&p.machine_id, r, entry));
        }
    }
    for p in st.peers.iter().filter(|p| p.on) {
        for r in &p.wts {
            rows.extend(problem_row(&p.machine_id, r, r.peer_wt.as_deref()));
        }
    }
    rows
}

fn problem_row(machine: &str, r: &RepoStatus, entry: Option<&str>) -> Option<Value> {
    let kind = r.problem.as_deref()?;
    let text = r.note.as_deref()?;
    let mut v = json!({"kind": kind, "text": text, "machineId": machine, "at": r.at});
    if let Some(entry) = entry {
        set_field(&mut v, "entry", Value::from(entry));
    }
    let mut project = json!({"name": r.name});
    for (k, x) in [("ws", &r.ws), ("top", &r.top)] {
        if let Some(x) = x {
            set_field(&mut project, k, Value::from(x.as_str()));
        }
    }
    set_field(&mut v, "project", project);
    if let Some(action) = &r.action {
        set_field(&mut v, "action", Value::from(action.as_str()));
    }
    Some(v)
}

/// [Copy] (and [Make it again]) on a row of computer `machine`: the next pass copies the entry
/// (`what`: its peer top folder or worktree id) whatever the download policy says.
pub(crate) fn want_copy(core: &Core, machine: &str, what: &str) {
    note_peer(core, machine, |p| {
        if !p.wanted.iter().any(|w| w == what) {
            p.wanted.push(what.to_string());
        }
        if p.wanted.len() > WANTED_MAX {
            p.wanted.remove(0);
        }
    });
    pass_soon(core);
}

/// The entries [`want_copy`] noted for computer `machine`.
#[cfg(test)]
pub(crate) fn wanted_of(core: &Core, machine: &str) -> Vec<String> {
    let st = state(core);
    let p = st.peers.iter().find(|p| p.machine_id == machine);
    p.map(|p| p.wanted.clone()).unwrap_or_default()
}

/// A pass starts within seconds rather than at the next 10 minutes ([Copy all], C6.6).
pub(crate) fn pass_soon(core: &Core) {
    state(core).pass_due = true;
}

/// [Remove here] on the kept copy of a worktree computer `machine` removed (its worktree id
/// `wt`, C6.6): the user chose it, so the copy here goes with its changes and untracked files.
/// Its branch stays and nothing on that computer is touched; its link and its row go.
pub(crate) fn remove_here(core: &Core, machine: &str, wt: &str) -> Result<(), SvcError> {
    let origin = (machine.to_string(), wt.to_string());
    let copy_of = |c: &CheckoutEntry| !c.main && c.origin.as_ref() == Some(&origin);
    let mut copies: Vec<CheckoutEntry> = syncwt::known_checkouts(core)
        .into_iter()
        .filter(copy_of)
        .collect();
    // No copy of it: the kept copy in the folder its copy needs (its row has that folder, R3B2).
    let in_folder = copies.is_empty();
    if in_folder {
        copies = kept_in_row(core, machine, wt);
    }
    if copies.is_empty() {
        return Err(SvcError::new("E_NOTFOUND", COPY_GONE));
    }
    // A kept copy next to the copy of a worktree the peer made again with that id (R2B3): only
    // the kept one goes; the other keeps its link and its row.
    let kept = |c: &CheckoutEntry| c.kept_from.is_some();
    if in_folder || (copies.iter().any(kept) && !copies.iter().all(kept)) {
        copies.retain(kept);
        for ck in &copies {
            remove_forced(core, ck)?;
        }
        let tops: Vec<&str> = copies.iter().map(|c| c.top.as_str()).collect();
        let mut st = state(core);
        let s = &mut *st;
        let there = |r: &RepoStatus| r.top.as_deref().is_some_and(|t| tops.contains(&t));
        let told = |r: &RepoStatus| in_folder && r.peer_wt.as_deref() == Some(wt);
        if let Some(p) = s.peers.iter_mut().find(|p| p.machine_id == machine) {
            p.wts.retain(|r| !there(r) && !told(r));
        }
        save(core, s);
        drop(st);
        emit_changed(core);
        return Ok(());
    }
    for ck in &copies {
        remove_forced(core, ck)?;
    }
    let mut keys = crate::syncauto::link_keys_of(core, machine, wt);
    {
        let st = state(core);
        let rows = st.peers.iter().filter(|p| p.machine_id == machine);
        for r in rows.flat_map(|p| p.wts.iter()) {
            let key = r.key.as_ref().filter(|_| r.peer_wt.as_deref() == Some(wt));
            if let Some(key) = key.filter(|k| !keys.contains(k)) {
                keys.push(key.clone());
            }
        }
    }
    if !keys.is_empty() {
        crate::syncauto::unlink_keys(core, &keys);
    }
    {
        let mut st = state(core);
        let s = &mut *st;
        if let Some(p) = s.peers.iter_mut().find(|p| p.machine_id == machine) {
            p.links.retain(|k| !keys.contains(k));
            p.wts.retain(|r| r.peer_wt.as_deref() != Some(wt));
            p.wanted.retain(|w| w != wt);
        }
        save(core, s);
    }
    emit_changed(core);
    Ok(())
}

/// The kept copies of computer `machine`'s worktrees in the folder of the row of its worktree
/// `wt` (R3B2: they hold the folder its copy needs).
fn kept_in_row(core: &Core, machine: &str, wt: &str) -> Vec<CheckoutEntry> {
    let st = state(core);
    let rows = st.peers.iter().filter(|p| p.machine_id == machine);
    let of_wt = |r: &&RepoStatus| r.peer_wt.as_deref() == Some(wt);
    let rows = rows.flat_map(|p| p.wts.iter()).filter(of_wt);
    let tops: Vec<String> = rows.filter_map(|r| r.top.clone()).collect();
    drop(st);
    let at = |c: &CheckoutEntry| {
        let theirs = c.origin.as_ref().is_some_and(|o| o.0 == machine);
        let there = tops
            .iter()
            .any(|t| same_path(Path::new(&c.top), Path::new(t)));
        !c.main && c.kept_from.is_some() && theirs && there
    };
    syncwt::known_checkouts(core)
        .into_iter()
        .filter(at)
        .collect()
}

/// Removes the copy `ck` with force (a folder that is gone is only forgotten); never a main
/// checkout.
fn remove_forced(core: &Core, ck: &CheckoutEntry) -> Result<(), SvcError> {
    let top = Path::new(&ck.top);
    if !top.is_dir() {
        syncwt::forget(core, &ck.wt);
        return Ok(());
    }
    // `git worktree list` names the main checkout first.
    let listed = syncgit::worktrees(top)?;
    let main = listed.iter().find(|w| w.main && !w.bare);
    let Some(main) = main.filter(|m| !same_path(&m.path, top)) else {
        return Err(SvcError::new("E_GIT", NOT_A_WORKTREE));
    };
    gitclone::worktree_remove_force(&main.path, top)?;
    syncwt::forget(core, &ck.wt);
    core.log(&format!(
        "sync-mirror: removed a worktree copy here: {}",
        ck.top
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};
    use crate::syncgit::{test_pushed, tgit, twrite};
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine as _;
    use std::sync::Mutex;

    const PEER: &str = "01PEERMACHINE0000000000000";

    /// What the fake relay answers (the peer's catalogue).
    static ANSWER: Mutex<Option<Value>> = Mutex::new(None);

    fn file_url(dir: &Path) -> String {
        let text = display(dir).replace('\\', "/");
        if text.starts_with('/') {
            return format!("file://{text}");
        }
        format!("file:///{text}")
    }

    /// A fake engine: every `net` line gets [`ANSWER`].
    fn fake_engine(core: &Arc<Core>, link: u64) -> std::thread::JoinHandle<()> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        syncnet::attach(core, link, tx);
        let core = Arc::clone(core);
        std::thread::spawn(move || {
            while let Some(line) = rx.blocking_recv() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let none = json!({"status": 404, "json": {"code": "E_NOREF"}});
                let mut res = lock(&ANSWER).clone().unwrap_or(none);
                res["op"] = json!("net.res");
                res["id"] = frame["id"].clone();
                syncnet::on_response(&core, &res);
            }
        })
    }

    fn stop_watchers(core: &Core) {
        for w in core.loaded() {
            crate::watch::stop(&w);
        }
    }

    #[test]
    fn catalogues_are_built_sealed_and_read() {
        let Some((bare, src)) = test_pushed("mirror-cat") else {
            return;
        };
        let (core, base) = test_core("mirror-cat-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let info = crate::workspace::open_folder(&core, &src).unwrap();
        let ws = str_of(&info, "ws").to_string();
        let w = core.workspace_by_id(&ws).unwrap();
        let loc = syncgit::pick_repo(&w, None).unwrap();
        let found = syncgit::scan(&loc.top, &loc.sub).unwrap();
        let repo = syncgit::repo_from(&w.machine_id, &loc, &found.info, Some(&*key)).unwrap();
        lock(&core.sync.mirror).dirty = None;
        syncgit::remember(&core, &repo, &ws);
        assert!(lock(&core.sync.mirror).dirty.is_some(), "a new repository");
        let c = build_catalog(&core).unwrap();
        assert_eq!(c.machine, TEST_MACHINE);
        assert_eq!(c.repos.len(), 1);
        let r = &c.repos[0];
        assert_eq!(r.top, display(&repo.top));
        assert_eq!(r.tags, repo.tags);
        assert_eq!(r.branch.as_deref(), Some("main"));
        assert_eq!(r.head, repo.head);
        assert_eq!(r.remote, display(&bare));
        assert_eq!(r.ws.as_deref(), Some(ws.as_str()));
        assert_eq!(r.name, display(Path::new(src.file_name().unwrap())));
        // Sealed for the relay and read back as the other computer reads it.
        let tag = key.vault_tag(&catalog_label(TEST_MACHINE));
        let (sealed, fp) = seal_catalog(&key, &tag, c.clone()).unwrap();
        let plain = syncfmt::open_vault(&key, &tag, &sealed).unwrap();
        let v: Value = serde_json::from_slice(&plain).unwrap();
        let back = parse_catalog(&v, TEST_MACHINE).unwrap();
        assert_eq!(back.repos, c.repos);
        assert!(parse_catalog(&v, PEER).is_none(), "another computer's id");
        let later = Catalog {
            at: c.at + 5,
            ..c.clone()
        };
        let (_, again) = seal_catalog(&key, &tag, later).unwrap();
        assert_eq!(again, fp, "the time is not a change");
        // Nor is another order of the same repositories (the most recently used comes first).
        let mut two = c.clone();
        let mut second = c.repos[0].clone();
        second.top = format!("{}-2", second.top);
        two.repos.push(second);
        let (_, ab) = seal_catalog(&key, &tag, two.clone()).unwrap();
        two.repos.reverse();
        let (_, ba) = seal_catalog(&key, &tag, two).unwrap();
        assert_eq!(ab, ba, "the order is not a change");
        assert_ne!(ab, fp);
        // The same head again is no change; a new one is.
        lock(&core.sync.mirror).dirty = None;
        let top = display(&repo.top);
        note_head(&core, &top, repo.branch.as_deref(), repo.head.as_deref());
        assert!(lock(&core.sync.mirror).dirty.is_none());
        let moved = "a".repeat(40);
        note_head(&core, &top, Some("main"), Some(moved.as_str()));
        assert!(lock(&core.sync.mirror).dirty.is_some());
        // Its own repository is found here by its tags.
        let known = syncstore::known_repos(&core);
        let hit = local_copy(None, &back.repos[0], &known, None).unwrap();
        assert_eq!(hit, (repo.top.clone(), Some(ws.clone())));
        let mut other = back.repos[0].clone();
        other.tags = vec!["ab".repeat(16)];
        assert!(local_copy(None, &other, &known, None).is_none());
        // The copy linked to the peer's checkout comes first.
        let linked = Some((base.join("linked"), None));
        let first = local_copy(linked.clone(), &back.repos[0], &known, None);
        assert_eq!(first, linked);
        // 2.4 fields travel; a 2.3 reader finds its fields as they were.
        assert_eq!(back.repos[0].wt.as_deref(), Some(repo.wt.as_str()));
        assert_eq!(back.repos[0].at, Some(day(back.repos[0].at.unwrap())));
        let listed = v["repos"][0].as_object().unwrap();
        let old_keys = "name remote root branch head ws top tags";
        for k in old_keys.split(' ') {
            assert!(listed.contains_key(k), "{k}");
        }
        // Handoff is off: no worktrees, no tombstones.
        assert!(v.get("wts").is_none() && v.get("gone").is_none());
        // Entries are checked and folder names made safe.
        let odd = json!({"v": 1, "machine": {"id": PEER, "name": "PC\u{7}"}, "repos": [
            {"name": "a/b:c", "top": "/x/a", "tags": [tag], "ws": "bad", "head": "xyz"},
            {"name": "..", "top": "/x/b", "tags": [tag]},
            {"name": "CON", "top": "/x/c", "tags": [tag]},
            {"name": "ok", "top": "/x/d", "tags": ["nothex"]},
            {"name": "ok", "tags": [tag]},
        ]});
        let parsed = parse_catalog(&odd, PEER).unwrap();
        assert_eq!(parsed.name, "PC");
        let names: Vec<&str> = parsed.repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a-b-c", "_CON"]);
        assert_eq!(parsed.repos[0].ws, None);
        assert_eq!(parsed.repos[0].head, None);
        assert_eq!(folder_name(" my repo. "), Some("my repo".to_string()));
        assert_eq!(folder_name("com1.txt"), Some("_com1.txt".to_string()));
        assert_eq!(folder_name("Com10"), Some("Com10".to_string()));
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_pass_clones_links_and_reports() {
        let Some((bare, src)) = test_pushed("mirror-pass") else {
            return;
        };
        let (core, base) = test_core("mirror-pass-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        // The peer's catalogue: a clone of `bare` (its tags; `src` is not known here), one that
        // wants a sign-in and one without a remote.
        let loc = syncgit::test_loc(&src);
        let found = syncgit::scan(&loc.top, &loc.sub).unwrap();
        let theirs = syncgit::repo_from(PEER, &loc, &found.info, Some(&*key)).unwrap();
        let parent = base.join("TermPocket Projects").join("WINDOWS-PC");
        std::fs::create_dir_all(parent.join("proj")).unwrap();
        let private = crate::gitclone::refusing_server();
        let repos = json!([
            {"name": "proj", "remote": file_url(&bare), "branch": "main", "top": "C:\\src\\proj",
             "ws": "00000000000000aa", "tags": theirs.tags},
            {"name": "private", "remote": private, "top": "C:\\src\\private",
             "tags": ["ab".repeat(16)]},
            {"name": "notes", "remote": "", "top": "C:\\src\\notes", "tags": ["cd".repeat(16)]},
        ]);
        let machine = json!({"id": PEER, "name": "WINDOWS-PC", "os": "windows"});
        let catalog = json!({"v": 1, "machine": machine, "at": 1, "repos": repos});
        let tag = key.vault_tag(&catalog_label(PEER));
        let sealed = syncfmt::seal_vault(&key, &tag, catalog.to_string().as_bytes()).unwrap();
        let body = URL_SAFE_NO_PAD.encode(sealed);
        let found = json!({"tag": tag, "ver": 1, "at": 1, "dev": "s_x", "body": body});
        *lock(&ANSWER) = Some(json!({"status": 200, "json": found}));
        let engine = fake_engine(&core, 5);
        let me = Caller::test(1, "c1");
        let peer = json!({"machineId": PEER, "name": "WINDOWS-PC"});
        let p = json!({"peer": peer, "on": true, "parent": display(&parent)});
        let v = set(&core, &p, &me).unwrap();
        assert_eq!(v["peers"][0]["on"], true, "as sync.mirror.get: {v}");
        assert_eq!(v["peers"][0]["parent"], display(&parent));
        assert!(state(&core).pass_due);
        pass_peer(&core, &key, PEER, None);
        let got = get(&core, &json!({}), &me).unwrap();
        let list = got["peers"][0]["repos"].as_array().unwrap().clone();
        assert_eq!(list.len(), 3);
        // The name was taken: "proj (2)".
        let copy = parent.join("proj (2)");
        let is_copy = |v: &Value| same_path(Path::new(v.as_str().unwrap_or_default()), &copy);
        assert_eq!(list[0]["state"], "copied", "{}", list[0]);
        assert!(is_copy(&list[0]["top"]), "{}", list[0]);
        assert!(copy.join("a.txt").is_file());
        assert_eq!(list[1]["state"], "needs-token", "{}", list[1]);
        assert!(!parent.join("private").exists());
        assert_eq!(list[2]["state"], "skipped");
        // The copy is linked to the peer's folder.
        let links = crate::syncauto::links(&core, &json!({}), &me).unwrap();
        let linked = links["links"].as_array().unwrap().clone();
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0]["peer"]["machineId"], PEER);
        assert_eq!(linked[0]["peer"]["ws"], "00000000000000aa");
        assert!(is_copy(&linked[0]["root"]));
        // The next pass finds the copy by its root commit: no second clone.
        pass_peer(&core, &key, PEER, None);
        assert!(!parent.join("proj (3)").exists());
        let again = get(&core, &json!({}), &me).unwrap();
        assert!(is_copy(&again["peers"][0]["repos"][0]["top"]));
        // A push for its catalogue brings a pass.
        state(&core).pass_due = false;
        on_vault_push(&core, &json!({"op": "sync.vault", "tag": tag, "ver": 2}));
        assert!(state(&core).pass_due);
        // A new vault generation in a hello (back from sleep: the pushes meanwhile never came)
        // brings a pass; the same one again does not (R4S1).
        state(&core).pass_due = false;
        on_vault_push(&core, &json!({"op": "sync.vault", "gen": 5}));
        assert!(state(&core).pass_due);
        state(&core).pass_due = false;
        on_vault_push(&core, &json!({"op": "sync.vault", "gen": 5}));
        assert!(!state(&core).pass_due, "the same generation");
        // Off: the mirror's links go, the copies stay.
        let off = json!({"peer": peer, "on": false});
        let v = set(&core, &off, &me).unwrap();
        assert_eq!(v["peers"][0]["on"], false);
        assert_eq!(v["peers"][0]["parent"], display(&parent));
        let links = crate::syncauto::links(&core, &json!({}), &me).unwrap();
        assert!(links["links"].as_array().unwrap().is_empty());
        assert!(copy.join("a.txt").is_file());
        state(&core).pass_due = false;
        on_vault_push(&core, &json!({"op": "sync.vault", "tag": tag, "ver": 3}));
        assert!(!state(&core).pass_due, "not mirrored any more");
        on_vault_push(&core, &json!({"op": "sync.vault", "gen": 6}));
        assert!(!state(&core).pass_due, "a new generation, nothing mirrored");
        // Not this computer itself; `on` is required.
        let me_too = json!({"peer": {"machineId": TEST_MACHINE}, "on": true});
        assert_eq!(set(&core, &me_too, &me).unwrap_err().code, "E_BADPARAM");
        let no_on = json!({"peer": peer});
        assert_eq!(set(&core, &no_on, &me).unwrap_err().code, "E_BADPARAM");
        // Saved: loaded again as it was.
        let saved = state(&core).peers.clone();
        state(&core).loaded = false;
        assert_eq!(state(&core).peers, saved);
        *lock(&ANSWER) = None;
        syncnet::detach(&core, 5);
        engine.join().unwrap();
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn catalogue_remotes_carry_no_password() {
        let cases = [
            (
                "https://me:tok@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            (
                "https://tok@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            (
                "ssh://git:pw@host.example:2222/o/r.git",
                "ssh://git@host.example:2222/o/r.git",
            ),
            (
                "ssh://git@github.com/o/r.git",
                "ssh://git@github.com/o/r.git",
            ),
            ("ssh://:pw@host.example/r.git", "ssh://host.example/r.git"),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("/srv/git/r.git", "/srv/git/r.git"),
        ];
        for (raw, want) in cases {
            assert_eq!(catalog_remote(raw), want, "{raw}");
        }
    }

    /// A worktree of the peer's catalogue.
    fn cat_wt(wt: &str, at: u64, top: &str) -> CatWt {
        CatWt {
            wt: wt.to_string(),
            origin: (PEER.to_string(), wt.to_string()),
            wt_tag: "cd".repeat(16),
            main_wt: "a".repeat(16),
            name: "feat".to_string(),
            top: top.to_string(),
            rel: Some(".claude/worktrees/feat".to_string()),
            branch: Some("feat".to_string()),
            at,
            ..CatWt::default()
        }
    }

    fn pass_ctx<'a>(
        peer: &'a PeerRec,
        known: &'a [RepoEntry],
        views: &'a [LinkView],
    ) -> PassCtx<'a> {
        PassCtx {
            peer,
            known,
            views,
            me: TEST_MACHINE.to_string(),
            copy_all: false,
            now: now_ms(),
        }
    }

    #[test]
    fn catalogue_worktrees_order_and_sealing() {
        // C3 priority.
        assert_eq!(priority(true, true, true, true), 0);
        assert_eq!(priority(false, true, false, true), 1);
        assert_eq!(priority(false, false, true, true), 2);
        assert_eq!(priority(false, false, false, true), 3);
        assert_eq!(priority(false, false, false, false), 4);
        // The oldest quarter of the worktrees goes; the others keep their order.
        let make = |at: u64| cat_wt(&format!("{at:016x}"), at, "/p");
        let mut wts: Vec<CatWt> = [5, 1, 3, 2, 4, 0, 7, 6].into_iter().map(make).collect();
        drop_oldest(&mut wts);
        let left: Vec<u64> = wts.iter().map(|w| w.at).collect();
        assert_eq!(left, vec![5, 3, 2, 4, 7, 6]);
        // A catalogue with a repository, a worktree and a tombstone, sealed and read back.
        let key = crate::synckey::test_key();
        let tag = key.vault_tag(&catalog_label(PEER));
        let repo = CatRepo {
            name: "app".to_string(),
            top: "/src/app".to_string(),
            tags: vec!["ab".repeat(16)],
            wt: Some("a".repeat(16)),
            last_up: Some(7),
            at: Some(DAY_MS),
            active: true,
            ..CatRepo::default()
        };
        let gone = Gone {
            wt: "e".repeat(16),
            origin: (PEER.to_string(), "e".repeat(16)),
            at: 9,
        };
        let mut c = Catalog {
            machine: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            os: "windows".to_string(),
            at: 1,
            repos: vec![repo],
            wts: vec![cat_wt(&"b".repeat(16), 3, "/src/feat")],
            gone: vec![gone],
            bad: Vec::new(),
        };
        if let Some(w) = c.wts.first_mut() {
            w.base = Some("c".repeat(40));
            w.unpushed = 2;
            w.from = Some("9".repeat(16));
            w.kept = true;
            w.remade = Some(1_700_000_000_000);
        }
        let (sealed, fp) = seal_catalog(&key, &tag, c.clone()).unwrap();
        let plain = syncfmt::open_vault(&key, &tag, &sealed).unwrap();
        let v: Value = serde_json::from_slice(&plain).unwrap();
        let origin = json!({"machine": PEER, "wt": "b".repeat(16)});
        assert_eq!(v["wts"][0]["origin"], origin);
        assert_eq!(v["repos"][0]["active"], true);
        let back = parse_catalog(&v, PEER).unwrap();
        assert_eq!(back, c, "read back as it was put");
        // A 2.3 catalogue: the same repositories, no worktrees.
        let mut old = v.clone();
        if let Some(o) = old.as_object_mut() {
            o.remove("wts");
            o.remove("gone");
        }
        let read = parse_catalog(&old, PEER).unwrap();
        assert_eq!(read.repos, c.repos);
        assert!(read.wts.is_empty() && read.gone.is_empty());
        // An unsafe `rel` skips the worktree with a problem row.
        let mut odd = v.clone();
        odd["wts"][0]["rel"] = json!("../x");
        let read = parse_catalog(&odd, PEER).unwrap();
        assert!(read.wts.is_empty());
        assert_eq!(read.bad, vec!["feat".to_string()]);
        // Uploads, the time and the order of the worktrees are no change.
        let mut later = c.clone();
        later.repos[0].last_up = Some(99);
        later.at = 50;
        let (_, same) = seal_catalog(&key, &tag, later).unwrap();
        assert_eq!(same, fp);
        let mut two = c.clone();
        two.wts.push(cat_wt(&"d".repeat(16), 4, "/src/other"));
        let (_, ab) = seal_catalog(&key, &tag, two.clone()).unwrap();
        two.wts.reverse();
        let (_, ba) = seal_catalog(&key, &tag, two).unwrap();
        assert_eq!(ab, ba);
        assert_ne!(ab, fp);
        // Too large (folder names that do not compress): the oldest worktrees go first;
        // repositories and tombstones stay.
        let noise = |i: u64| -> String {
            let part = |j: u32| hex(&sha256(format!("{i} {j}").as_bytes()));
            (0..62).map(part).collect()
        };
        let big = |i: u64| cat_wt(&format!("{i:016x}"), i, &format!("/src/{}", noise(i)));
        c.wts = (0..64u64).map(big).collect();
        let (sealed, _) = seal_catalog(&key, &tag, c.clone()).unwrap();
        assert!(sealed.len() <= VAULT_BODY_MAX);
        let plain = syncfmt::open_vault(&key, &tag, &sealed).unwrap();
        let cut = parse_catalog(&serde_json::from_slice(&plain).unwrap(), PEER).unwrap();
        assert_eq!(cut.repos, c.repos);
        assert_eq!(cut.gone, c.gone);
        let kept = u64::try_from(cut.wts.len()).unwrap();
        assert!((1..64).contains(&kept), "{kept}");
        let oldest = cut.wts.iter().map(|w| w.at).min().unwrap();
        assert_eq!(oldest + kept, 64, "the newest stay");
    }

    #[test]
    fn only_active_entries_are_copied_one_a_minute() {
        let now = 100 * DAY_MS;
        assert!(wanted(false, false, None, false, now), "a 2.3 catalogue");
        assert!(wanted(false, false, Some(now - DAY_MS), false, now));
        assert!(!wanted(false, false, Some(now - 15 * DAY_MS), false, now));
        assert!(wanted(false, true, Some(1), false, now), "active");
        assert!(wanted(false, false, Some(1), true, now), "[Copy]");
        assert!(wanted(true, false, Some(1), false, now), "copyAll");
        let t = Instant::now();
        let gap = Duration::from_secs(60);
        assert_eq!(download_wait(None, t, gap, false), None);
        let left = download_wait(Some(t), t + Duration::from_secs(20), gap, false);
        assert_eq!(left, Some(Duration::from_secs(40)));
        let done = t + Duration::from_secs(61);
        assert_eq!(download_wait(Some(t), done, gap, false), None);
        let busy = download_wait(None, t, gap, true);
        assert_eq!(busy, Some(SLICE), "uploads wait for the speed limit");
        assert_eq!(CLONE_GAP, Duration::ZERO, "no gap in the tests");
    }

    #[test]
    fn worktrees_are_made_linked_and_removed_on_tombstones() {
        let Some((bare, src)) = test_pushed("mirror-wt") else {
            return;
        };
        let (core, base) = test_core("mirror-wt-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let parent = base.join("copies");
        let url = file_url(&bare);
        let copy = gitclone::clone_for_mirror(&core, &parent, "app", &url, None, None).unwrap();
        tgit(&src, &["checkout", "-q", "-b", "feat"]);
        twrite(&src, "f.txt", b"f\n");
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "feat"]);
        tgit(&src, &["push", "-q", "origin", "feat"]);
        let head = tgit(&src, &["rev-parse", "HEAD"]);
        // A worktree made here (the peer has a copy of it in a folder of another name).
        let mine = parent.join("mine");
        let mine_s = display(&mine);
        let add = ["worktree", "add", "-q", "-b", "mine", mine_s.as_str()];
        tgit(&copy, &add);
        syncwt::discover(&core, &mine).unwrap();
        let noted = syncwt::known_checkouts(&core);
        let is_mine = |c: &&CheckoutEntry| c.branch.as_deref() == Some("mine");
        let mine_ck = noted.iter().find(is_mine).unwrap();
        // The peer's catalogue: its main checkout (copied here) and three worktrees.
        let peer_wt = "b".repeat(16);
        let origin = (PEER.to_string(), peer_wt.clone());
        let mut feat = cat_wt(&peer_wt, now_ms(), "C:\\src\\app\\feat");
        feat.wt_tag = syncwt::wt_tag(&key, &origin);
        feat.head = Some(head);
        let mut renamed = cat_wt(&"c".repeat(16), now_ms(), "C:\\elsewhere\\renamed");
        renamed.origin = (TEST_MACHINE.to_string(), mine_ck.wt.clone());
        renamed.name = "renamed".to_string();
        renamed.branch = Some("mine".to_string());
        let mut lost = cat_wt(&"d".repeat(16), now_ms(), "C:\\elsewhere\\old");
        lost.origin = (TEST_MACHINE.to_string(), "f".repeat(16));
        lost.name = "old".to_string();
        let repo = CatRepo {
            name: "app".to_string(),
            top: "C:\\src\\app".to_string(),
            tags: vec!["ab".repeat(16)],
            wt: Some("a".repeat(16)),
            ..CatRepo::default()
        };
        let mut catalog = Catalog {
            machine: PEER.to_string(),
            repos: vec![repo],
            wts: vec![feat.clone(), renamed, lost],
            ..Catalog::default()
        };
        let copied = RepoStatus {
            state: "copied".to_string(),
            top: Some(display(&copy)),
            ..RepoStatus::default()
        };
        let statuses = std::slice::from_ref(&copied);
        let mut peer = PeerRec {
            machine_id: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            on: true,
            parent: display(&parent),
            ..PeerRec::default()
        };
        let known = syncstore::known_repos(&core);
        let views: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &known, &views);
        let (rows, _) = mirror_wts(&core, &cx, &catalog, statuses);
        assert_eq!(rows.len(), 3, "{rows:?}");
        // Made nested, as on the peer, on its branch from the remote.
        let made = copy.join(".claude").join("worktrees").join("feat");
        assert_eq!(rows[0].state, "copied", "{:?}", rows[0]);
        let top = PathBuf::from(rows[0].top.clone().unwrap());
        assert!(same_path(&top, &made), "{}", display(&top));
        let note = "Made worktree feat on branch feat, like on WINDOWS-PC.";
        assert_eq!(rows[0].note.as_deref(), Some(note));
        assert_eq!(tgit(&made, &["symbolic-ref", "--short", "HEAD"]), "feat");
        assert!(made.join("f.txt").is_file());
        let noted = syncwt::known_checkouts(&core);
        let ours = |c: &&CheckoutEntry| c.origin.as_ref() == Some(&origin);
        let copy_ck = noted.iter().find(ours).unwrap();
        assert_eq!(copy_ck.wt_tag.as_deref(), Some(feat.wt_tag.as_str()));
        // Made here first: linked to the checkout here, whatever its folder is called there.
        assert_eq!(rows[1].state, "copied", "{:?}", rows[1]);
        let top = PathBuf::from(rows[1].top.clone().unwrap());
        assert!(same_path(&top, &mine));
        // Made here first and gone here.
        let gone = "WINDOWS-PC has a copy of worktree old, which is gone here.";
        assert_eq!(rows[2].note.as_deref(), Some(gone));
        assert_eq!(rows[2].action.as_deref(), Some("copy"));
        // The next pass finds the copy by its origin: no second worktree.
        peer.wts = rows;
        let cx = pass_ctx(&peer, &known, &views);
        let (again, _) = mirror_wts(&core, &cx, &catalog, statuses);
        assert_eq!(again[0].state, "copied", "{:?}", again[0]);
        assert_eq!(again[0].note, None);
        stop_watchers(&core);
        // Missing from the catalogue is no reason to remove it.
        catalog.wts.clear();
        peer.wts = again;
        let cx = pass_ctx(&peer, &known, &views);
        let (rows, _) = bury(&core, &cx, &catalog);
        assert!(rows.is_empty() && made.is_dir());
        // A tombstone of a worktree the catalogue lists again (made again there) is no reason.
        catalog.gone = vec![Gone {
            wt: peer_wt.clone(),
            origin: origin.clone(),
            at: now_ms(),
        }];
        catalog.wts = vec![feat.clone()];
        let (rows, _) = bury(&core, &cx, &catalog);
        assert!(rows.is_empty() && made.join("f.txt").is_file(), "{rows:?}");
        catalog.wts.clear();
        // A tombstone: a copy with an ignored file of its own is kept …
        twrite(&copy, ".git/info/exclude", b".env\n");
        twrite(&made, ".env", b"TOKEN=synthetic\n");
        let (rows, _) = bury(&core, &cx, &catalog);
        assert_eq!(rows.len(), 1, "{rows:?}");
        let kept = "WINDOWS-PC removed worktree feat. The copy here has files that are not on \
                    WINDOWS-PC, so it was kept.";
        assert_eq!(rows[0].note.as_deref(), Some(kept));
        assert_eq!(rows[0].action.as_deref(), Some("remove"));
        assert!(made.join("f.txt").is_file());
        // … a clean one goes, with its link (the kept row has no link key); its branch stays.
        peer.wts = rows;
        let cx = pass_ctx(&peer, &known, &views);
        let keys = crate::syncauto::link_keys_of(&core, PEER, &peer_wt);
        assert_eq!(keys.len(), 1);
        std::fs::remove_file(made.join(".env")).unwrap();
        let (rows, unlinked) = bury(&core, &cx, &catalog);
        assert!(rows.is_empty(), "{rows:?}");
        assert_eq!(unlinked, keys);
        assert!(!made.exists());
        assert!(tgit(&copy, &["branch", "--list", "feat"]).contains("feat"));
        let left = syncwt::known_checkouts(&core);
        assert!(!left.iter().any(|c| c.origin.as_ref() == Some(&origin)));
        // [Remove here] (C6.6): a kept copy goes with its own files; its branch stays.
        let kept = parent.join("kept");
        let kept_s = display(&kept);
        tgit(
            &copy,
            &["worktree", "add", "-q", "-b", "kept", kept_s.as_str()],
        );
        twrite(&kept, "untracked.txt", b"only here\n");
        syncwt::discover(&core, &kept).unwrap();
        let is_kept = |c: &CheckoutEntry| c.branch.as_deref() == Some("kept");
        let found = syncwt::known_checkouts(&core);
        let ck = found.into_iter().find(is_kept).unwrap();
        let theirs = "e".repeat(16);
        let from = (PEER.to_string(), theirs.clone());
        let marked = CheckoutEntry {
            origin: Some(from),
            ..ck
        };
        syncwt::note_checkout(&core, marked);
        let row = RepoStatus {
            state: "kept".to_string(),
            peer_wt: Some(theirs.clone()),
            key: Some("k-kept".to_string()),
            ..RepoStatus::default()
        };
        let stored = PeerRec {
            wts: vec![row],
            links: vec!["k-kept".to_string()],
            ..peer.clone()
        };
        state(&core).peers = vec![stored];
        remove_here(&core, PEER, &theirs).unwrap();
        assert!(!kept.exists());
        assert!(tgit(&copy, &["branch", "--list", "kept"]).contains("kept"));
        assert!(!syncwt::known_checkouts(&core).iter().any(is_kept));
        {
            let st = state(&core);
            assert!(st.peers[0].wts.is_empty(), "its row goes");
            assert!(st.peers[0].links.is_empty(), "its link goes");
        }
        let again = remove_here(&core, PEER, &theirs).unwrap_err();
        assert_eq!(again.code, "E_NOTFOUND");
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_new_worktree_with_an_old_id_is_not_linked_to_an_old_copy() {
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            ..PeerRec::default()
        };
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        // Never made again: the peer's copy is of it even on another branch (it switched before
        // the first link, R2B2).
        let mut ck = CheckoutEntry {
            wt: "c".repeat(16),
            branch: Some("fix-b".to_string()),
            ..CheckoutEntry::default()
        };
        let mut w = cat_wt(&"d".repeat(16), 1, "/mac/app/fix");
        w.origin = (TEST_MACHINE.to_string(), ck.wt.clone());
        w.branch = Some("fix-a".to_string());
        assert!(takes_link(&cx, &ck, &w), "a copy that switched branches");
        // Made here again with the id of a removed worktree, on another branch than the
        // peer's copy of the removed one.
        ck.remade_at = Some(1);
        assert!(!takes_link(&cx, &ck, &w), "a copy of the old one");
        w.branch = Some("fix-b".to_string());
        assert!(takes_link(&cx, &ck, &w));
        w.branch = None;
        w.detached = true;
        assert!(takes_link(&cx, &ck, &w), "a detached copy");
        // A link made before stays: a branch switch is the link's business.
        w.branch = Some("fix-a".to_string());
        w.detached = false;
        let linked = [LinkView {
            wt: ck.wt.clone(),
            kind: "pair".to_string(),
            peer_machine: PEER.to_string(),
            peer_wt: Some(w.wt.clone()),
            ..LinkView::default()
        }];
        let cx = pass_ctx(&peer, &[], &linked);
        assert!(takes_link(&cx, &ck, &w));
    }

    /// R2B6: a new branch with no commit of its own (nothing unpushed, on no remote) is made at
    /// the peer's HEAD, not detached; with commits but no base here, or detached, it is.
    #[test]
    fn a_fresh_branch_is_copied_on_its_branch() {
        let Some(dir) = crate::syncgit::test_repo("mirror-fresh", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("mirror-fresh-core");
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let mut w = cat_wt(&"f".repeat(16), now_ms(), "C:\\src\\app\\feat");
        w.head = Some(head.clone());
        let fresh = WtSpec::FromBase {
            branch: "feat".to_string(),
            base: head.clone(),
        };
        assert_eq!(wt_spec(&core, &dir, &w).unwrap(), fresh);
        let detached = WtSpec::Detached(head);
        w.unpushed = 2;
        assert_eq!(wt_spec(&core, &dir, &w).unwrap(), detached);
        w.unpushed = 0;
        w.detached = true;
        assert_eq!(wt_spec(&core, &dir, &w).unwrap(), detached);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R2B3: a copy kept after the peer removed its worktree is not the copy of a worktree the
    /// peer makes again with that id, nor is its folder of the last pass.
    #[test]
    fn a_kept_copy_is_not_bound_to_a_worktree_made_again() {
        let (core, base) = test_core("mirror-kept");
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            ..PeerRec::default()
        };
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        let theirs = "e".repeat(16);
        let top = base.join("app-fix");
        std::fs::create_dir_all(&top).unwrap();
        let ck = CheckoutEntry {
            repo_key: "1".repeat(16),
            wt: "c".repeat(16),
            main_wt: "a".repeat(16),
            top: display(&top),
            origin: Some((PEER.to_string(), theirs.clone())),
            ..CheckoutEntry::default()
        };
        syncwt::note_checkout(&core, ck.clone());
        let w = cat_wt(&theirs, 1, "/mac/app/fix");
        assert!(wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_some());
        syncwt::mark_kept(&core, &ck.wt, 5);
        assert!(kept_copy(&core, &top));
        assert!(wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_none());
        let row = RepoStatus {
            top: Some(ck.top.clone()),
            ..RepoStatus::default()
        };
        assert!(wt_copy(&core, &cx, &w, Some(&row), &mut Vec::new()).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A copy here of the peer's worktree `theirs` at `top` (made, not noted as kept).
    fn noted_copy(core: &Core, theirs: &str, top: &Path) -> CheckoutEntry {
        std::fs::create_dir_all(top).unwrap();
        let ck = CheckoutEntry {
            repo_key: "1".repeat(16),
            wt: "c".repeat(16),
            main_wt: "a".repeat(16),
            top: display(top),
            origin: Some((PEER.to_string(), theirs.to_string())),
            ..CheckoutEntry::default()
        };
        syncwt::note_checkout(core, ck.clone());
        ck
    }

    /// R3B1: a worktree the peer made again from this computer's kept copy ([Make it again],
    /// `from`) takes that copy back: no longer kept, with the peer's `remadeAt`.
    #[test]
    fn a_kept_copy_is_taken_back_by_the_worktree_made_again_from_it() {
        let (core, base) = test_core("mirror-from");
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            ..PeerRec::default()
        };
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        let theirs = "e".repeat(16);
        let top = base.join("app-fix");
        let ck = noted_copy(&core, &theirs, &top);
        syncwt::mark_kept(&core, &ck.wt, 5);
        let mut w = cat_wt(&theirs, 1, "/pc/app/fix");
        w.remade = Some(77);
        assert!(
            wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_none(),
            "kept"
        );
        w.from = Some(ck.wt.clone());
        let found = wt_copy(&core, &cx, &w, None, &mut Vec::new()).unwrap();
        assert!(same_path(&found.0, &top));
        let now = syncwt::checkout(&core, &ck.wt).unwrap();
        assert_eq!((now.kept_from, now.peer_remade), (None, Some(77)));
        assert!(!kept_copy(&core, &top));
        // The next passes find it as the copy, `from` or not.
        w.from = None;
        assert!(wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R3B4: a copy of the peer's worktree from before it was made again there (another
    /// `remadeAt`: this computer never saw the tombstone) is retired, here kept as it is not a
    /// checkout git can remove, and not used for the worktree made again.
    #[test]
    fn a_copy_of_a_worktree_made_again_meanwhile_is_retired() {
        let (core, base) = test_core("mirror-remade");
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            ..PeerRec::default()
        };
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        let theirs = "e".repeat(16);
        let top = base.join("app-fix");
        let ck = noted_copy(&core, &theirs, &top);
        let mut w = cat_wt(&theirs, 1, "/pc/app/fix");
        // A copy noted before 2.4.x takes the current one.
        assert!(wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_some());
        assert_eq!(
            syncwt::checkout(&core, &ck.wt).unwrap().peer_remade,
            Some(0)
        );
        assert!(wt_copy(&core, &cx, &w, None, &mut Vec::new()).is_some());
        // Made again there while this computer was off.
        w.remade = Some(9);
        let row = RepoStatus {
            top: Some(ck.top.clone()),
            ..RepoStatus::default()
        };
        assert!(wt_copy(&core, &cx, &w, Some(&row), &mut Vec::new()).is_none());
        assert!(kept_copy(&core, &top) && top.is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R4B1, R3B2: the folder of a nested worktree holds the copy kept after the removal of an
    /// older worktree there: the new copy is made beside it, `<rel> (2)`, and linked, so the
    /// peer's folder maps into it (not into the kept copy). With no folder beside it free, a row
    /// with the kept copy's folder and [Remove here], which removes the kept copy (the worktree
    /// stays wanted). A kept copy whose folder was deleted by hand is forgotten.
    #[test]
    fn a_kept_copy_in_the_folder_gets_the_new_copy_beside_it() {
        let Some(main) = crate::syncgit::test_repo("mirror-kept-row", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("mirror-kept-row-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let (older, theirs, other) = ("d".repeat(16), "e".repeat(16), "f".repeat(16));
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            on: true,
            wanted: vec![other.clone()],
            ..PeerRec::default()
        };
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        let top = main.join(".claude").join("worktrees").join("feat");
        let top_s = display(&top);
        tgit(
            &main,
            &["worktree", "add", "-q", "-b", "old", top_s.as_str()],
        );
        twrite(&top, "old.txt", b"old\n");
        let ck = noted_copy(&core, &older, &top);
        syncwt::mark_kept(&core, &ck.wt, 5);
        let peer_top = "C:\\src\\app\\.claude\\worktrees\\feat";
        let origin = (PEER.to_string(), theirs.clone());
        let mut w = cat_wt(&theirs, now_ms(), peer_top);
        w.wt_tag = syncwt::wt_tag(&key, &origin);
        w.head = Some(tgit(&main, &["rev-parse", "HEAD"]));
        let row = mirror_wt(&core, &cx, &w, &main, None, &mut Vec::new());
        assert_eq!(row.state, "copied", "{row:?}");
        let beside = main.join(".claude").join("worktrees").join("feat (2)");
        assert!(same_path(Path::new(row.top.as_deref().unwrap()), &beside));
        assert!(beside.join("a.txt").is_file() && top.join("old.txt").is_file());
        let ours = |c: &&CheckoutEntry| c.origin.as_ref() == Some(&origin);
        let made = syncwt::known_checkouts(&core);
        let made = made.iter().find(ours).unwrap();
        assert_eq!(made.rel.as_deref(), Some(".claude/worktrees/feat (2)"));
        // A terminal in the peer's folder goes on in the new copy.
        let mapped = crate::syncpub::map_path(&core, PEER, peer_top).unwrap();
        assert!(
            same_path(&mapped.path, &beside),
            "{}",
            display(&mapped.path)
        );
        // No folder beside it free: told, with the kept copy's folder.
        let all_taken = |_: &Path| Slot::Taken;
        let told = plan_copy(&core, &main, &w, &all_taken).err().flatten();
        assert!(told.is_some_and(|f| same_path(&f, &top)));
        let free = CatWt {
            rel: Some(".claude/worktrees/free".to_string()),
            ..cat_wt(&theirs, now_ms(), peer_top)
        };
        assert_eq!(plan_copy(&core, &main, &free, &all_taken), Err(None));
        let w = cat_wt(&other, now_ms(), "C:\\src\\app\\feat");
        let text = "feat: not copied: the kept copy of the removed worktree is in its folder.";
        let row = RepoStatus {
            top: Some(display(&top)),
            ..wt_status(&w, "waiting")
        };
        let row = row.problem("worktree", text.to_string(), Some("remove"));
        state(&core).peers = vec![PeerRec {
            wts: vec![row],
            ..peer.clone()
        }];
        remove_here(&core, PEER, &other).unwrap();
        assert!(!top.exists() && beside.join("a.txt").is_file());
        assert!(syncwt::checkout(&core, &ck.wt).is_none());
        {
            let st = state(&core);
            assert!(st.peers[0].wts.is_empty(), "its row goes");
            assert_eq!(st.peers[0].wanted, vec![other.clone()], "still wanted");
        }
        // Deleted by hand: forgotten, and the folder is free.
        let ck = noted_copy(&core, &older, &top);
        syncwt::mark_kept(&core, &ck.wt, 5);
        assert!(kept_copy(&core, &top));
        std::fs::remove_dir_all(&top).unwrap();
        assert!(!kept_copy(&core, &top));
        assert!(syncwt::checkout(&core, &ck.wt).is_none());
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R4B2: a clean copy of a worktree the peer made again meanwhile (R3B4) is removed, and the
    /// new copy made in its folder gets a link of its own: none of the old link's state, its
    /// first Get to come, and the pass keeps it. A link a row took over stays too.
    #[test]
    fn a_new_copy_in_the_folder_of_a_retired_one_gets_a_new_link() {
        let Some(main) = crate::syncgit::test_repo("mirror-relink", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("mirror-relink-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let theirs = "e".repeat(16);
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            on: true,
            ..PeerRec::default()
        };
        let origin = (PEER.to_string(), theirs.clone());
        let peer_top = "C:\\src\\app\\.claude\\worktrees\\feat";
        let mut w = cat_wt(&theirs, now_ms(), peer_top);
        w.wt_tag = syncwt::wt_tag(&key, &origin);
        w.head = Some(tgit(&main, &["rev-parse", "HEAD"]));
        w.remade = Some(1);
        let none: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &[], &none);
        let first = mirror_wt(&core, &cx, &w, &main, None, &mut Vec::new());
        assert_eq!(first.state, "copied", "{first:?}");
        let old = first.link.clone().unwrap();
        let fresh = |k: &str| crate::syncauto::test_fresh(&core, k);
        crate::syncauto::test_took(&core, &old, ("0123456789abcdef".to_string(), 7));
        assert_eq!(fresh(&old), Some((false, false)));
        // Made again there while this computer slept (no tombstone seen): the old copy goes, and
        // the new one in its folder is linked anew.
        w.remade = Some(2);
        state(&core).last_download = None;
        let views = crate::syncauto::link_views(&core);
        let cx = pass_ctx(&peer, &[], &views);
        let mut unlinked = Vec::new();
        let row = mirror_wt(&core, &cx, &w, &main, Some(&first), &mut unlinked);
        assert_eq!(row.state, "copied", "{row:?}");
        let top = main.join(".claude").join("worktrees").join("feat");
        assert!(same_path(Path::new(row.top.as_deref().unwrap()), &top));
        let new = row.link.clone().unwrap();
        assert_eq!(fresh(&new), Some((true, true)));
        keep_used(&mut unlinked, &[row]);
        crate::syncauto::unlink_keys(&core, &unlinked);
        let keys = crate::syncauto::link_keys_of(&core, PEER, &theirs);
        assert_eq!(keys, vec![new]);
        // A row that took a link over (not new) keeps it.
        let taken = RepoStatus {
            key: Some("k1".to_string()),
            ..RepoStatus::default()
        };
        let mut gone = vec!["k1".to_string(), "k2".to_string()];
        keep_used(&mut gone, &[taken]);
        assert_eq!(gone, vec!["k2".to_string()]);
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&main);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// R3B3: a copy the peer kept is not linked to a worktree made again here, on its branch or
    /// with a link from before, unless the worktree was made again from it or [Make it again]
    /// asked for it.
    #[test]
    fn a_kept_copy_of_the_peer_is_taken_only_on_purpose() {
        let mut peer = PeerRec {
            machine_id: PEER.to_string(),
            ..PeerRec::default()
        };
        let mut ck = CheckoutEntry {
            wt: "c".repeat(16),
            branch: Some("fix-a".to_string()),
            ..CheckoutEntry::default()
        };
        let mut w = cat_wt(&"d".repeat(16), 1, "/mac/app/fix");
        w.origin = (TEST_MACHINE.to_string(), ck.wt.clone());
        w.branch = Some("fix-a".to_string());
        w.kept = true;
        let linked = [LinkView {
            wt: ck.wt.clone(),
            kind: "pair".to_string(),
            peer_machine: PEER.to_string(),
            peer_wt: Some(w.wt.clone()),
            ..LinkView::default()
        }];
        let cx = pass_ctx(&peer, &[], &linked);
        assert!(
            !takes_link(&cx, &ck, &w),
            "kept: same branch, a link from before"
        );
        ck.made_from = Some(w.wt.clone());
        assert!(takes_link(&cx, &ck, &w), "made again from it");
        ck.made_from = None;
        peer.wanted = vec![w.wt.clone()];
        let cx = pass_ctx(&peer, &[], &linked);
        assert!(takes_link(&cx, &ck, &w), "[Make it again]");
        peer.wanted.clear();
        let cx = pass_ctx(&peer, &[], &linked);
        w.kept = false;
        assert!(takes_link(&cx, &ck, &w), "no longer kept");
    }

    #[test]
    fn a_new_branch_without_an_upstream_has_a_base() {
        let Some((bare, src)) = test_pushed("mirror-base") else {
            return;
        };
        let pushed = tgit(&src, &["rev-parse", "HEAD"]);
        let wt = src.with_file_name(format!("tp-svc-mirror-base-w-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt);
        let wt_s = display(&wt);
        let add = ["worktree", "add", "-q", "-b", "feat", wt_s.as_str()];
        tgit(&src, &add);
        for name in ["one.txt", "two.txt"] {
            twrite(&wt, name, b"x\n");
            tgit(&wt, &["add", "-A"]);
            tgit(&wt, &["commit", "-q", "-m", name]);
        }
        // No upstream, and no `origin/HEAD` (the repository was not cloned): the last commit
        // that is on a remote; the upload bundles the commits from it (R2B1).
        assert_eq!(merge_base(&wt), Some(pushed));
        let info = crate::syncup::commits_info(&crate::syncgit::test_ref(&wt));
        assert_eq!(info, json!({"ok": true, "count": 2}));
        let _ = std::fs::remove_dir_all(&wt);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn a_worktree_copy_deleted_by_hand_is_made_again() {
        let Some((bare, src)) = test_pushed("mirror-wt-del") else {
            return;
        };
        let (core, base) = test_core("mirror-wt-del-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let parent = base.join("copies");
        let url = file_url(&bare);
        let copy = gitclone::clone_for_mirror(&core, &parent, "app", &url, None, None).unwrap();
        tgit(&src, &["checkout", "-q", "-b", "feat"]);
        twrite(&src, "f.txt", b"f\n");
        tgit(&src, &["add", "-A"]);
        tgit(&src, &["commit", "-q", "-m", "feat"]);
        tgit(&src, &["push", "-q", "origin", "feat"]);
        // The copy was made, then its folder was deleted by hand with the folders above it
        // (R2B5): git still lists it.
        let made = copy.join(".claude").join("worktrees").join("feat");
        let made_s = display(&made);
        tgit(&copy, &["fetch", "-q", "origin", "feat:feat"]);
        tgit(&copy, &["worktree", "add", "-q", made_s.as_str(), "feat"]);
        std::fs::remove_dir_all(copy.join(".claude")).unwrap();
        let listed = syncgit::worktrees(&copy).unwrap();
        assert!(listed.iter().any(stale), "{listed:?}");
        assert_eq!(slot_of(&listed, &made, Some("feat")), Slot::Free);
        // The next pass makes it again in the same place.
        let peer_wt = "b".repeat(16);
        let origin = (PEER.to_string(), peer_wt.clone());
        let mut feat = cat_wt(&peer_wt, now_ms(), "C:\\src\\app\\feat");
        feat.wt_tag = syncwt::wt_tag(&key, &origin);
        let peer = PeerRec {
            machine_id: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            on: true,
            parent: display(&parent),
            ..PeerRec::default()
        };
        let known = syncstore::known_repos(&core);
        let views: Vec<LinkView> = Vec::new();
        let cx = pass_ctx(&peer, &known, &views);
        let row = mirror_wt(&core, &cx, &feat, &copy, None, &mut Vec::new());
        assert_eq!(row.state, "copied", "{row:?}");
        assert!(made.join("f.txt").is_file());
        assert_eq!(tgit(&made, &["symbolic-ref", "--short", "HEAD"]), "feat");
        stop_watchers(&core);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&base);
    }
}
