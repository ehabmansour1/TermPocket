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

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::gitclone;
use crate::params::opt_str;
use crate::svccore::{Caller, Core};
use crate::syncfmt::{self, clean_text, valid_machine, VAULT_BODY_MAX};
use crate::syncgit;
use crate::synckey::SyncKey;
use crate::syncnet;
use crate::syncstore::{self, RepoEntry};
use crate::util::{atomic_write, display, hex, load_json, lock, now_ms, sha256, str_of};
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
}

impl RepoStatus {
    fn of(repo: &CatRepo, state: &str) -> RepoStatus {
        RepoStatus {
            name: repo.name.clone(),
            remote: repo.remote.clone(),
            state: state.to_string(),
            peer_top: repo.top.clone(),
            ..RepoStatus::default()
        }
    }

    fn failed(mut self, e: &SvcError) -> RepoStatus {
        self.state = state_of(e).to_string();
        self.error = Some(e.message.clone());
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
}

/// A computer's catalogue of repositories.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Catalog {
    machine: String,
    name: String,
    os: String,
    at: u64,
    repos: Vec<CatRepo>,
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
/// catalogue of a mirrored computer brings a pass.
pub(crate) fn on_vault_push(core: &Arc<Core>, msg: &Value) {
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

/// This computer's catalogue: its known repositories that are still there, newest first.
fn build_catalog(core: &Core) -> Result<Catalog, SvcError> {
    let machine = core.machine_id()?;
    let mut name = core.engine_host();
    if name.is_empty() {
        name = machine.clone();
    }
    let heads = lock(&core.sync.mirror).heads.clone();
    let mut repos = Vec::new();
    for e in syncstore::known_repos(core) {
        if repos.len() >= REPOS_MAX {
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
        repos.push(CatRepo {
            name: folder,
            remote: remote.unwrap_or_default(),
            root: e.root.clone(),
            branch,
            head,
            ws: Some(e.ws.clone()).filter(|ws| valid_ws(ws)),
            top: e.top.clone(),
            tags: e.tags.clone(),
        });
    }
    Ok(Catalog {
        machine,
        name: clean_text(&name, NAME_MAX),
        os: std::env::consts::OS.to_string(),
        at: now_ms(),
        repos,
    })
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

fn repo_json(r: &CatRepo) -> Value {
    json!({
        "name": r.name, "remote": r.remote, "root": r.root, "branch": r.branch, "head": r.head,
        "ws": r.ws, "top": r.top, "tags": r.tags,
    })
}

/// The catalogue's JSON: `{v:1, machine:{id, name, os}, at, repos:[{name, remote, root, branch,
/// head, ws, top, tags}]}`.
fn catalog_json(c: &Catalog) -> Value {
    let repos: Vec<Value> = c.repos.iter().map(repo_json).collect();
    let machine = json!({"id": c.machine, "name": c.name, "os": c.os});
    json!({"v": 1, "machine": machine, "at": c.at, "repos": repos})
}

/// The sealed catalogue (repositories dropped from the end until it fits in a vault ref) and its
/// fingerprint (without the time, and without the order: the most recently used repository
/// coming first is no change to put on the relay).
fn seal_catalog(key: &SyncKey, tag: &str, mut c: Catalog) -> Result<(Vec<u8>, String), SvcError> {
    loop {
        let value = catalog_json(&c);
        let sealed = syncfmt::seal_vault(key, tag, value.to_string().as_bytes())?;
        if sealed.len() <= VAULT_BODY_MAX || c.repos.is_empty() {
            let mut timeless = value;
            set_field(&mut timeless, "at", Value::from(0));
            if let Some(list) = timeless.get_mut("repos").and_then(Value::as_array_mut) {
                list.sort_by_key(|r| str_of(r, "top").to_string());
            }
            let fp = hex(&sha256(timeless.to_string().as_bytes()));
            return Ok((sealed, fp));
        }
        let keep = c.repos.len() * 3 / 4;
        c.repos.truncate(keep);
    }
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
    Some(CatRepo {
        name,
        remote: plain_text(v, "remote", TEXT_MAX).unwrap_or_default(),
        root: oid("root"),
        branch: plain_text(v, "branch", BRANCH_MAX),
        head: oid("head"),
        ws: ws.map(str::to_string),
        top,
        tags,
    })
}

/// A catalogue as `machine` put it (`None`: not one, or another computer's).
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
    Some(Catalog {
        machine: machine.to_string(),
        name: clean_text(str_of(m, "name"), NAME_MAX),
        os: clean_text(str_of(m, "os"), 16),
        at: v.get("at").and_then(Value::as_u64).unwrap_or(0),
        repos,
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

/// Mirrors one computer: reads its catalogue, then works through its repositories one at a time.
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
        let status = mirror_repo(core, &peer, repo, &known, list.get(i), &cloning);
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
}

fn set_state(p: &mut PeerRec, i: usize, state: &str) {
    if let Some(r) = p.repos.get_mut(i) {
        r.state = state.to_string();
        r.error = None;
    }
}

/// A copy of the repository here: a known repository with one of its tags (the same root commit
/// or remote), else the folder this mirror made last time. (top, the folder that showed it).
fn local_copy(
    repo: &CatRepo,
    known: &[RepoEntry],
    prev: Option<&RepoStatus>,
) -> Option<(PathBuf, Option<String>)> {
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

/// One repository of the peer's catalogue: a copy here (one found by its tags, the one made last
/// time, or a new clone on the peer's branch), linked to the peer.
fn mirror_repo(
    core: &Arc<Core>,
    peer: &PeerRec,
    repo: &CatRepo,
    known: &[RepoEntry],
    prev: Option<&RepoStatus>,
    cloning: &dyn Fn(),
) -> RepoStatus {
    let out = RepoStatus::of(repo, "waiting");
    let (top, ws) = match local_copy(repo, known, prev) {
        Some(found) => found,
        None if repo.remote.is_empty() => {
            let e = SvcError::new("E_BADPARAM", NO_REMOTE);
            return out.failed(&e);
        }
        None => {
            cloning();
            let parent = Path::new(&peer.parent);
            let branch = repo.branch.as_deref();
            let made = gitclone::clone_for_mirror(core, parent, &repo.name, &repo.remote, branch);
            match made {
                Ok(top) => (top, None),
                Err(e) => return out.failed(&e),
            }
        }
    };
    match link_in(core, ws.as_deref(), &top, peer, repo) {
        Ok((ws, key, new)) => RepoStatus {
            state: "copied".to_string(),
            ws: Some(ws),
            top: Some(display(&top)),
            link: new.then_some(key),
            ..out
        },
        Err(e) => {
            let mut failed = out.failed(&e);
            failed.top = Some(display(&top));
            failed
        }
    }
}

/// Links the copy at `top` to the peer, in the folder `ws` that showed it (else the copy is
/// opened as a folder of its own). (folder, link key, new).
fn link_in(
    core: &Arc<Core>,
    ws: Option<&str>,
    top: &Path,
    peer: &PeerRec,
    repo: &CatRepo,
) -> Result<(String, String, bool), SvcError> {
    let root = display(top);
    let them = (peer.machine_id.as_str(), peer.name.as_str());
    let peer_ws = repo.ws.as_deref();
    if let Some(w) = ws.and_then(|ws| core.workspace_by_id(ws).ok()) {
        match crate::syncauto::link_for_mirror(core, &w, &root, them, peer_ws) {
            Ok((key, new)) => return Ok((w.ws.clone(), key, new)),
            Err(e) if e.code == "E_EXISTS" => return Err(e),
            Err(_) => {}
        }
    }
    let info = crate::workspace::open_folder(core, top)?;
    let w = core.workspace_by_id(str_of(&info, "ws"))?;
    let (key, new) = crate::syncauto::link_for_mirror(core, &w, &root, them, peer_ws)?;
    Ok((w.ws.clone(), key, new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};
    use crate::syncgit::test_pushed;
    use crate::util::same_path;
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
        let hit = local_copy(&back.repos[0], &known, None).unwrap();
        assert_eq!(hit, (repo.top.clone(), Some(ws.clone())));
        let mut other = back.repos[0].clone();
        other.tags = vec!["ab".repeat(16)];
        assert!(local_copy(&other, &known, None).is_none());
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
}
