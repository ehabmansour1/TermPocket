//! The local sync store (M4 §3.8, §7): the sync key slot and its lazy provider, the files under
//! `<data>/sync/` (state, known repositories, received streams, uploads), the ciphertext object
//! cache, the fetch thread and its 2-minute timer, relay pushes, and `sync.changed` coalescing.
//!
//! Every lock in [`SyncCore`] is a leaf: it is never held while running git, emitting, waiting
//! for the network or taking another lock. The exception is `post`, which is outermost (§10.4;
//! the per-repository locks live with the handlers). The key provider runs with no lock held.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::SvcError;
use crate::svccore::Core;
use crate::syncfmt::{
    apply_record, body_objs, check_dseq, expire_sets, open_record, under_scope, validate_body,
    Body, Incoming, PendingSet, RelayLine, Seen,
};
use crate::synckey::{key_from_stored, SyncKey};
use crate::syncnet::{self, NetLink, NetState, NET_WAIT_MS};
use crate::util::{
    atomic_write, is_lower_hex, load_json, lock, now_ms, path_starts_with, quarantine, str_of,
};
use crate::SyncKeyFn;

pub(crate) use crate::syncfmt::StreamState;

const STATE_FILE: &str = "state.json";
const REPOS_FILE: &str = "repos.json";
const INBOX_FILE: &str = "inbox.json";
const UPLOADS_FILE: &str = "uploads.json";
/// A failing key provider is asked again after this long (§10.3 `key_state`).
const KEY_RETRY: Duration = Duration::from_secs(60);
/// Callers wait this long for another thread's provider call (a keychain prompt, RV38).
const KEY_WAIT: Duration = Duration::from_secs(60);
const DAY_MS: u64 = 24 * 3600 * 1000;
/// Streams, known repositories and cached objects older than this are dropped.
const KEEP_MS: u64 = 30 * DAY_MS;
const REPOS_MAX: usize = 128;
const WSS_MAX: usize = 8;
const CACHE_MAX: u64 = 256 * 1024 * 1024;
/// `sync.status {refresh:true}` fetches only when the last fetch is older than this.
const STATUS_FETCH_GAP: Duration = Duration::from_secs(15);
/// … and waits this long at most for that fetch.
const REFRESH_WAIT: Duration = Duration::from_secs(15);
/// `/usage` is read at most this often.
const USAGE_TTL: Duration = Duration::from_secs(60);
/// A 507 makes the server state `full` for this long.
const FULL_FOR: Duration = Duration::from_secs(600);
/// Pages of `GET /log` per repository and fetch, 500 records each.
const LOG_PAGES_MAX: usize = 200;
const LOG_LIMIT: u64 = 500;
/// Without relay pushes, open folder windows fetch this often.
const TIMER_TICKS: u64 = 120;
const EMIT_DELAY: Duration = Duration::from_millis(500);
const MERGE_MARKS_MAX: usize = 4096;
/// Export pages carry at most this much base64 (tests lower it).
const PAGE_LIMIT: u64 = 8 * 1024 * 1024;
const NO_KEY: &str = "Upload and Get need the sync key on this computer: turn them on in \
                      Welcome › Upload/Get, or enter the sync code from your other PC";
const LOCKED: &str = "the sync key is locked: allow TermPocket in the keychain";
const KEY_DAMAGED: &str =
    "the sync key on this computer is damaged: enter the sync code from your other PC";
/// Back after the relay was unreachable this long (a wake): the links Get first (2.4, C5.5).
const AWAY_GET_FIRST: Duration = Duration::from_secs(30);
/// A stream's record-level `got` (C5.1c), and the persisted link maps, at most.
const STREAM_GOT_MAX: usize = 2000;
const LINK_MAPS_MAX: usize = 512;

// ---- the shared state -----------------------------------------------------------------------

/// The sync part of `Core` (one per services instance).
pub(crate) struct SyncCore {
    key: Mutex<KeySlot>,
    key_ready: Condvar,
    pub(crate) net: Mutex<NetLink>,
    pub(crate) net_wait_ms: AtomicU64,
    store: Mutex<Store>,
    post: Mutex<()>,
    fetch: Mutex<FetchFlags>,
    /// Signalled when a fetch run ends (`FetchFlags::finished`).
    fetched: Condvar,
    emits: Mutex<BTreeMap<String, String>>,
    merges: Mutex<HashMap<String, u32>>,
    usage: Mutex<UsageCache>,
    timer: AtomicBool,
    /// This device's kid must be told to the relay (`devices/self`).
    announce: AtomicBool,
    pub(crate) live: Mutex<crate::synclive::LiveState>,
    pub(crate) page_limit: AtomicU64,
    /// K was loaded for the first time: fetch everything once the relay is reachable (what the
    /// other computers uploaded while this one was off).
    cold_fetch: AtomicBool,
    pub(crate) mirror: Mutex<crate::syncmirror::MirrorState>,
    /// Since when the relay is unreachable (2.4: a wake brings a Get first).
    away: Mutex<Option<Instant>>,
}

impl SyncCore {
    pub(crate) fn new() -> SyncCore {
        SyncCore {
            key: Mutex::new(KeySlot::default()),
            key_ready: Condvar::new(),
            net: Mutex::new(NetLink::new()),
            net_wait_ms: AtomicU64::new(NET_WAIT_MS),
            store: Mutex::new(Store::default()),
            post: Mutex::new(()),
            fetch: Mutex::new(FetchFlags::default()),
            fetched: Condvar::new(),
            emits: Mutex::new(BTreeMap::new()),
            merges: Mutex::new(HashMap::new()),
            usage: Mutex::new(UsageCache::default()),
            timer: AtomicBool::new(false),
            announce: AtomicBool::new(false),
            live: Mutex::new(crate::synclive::LiveState::new()),
            page_limit: AtomicU64::new(PAGE_LIMIT),
            cold_fetch: AtomicBool::new(false),
            mirror: Mutex::new(crate::syncmirror::MirrorState::default()),
            away: Mutex::new(None),
        }
    }
}

#[derive(Default)]
struct KeySlot {
    key: Option<Arc<SyncKey>>,
    provider: Option<SyncKeyFn>,
    /// A provider call is running (single flight).
    loading: bool,
    /// The provider failed ("locked" or "error") at that time.
    failed: Option<(Instant, &'static str)>,
    /// Bumped by `set_key` and `rotate_key`: a provider call that started before is stale (its
    /// late answer must not bring back a key that was replaced or forgotten meanwhile).
    generation: u64,
}

#[derive(Default)]
struct FetchFlags {
    running: bool,
    again: bool,
    /// The next fetch covers every repository.
    all: bool,
    /// … or only the repositories with these tags.
    tags: BTreeSet<String>,
    reason: String,
    started: Option<Instant>,
    /// The relay was reset (its new epoch, or "" when it sent none): done before the fetch.
    reset: Option<String>,
    /// Fetch requests so far (each one's ticket) and the newest ticket a finished run covered.
    queued: u64,
    finished: u64,
}

#[derive(Default)]
struct UsageCache {
    at: Option<Instant>,
    value: Option<Value>,
    full_at: Option<Instant>,
}

// ---- files ------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct StateFile {
    v: u32,
    /// The last dseq reserved by this computer.
    dseq: u64,
    epoch: String,
    /// This computer's relay device id (its own records are skipped).
    dev: String,
    cursors: BTreeMap<String, u64>,
    #[serde(rename = "maxDseq")]
    max_dseq: BTreeMap<String, BTreeMap<String, u64>>,
    /// The processed set: dev → [dseq, when].
    seen: BTreeMap<String, Vec<[u64; 2]>>,
    #[serde(rename = "repoTags")]
    repo_tags: BTreeMap<String, Vec<String>>,
    #[serde(rename = "lastFetch")]
    last_fetch: u64,
    /// Records sealed with another key, per relay device.
    #[serde(rename = "otherKey")]
    other_key: BTreeMap<String, u64>,
    /// Relay device id → its name (from records and from the relay's device list).
    names: BTreeMap<String, String>,
    /// repoKey → relay device → the highest seq it acknowledged (`seenBy`, §5.9).
    #[serde(rename = "relaySeen")]
    relay_seen: BTreeMap<String, BTreeMap<String, u64>>,
    warning: Option<String>,
    #[serde(rename = "warningAt")]
    warning_at: u64,
}

/// A repository this computer uploaded from or looked at (`repos.json`, §3.8). WP4 fills it from
/// its `RepoRef`; `last_seen` is set by [`note_repo`].
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct RepoEntry {
    /// `[rootTag?, remoteTag?]`, in that order.
    pub tags: Vec<String>,
    /// Absolute top folder, native separators.
    pub top: String,
    /// Absolute git common dir.
    pub common: String,
    pub branch: Option<String>,
    /// "sha1" or "sha256".
    pub hash: String,
    /// The worktree id of the checkout that was seen.
    pub wt: String,
    /// The workspace that saw it (export and `sync.changed` use it).
    pub ws: String,
    /// The cached root commit R of the rootTag (RV20); `None` keeps the stored one.
    pub root: Option<String>,
    #[serde(rename = "lastSeen")]
    pub last_seen: u64,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct ReposFile {
    v: u32,
    repos: BTreeMap<String, RepoEntry>,
    /// repoKey → the workspaces that showed it (newest first).
    wss: BTreeMap<String, Vec<String>>,
    /// worktree id → repoKey.
    wts: BTreeMap<String, String>,
}

/// A dismissal: the whole stream up to `dseq` (its revision), and/or files at a given T.
#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct Dismissed {
    at: u64,
    dseq: Option<u64>,
    files: BTreeMap<String, Option<String>>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct InboxFile {
    v: u32,
    streams: BTreeMap<String, StreamState>,
    #[serde(rename = "pendingSets")]
    pending_sets: BTreeMap<String, PendingSet>,
    dismissed: BTreeMap<String, Dismissed>,
    /// Per stream id: the record-level `got` of its records (path → oid; 2.4, C5.1c).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    got: BTreeMap<String, BTreeMap<String, String>>,
}

/// What this worktree uploaded for one path (`uploads.json`). `seen_by` is filled by
/// [`uploads_for`]: the names of the devices that fetched it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub(crate) struct UploadMark {
    /// The uploaded oid; `None` for a delete.
    pub oid: Option<String>,
    pub op: String,
    pub at: u64,
    pub dseq: u64,
    pub seq: u64,
    #[serde(rename = "seenBy")]
    pub seen_by: Vec<String>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
struct UploadsFile {
    v: u32,
    wt: BTreeMap<String, BTreeMap<String, UploadMark>>,
    /// Per worktree: what its link remembers across restarts (2.4, C5.5).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    maps: BTreeMap<String, LinkMaps>,
}

/// What a link remembers across restarts (`uploads.json` `maps`, per worktree; 2.4, C5.5): the
/// echo of its Gets, what it received (`got`, and when), the oids it uploaded per path
/// (`mine`), what its last set listed and sent, the HEADs of the last Get and bundle.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct LinkMaps {
    pub echo: BTreeMap<String, Option<String>>,
    pub got: BTreeMap<String, Option<String>>,
    pub got_at: BTreeMap<String, u64>,
    pub mine: BTreeMap<String, Vec<Option<String>>>,
    pub uploaded: BTreeMap<String, Option<String>>,
    pub listed: BTreeMap<String, crate::syncup::Listed>,
    pub echo_head: Option<String>,
    pub sent: Option<String>,
    pub bundled: Option<String>,
}

#[derive(Default)]
struct Store {
    loaded: bool,
    /// The epoch a reset replaced (a pushed reset, a rotation) while the engine may still report
    /// it: that report is not a new reset (not persisted).
    replaced_epoch: Option<String>,
    state: StateFile,
    repos: ReposFile,
    inbox: InboxFile,
    uploads: UploadsFile,
}

pub(crate) fn sync_dir(core: &Core) -> PathBuf {
    core.data_dir.join("sync")
}

/// Loads the store now (it empties `tmp/` on load, so a live export loads it before writing
/// there).
pub(crate) fn ensure_loaded(core: &Core) {
    drop(store(core));
}

/// The store, loaded on first use.
fn store(core: &Core) -> MutexGuard<'_, Store> {
    let mut s = lock(&core.sync.store);
    if !s.loaded {
        load_all(core, &mut s);
    }
    s
}

/// One file as JSON: `(value, corrupt)`. A corrupt file is set aside (`.bad-<ms>`).
fn read_doc(core: &Core, path: &Path) -> (Option<Value>, bool) {
    match load_json(path) {
        Ok(v) => (v, false),
        Err(line) => {
            core.log(&format!("sync: {line}"));
            (None, true)
        }
    }
}

/// Logs and sets aside a file whose JSON has the wrong shape.
fn shape_error(core: &Core, path: &Path) {
    core.log(&format!("sync: {}", quarantine(path)));
}

/// Loads the four files; the coupled resets of §3.8 (RV33) apply to a quarantined one.
fn load_all(core: &Core, s: &mut Store) {
    s.loaded = true;
    let dir = sync_dir(core);
    let _ = std::fs::remove_dir_all(dir.join("tmp"));
    let path = dir.join(STATE_FILE);
    let (doc, mut state_bad) = read_doc(core, &path);
    if let Some(v) = doc {
        match serde_json::from_value::<StateFile>(v) {
            Ok(state) => s.state = state,
            Err(_) => {
                shape_error(core, &path);
                state_bad = true;
            }
        }
    }
    let path = dir.join(INBOX_FILE);
    let (doc, mut inbox_bad) = read_doc(core, &path);
    if let Some(v) = doc {
        match serde_json::from_value::<InboxFile>(v) {
            Ok(inbox) => s.inbox = inbox,
            Err(_) => {
                shape_error(core, &path);
                inbox_bad = true;
            }
        }
    }
    let path = dir.join(REPOS_FILE);
    if let (Some(v), _) = read_doc(core, &path) {
        match serde_json::from_value::<ReposFile>(v) {
            Ok(repos) => s.repos = repos,
            Err(_) => shape_error(core, &path),
        }
    }
    // The cached root commits (RV20) spare a full history walk after a restart.
    let mut roots = Vec::new();
    for (repo_key, e) in &s.repos.repos {
        if let Some(root) = e.root.as_ref().filter(|r| crate::syncgit::valid_oid(r)) {
            roots.push((repo_key.clone(), root.clone()));
        }
    }
    crate::syncgit::seed_roots(roots);
    let path = dir.join(UPLOADS_FILE);
    if let (Some(v), _) = read_doc(core, &path) {
        match serde_json::from_value::<UploadsFile>(v) {
            Ok(uploads) => s.uploads = uploads,
            Err(_) => shape_error(core, &path),
        }
    }
    if inbox_bad {
        forget_received(&mut s.state);
        let _ = save_state(core, s);
    }
    if state_bad {
        drop_server_streams(&mut s.inbox);
        let _ = save_inbox(core, s);
    }
}

/// Everything is fetched again from the relay and rebuilt.
fn forget_received(state: &mut StateFile) {
    state.cursors.clear();
    state.max_dseq.clear();
    state.seen.clear();
    state.repo_tags.clear();
}

fn drop_server_streams(inbox: &mut InboxFile) {
    inbox.streams.retain(|_, st| st.source != "server");
    inbox.pending_sets.retain(|_, p| p.source != "server");
}

/// Writes one of the files (atomically); a failure is logged and returned.
fn write_doc(core: &Core, name: &str, value: serde_json::Result<Value>) -> Result<(), SvcError> {
    let path = sync_dir(core).join(name);
    let bytes = match value.and_then(|v| serde_json::to_vec(&v)) {
        Ok(bytes) => bytes,
        Err(e) => {
            return Err(SvcError::new(
                "E_IO",
                format!("could not encode {name}: {e}"),
            ))
        }
    };
    match atomic_write(&path, &bytes) {
        Ok(()) => Ok(()),
        Err(e) => {
            let err = SvcError::io("write", &crate::util::display(&path), &e);
            core.log(&format!("sync: {}", err.message));
            Err(err)
        }
    }
}

fn save_state(core: &Core, s: &Store) -> Result<(), SvcError> {
    let mut state = s.state.clone();
    state.v = 1;
    write_doc(core, STATE_FILE, serde_json::to_value(state))
}

fn save_inbox(core: &Core, s: &Store) -> Result<(), SvcError> {
    let mut inbox = s.inbox.clone();
    inbox.v = 1;
    write_doc(core, INBOX_FILE, serde_json::to_value(inbox))
}

fn save_repos(core: &Core, s: &Store) -> Result<(), SvcError> {
    let mut repos = s.repos.clone();
    repos.v = 1;
    write_doc(core, REPOS_FILE, serde_json::to_value(repos))
}

fn save_uploads(core: &Core, s: &Store) -> Result<(), SvcError> {
    let mut uploads = s.uploads.clone();
    uploads.v = 1;
    write_doc(core, UPLOADS_FILE, serde_json::to_value(uploads))
}

// ---- the sync key -----------------------------------------------------------------------------

fn no_key(state: &str) -> SvcError {
    let message = match state {
        "locked" => LOCKED,
        "error" => KEY_DAMAGED,
        _ => NO_KEY,
    };
    SvcError::new("E_SYNC_NOKEY", message).with_data(json!({"state": state}))
}

/// The host's key provider (stored, not called).
pub(crate) fn set_provider(core: &Core, f: SyncKeyFn) {
    let mut slot = lock(&core.sync.key);
    slot.provider = Some(f);
    slot.failed = None;
}

/// K, loading it through the provider on first use (single flight, no lock held while the
/// provider runs). `E_SYNC_NOKEY` with `data.state` ("none", "locked", "error").
pub(crate) fn key(core: &Core) -> Result<Arc<SyncKey>, SvcError> {
    let deadline = Instant::now() + KEY_WAIT;
    let mut slot = lock(&core.sync.key);
    loop {
        if let Some(k) = &slot.key {
            return Ok(Arc::clone(k));
        }
        if let Some((at, state)) = slot.failed {
            if at.elapsed() < KEY_RETRY {
                return Err(no_key(state));
            }
        }
        if !slot.loading {
            break;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(no_key("locked"));
        }
        let waited = core.sync.key_ready.wait_timeout(slot, left);
        slot = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    let Some(provider) = slot.provider.clone() else {
        return Err(no_key("none"));
    };
    slot.loading = true;
    let generation = slot.generation;
    drop(slot);
    let loaded = match provider() {
        Ok(Some(stored)) => key_from_stored(&stored).map_err(|_| "error"),
        Ok(None) => Err("none"),
        Err(_) => Err("locked"),
    };
    let mut slot = lock(&core.sync.key);
    slot.loading = false;
    let result = match loaded {
        // The key was set or forgotten while the provider ran: that is the newer answer.
        _ if slot.generation != generation => match &slot.key {
            Some(k) => Ok(Arc::clone(k)),
            None => Err(no_key("none")),
        },
        Ok(k) => {
            let k = Arc::new(k);
            if slot.key.is_none() {
                slot.key = Some(Arc::clone(&k));
                slot.failed = None;
                core.sync.announce.store(true, Ordering::SeqCst);
                core.sync.cold_fetch.store(true, Ordering::SeqCst);
            }
            Ok(slot.key.clone().unwrap_or(k))
        }
        Err(state) => {
            if state != "none" {
                slot.failed = Some((Instant::now(), state));
            }
            Err(no_key(state))
        }
    };
    drop(slot);
    core.sync.key_ready.notify_all();
    result
}

/// K when it is already loaded (fetches never load it: no keychain prompt in the background).
pub(crate) fn loaded_key(core: &Core) -> Option<Arc<SyncKey>> {
    lock(&core.sync.key).key.clone()
}

/// `SyncStatus.key`: `{state, kid?}`.
pub(crate) fn key_state(core: &Core) -> Value {
    match key(core) {
        Ok(k) => json!({"state": "set", "kid": k.kid_hex()}),
        Err(e) => {
            let state = e.data.as_ref().map_or("none", |d| str_of(d, "state"));
            json!({"state": state})
        }
    }
}

/// `Services::set_sync_key`: a new K (or none). A changed kid clears what was received (it can
/// no longer be read); then fetch, and every open window hears `sync.changed {reason:"key"}`.
pub(crate) fn set_key(core: &Arc<Core>, stored: Option<&str>) -> Result<Option<String>, String> {
    let next = match stored {
        Some(text) => Some(Arc::new(key_from_stored(text)?)),
        None => None,
    };
    let kid = next.as_ref().map(|k| k.kid_hex());
    let before = {
        let mut slot = lock(&core.sync.key);
        let before = slot.key.as_ref().map(|k| k.kid_hex());
        slot.key = next;
        slot.failed = None;
        slot.generation += 1;
        before
    };
    core.sync.key_ready.notify_all();
    if before != kid {
        clear_received(core, false);
    }
    if kid.is_some() {
        core.sync.announce.store(true, Ordering::SeqCst);
        request_fetch(core, "key");
    }
    emit_rooms(core, "key");
    Ok(kid)
}

/// `Services::rotate_sync_key` (§11.3): resets the relay's sync data with the current epoch,
/// swaps K, clears what was received and uploaded, tags this device with the new kid.
pub(crate) fn rotate_key(core: &Arc<Core>, stored: &str) -> Result<String, String> {
    let next = Arc::new(key_from_stored(stored)?);
    key(core).map_err(|e| e.message)?;
    let net = syncnet::net_state(core);
    if net.state != "ok" {
        return Err("your server must be reachable to rotate the key".to_string());
    }
    // The website's edits that wait on the relay are applied first (copies for anything that is
    // not clean): the reset drops them (PROTOCOL.md §10.15.2).
    crate::syncweb::before_reset(core);
    let mut epoch = net.epoch;
    if epoch.is_empty() {
        let usage = syncnet::usage(core).map_err(|e| e.message)?;
        epoch = str_of(&usage, "epoch").to_string();
    }
    let new_epoch = syncnet::reset(core, &epoch).map_err(|e| e.message)?;
    let kid = next.kid_hex();
    {
        let mut slot = lock(&core.sync.key);
        slot.key = Some(next);
        slot.failed = None;
        slot.generation += 1;
    }
    core.sync.key_ready.notify_all();
    clear_received(core, true);
    {
        let mut s = store(core);
        let old = std::mem::replace(&mut s.state.epoch, new_epoch);
        s.replaced_epoch = Some(old);
        let _ = save_state(core, &s);
    }
    if let Err(e) = syncnet::devices_self(core, &kid) {
        let why = e.message;
        core.log(&format!(
            "sync: could not tag this device with the new key: {why}"
        ));
        core.sync.announce.store(true, Ordering::SeqCst);
    }
    core.log("sync: the sync key was rotated");
    emit_rooms(core, "key");
    Ok(kid)
}

/// Received streams, cursors and the processed set go (and the uploads with `uploads`).
fn clear_received(core: &Core, uploads: bool) {
    let mut s = store(core);
    s.inbox = InboxFile::default();
    forget_received(&mut s.state);
    s.state.other_key.clear();
    s.state.relay_seen.clear();
    s.state.warning = None;
    let _ = save_state(core, &s);
    let _ = save_inbox(core, &s);
    if uploads {
        s.uploads = UploadsFile::default();
        let _ = save_uploads(core, &s);
    }
}

// ---- dseq, locks, repositories ------------------------------------------------------------------

/// Reserves `n` dseqs and persists the counter before returning the first one:
/// `max(state.dseq + 1, now_ms)` (RV1). Call only under [`post_lock`].
pub(crate) fn next_dseqs(core: &Core, n: u64) -> Result<u64, SvcError> {
    let mut s = store(core);
    let first = s.state.dseq.saturating_add(1).max(now_ms());
    s.state.dseq = first.saturating_add(n.max(1) - 1);
    save_state(core, &s)?;
    Ok(first)
}

/// The process-wide post lock (§5.8 step 4): held across reserve + seal + `POST /log`.
pub(crate) fn post_lock(core: &Core) -> MutexGuard<'_, ()> {
    lock(&core.sync.post)
}

/// After `409 E_STALE {lastDseq}`: the next dseq is above the relay's.
pub(crate) fn set_dseq_floor(core: &Core, last: u64) -> Result<(), SvcError> {
    let mut s = store(core);
    s.state.dseq = s.state.dseq.max(last);
    save_state(core, &s)
}

fn valid_key16(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(is_lower_hex)
}

// handoff: S2 begin
/// Remembers a repository (`repos.json`, ≤ 128 by last use). The file is written when something
/// changed, or at most every 10 minutes for `lastSeen`. The entry names the main checkout: a
/// linked worktree replaces its folder, worktree, workspace and branch only when the stored
/// folder is gone (2.4, C6.2: no flipping between the checkouts of one repository).
pub(crate) fn note_repo(core: &Core, repo_key: &str, mut entry: RepoEntry) {
    if !valid_key16(repo_key) {
        return;
    }
    let now = now_ms();
    let mut s = store(core);
    let prev = s.repos.repos.get(repo_key).cloned();
    if entry.root.is_none() {
        entry.root = prev.as_ref().and_then(|p| p.root.clone());
    }
    // The workspace and worktree that showed it are still listed (`wss`, `wts`).
    let (shown_ws, shown_wt) = (entry.ws.clone(), entry.wt.clone());
    if let Some(p) = prev.as_ref().filter(|p| keeps_main(p, &entry)) {
        entry.top.clone_from(&p.top);
        entry.wt.clone_from(&p.wt);
        entry.ws.clone_from(&p.ws);
        entry.branch.clone_from(&p.branch);
    }
    entry.last_seen = now;
    let unchanged = prev.as_ref().is_some_and(|p| {
        let old = RepoEntry {
            last_seen: 0,
            ..p.clone()
        };
        let new = RepoEntry {
            last_seen: 0,
            ..entry.clone()
        };
        old == new
    });
    let recent = prev
        .as_ref()
        .is_some_and(|p| now.saturating_sub(p.last_seen) < 600_000);
    let same = recent && unchanged;
    let (ws, wt) = (shown_ws, shown_wt);
    s.repos.repos.insert(repo_key.to_string(), entry);
    let list = s.repos.wss.entry(repo_key.to_string()).or_default();
    let known_ws = list.first() == Some(&ws);
    if !ws.is_empty() && !known_ws {
        list.retain(|x| x != &ws);
        list.insert(0, ws);
        list.truncate(WSS_MAX);
    }
    let known_wt = s.repos.wts.get(&wt).map(String::as_str) == Some(repo_key);
    if !wt.is_empty() && !known_wt {
        s.repos.wts.insert(wt, repo_key.to_string());
    }
    prune_repos(&mut s.repos);
    if same && known_ws && known_wt {
        return;
    }
    let _ = save_repos(core, &s);
    drop(s);
    // The mirror's catalogue changes with the entry, not with its lastSeen (saved every 10
    // minutes): no catalogue rebuild for every repository in use.
    if !unchanged {
        crate::syncmirror::catalog_dirty(core);
    }
}

/// The stored entry stays: `new` is a linked worktree, and the stored folder is another one
/// that is still there.
fn keeps_main(stored: &RepoEntry, new: &RepoEntry) -> bool {
    let (old_top, new_top) = (Path::new(&stored.top), Path::new(&new.top));
    if stored.top.is_empty() || crate::util::same_path(old_top, new_top) || !old_top.is_dir() {
        return false;
    }
    !crate::syncwt::is_main_checkout(new_top, Path::new(&new.common))
}
// handoff: S2 end

/// Every known repository, the most recently seen first (the mirror's catalogue).
pub(crate) fn known_repos(core: &Core) -> Vec<RepoEntry> {
    let s = store(core);
    let mut list: Vec<RepoEntry> = s.repos.repos.values().cloned().collect();
    list.sort_by_key(|e| std::cmp::Reverse(e.last_seen));
    list
}

/// At most 128 repositories, the least recently seen go first.
fn prune_repos(repos: &mut ReposFile) {
    while repos.repos.len() > REPOS_MAX {
        let oldest = repos.repos.iter().min_by_key(|(_, e)| e.last_seen);
        let Some(key) = oldest.map(|(k, _)| k.clone()) else {
            return;
        };
        repos.repos.remove(&key);
        repos.wss.remove(&key);
        repos.wts.retain(|_, k| k != &key);
    }
}

/// The known repositories whose tags intersect `tags` (the live export, §7.4).
pub(crate) fn repos_matching(core: &Core, tags: &[String]) -> Vec<RepoEntry> {
    let s = store(core);
    let hit = |e: &&RepoEntry| e.tags.iter().any(|t| tags.contains(t));
    s.repos.repos.values().filter(hit).cloned().collect()
}

// ---- received streams, uploads, dismissals ----------------------------------------------------

/// The revision a whole-stream dismissal compares: dseq, or the import time for live streams.
fn rev(st: &StreamState) -> u64 {
    if st.source == "live" {
        return st.received;
    }
    st.dseq
}

/// Only the rootTag matched while both sides have a different remoteTag (RV22).
fn other_remote(stream_tags: &[String], local: &[String]) -> bool {
    match (stream_tags, local) {
        ([root_a, remote_a], [root_b, remote_b]) => root_a == root_b && remote_a != remote_b,
        _ => false,
    }
}

/// The streams for a repository with these tags and hash, newest first: dismissed streams and
/// files are left out; `other_remote` is set.
pub(crate) fn streams_for(core: &Core, tags: &[String], hash: &str) -> Vec<StreamState> {
    let s = store(core);
    let mut out = Vec::new();
    for st in s.inbox.streams.values() {
        if st.hash != hash || !st.tags.iter().any(|t| tags.contains(t)) {
            continue;
        }
        let mut st = st.clone();
        if let Some(d) = s.inbox.dismissed.get(&st.id) {
            if d.dseq.is_some_and(|r| rev(&st) <= r) {
                continue;
            }
            st.files.retain(|path, f| d.files.get(path) != Some(&f.oid));
        }
        st.other_remote = other_remote(&st.tags, tags);
        out.push(st);
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.at));
    out
}

/// Live streams from an import replace the ones with the same id.
pub(crate) fn put_streams(core: &Core, streams: BTreeMap<String, StreamState>) {
    let mut s = store(core);
    for (id, st) in streams {
        s.inbox.streams.insert(id, st);
    }
    let _ = save_inbox(core, &s);
}

/// The persisted maps of worktree `wt`'s link (empty when there are none).
pub(crate) fn link_maps(core: &Core, wt: &str) -> LinkMaps {
    let s = store(core);
    s.uploads.maps.get(wt).cloned().unwrap_or_default()
}

/// Saves the maps of these worktrees' links (one write). Past 512 worktrees, the ones this
/// computer no longer knows go.
pub(crate) fn save_link_maps(core: &Core, list: Vec<(String, LinkMaps)>) {
    if list.is_empty() {
        return;
    }
    let mut s = store(core);
    let st = &mut *s;
    for (wt, maps) in list {
        st.uploads.maps.insert(wt, maps);
    }
    if st.uploads.maps.len() > LINK_MAPS_MAX {
        let known = &st.repos.wts;
        st.uploads.maps.retain(|wt, _| known.contains_key(wt));
    }
    let _ = save_uploads(core, st);
}

/// The record-level `got` of stream `id` (path → oid; C5.1c).
pub(crate) fn stream_got(core: &Core, id: &str) -> BTreeMap<String, String> {
    let s = store(core);
    s.inbox.got.get(id).cloned().unwrap_or_default()
}

/// Keeps a record's `got` for its stream (the newer entries win; at most 2000 per stream), and
/// drops those of streams that are gone.
fn keep_got(inbox: &mut InboxFile, id: &str, got: BTreeMap<String, String>) {
    let streams = &inbox.streams;
    inbox.got.retain(|k, _| streams.contains_key(k));
    if got.is_empty() || !streams.contains_key(id) {
        return;
    }
    let mine = inbox.got.entry(id.to_string()).or_default();
    if mine.len() + got.len() > STREAM_GOT_MAX {
        mine.clear();
    }
    mine.extend(got.into_iter().take(STREAM_GOT_MAX));
}

/// The newest stream of computer `machine` (only worktree `wt` when given) for a repository
/// with these tags (and this hash when known), whole-stream dismissals applied: (id, at)
/// (C11.7).
pub(crate) fn newest_stream(
    core: &Core,
    tags: &[String],
    hash: &str,
    machine: &str,
    wt: Option<&str>,
) -> Option<(String, u64)> {
    let s = store(core);
    let mut best: Option<(String, u64)> = None;
    for st in s.inbox.streams.values() {
        let ours = st.machine == machine && wt.is_none_or(|w| st.wt == w);
        let tagged = st.tags.iter().any(|t| tags.contains(t));
        let repo = tagged && (hash.is_empty() || st.hash == hash);
        if !ours || !repo {
            continue;
        }
        let dismissed = s.inbox.dismissed.get(&st.id);
        if dismissed.is_some_and(|d| d.dseq.is_some_and(|r| rev(st) <= r)) {
            continue;
        }
        if best.as_ref().is_none_or(|(_, at)| st.at > *at) {
            best = Some((st.id.clone(), st.at));
        }
    }
    best
}

/// What worktree `wt` uploaded, with `seen_by` filled in.
pub(crate) fn uploads_for(core: &Core, wt: &str) -> BTreeMap<String, UploadMark> {
    let s = store(core);
    let Some(marks) = s.uploads.wt.get(wt) else {
        return BTreeMap::new();
    };
    let seen = s.repos.wts.get(wt).and_then(|k| s.state.relay_seen.get(k));
    let own = &s.state.dev;
    let mut out = marks.clone();
    for mark in out.values_mut() {
        mark.seen_by.clear();
        let Some(seen) = seen else {
            continue;
        };
        for (dev, seq) in seen {
            if dev == own || mark.seq == 0 || *seq < mark.seq {
                continue;
            }
            let name = s.state.names.get(dev).unwrap_or(dev);
            mark.seen_by.push(name.clone());
        }
    }
    out
}

/// Records an upload of worktree `wt`. `files` = (path, oid or `None` for a delete, op).
/// `kind`: "put" upserts, "retract" removes, "set" replaces every path (the whole repository),
/// and "set:<scope>" replaces only the paths under `scope` (RV17).
pub(crate) fn record_upload(
    core: &Core,
    wt: &str,
    kind: &str,
    files: &[(String, Option<String>, String)],
    dseq: u64,
    seq: u64,
) {
    let at = now_ms();
    let mut s = store(core);
    let marks = s.uploads.wt.entry(wt.to_string()).or_default();
    let scope = match kind {
        "set" => Some(""),
        other => other.strip_prefix("set:"),
    };
    if let Some(scope) = scope {
        marks.retain(|path, _| !under_scope(path, scope));
    }
    for (path, oid, op) in files {
        if kind == "retract" {
            marks.remove(path);
            continue;
        }
        let mark = UploadMark {
            oid: oid.clone(),
            op: op.clone(),
            at,
            dseq,
            seq,
            seen_by: Vec::new(),
        };
        marks.insert(path.clone(), mark);
    }
    let _ = save_uploads(core, &s);
}

/// `sync.dismiss`: the whole stream at its newest revision, or files at their T.
pub(crate) fn dismiss(
    core: &Core,
    stream: &str,
    paths: Option<&[(String, Option<String>)]>,
) -> Result<(), SvcError> {
    let mut s = store(core);
    let Some(st) = s.inbox.streams.get(stream) else {
        let message = format!("unknown upload {stream}: refresh");
        return Err(SvcError::new("E_BADPARAM", message));
    };
    let r = rev(st);
    let d = s.inbox.dismissed.entry(stream.to_string()).or_default();
    d.at = now_ms();
    match paths {
        None => d.dseq = Some(r),
        Some(list) => {
            for (path, oid) in list {
                d.files.insert(path.clone(), oid.clone());
            }
        }
    }
    save_inbox(core, &s)
}

/// Undo of a Get: the files it kept as "mine" in `stream` show their chips again (§6.8 step 4).
pub(crate) fn undismiss(core: &Core, stream: &str, paths: &[String]) {
    let mut s = store(core);
    let changed = match s.inbox.dismissed.get_mut(stream) {
        Some(d) => {
            let before = d.files.len();
            d.files.retain(|path, _| !paths.contains(path));
            d.files.len() != before
        }
        None => false,
    };
    if changed {
        let _ = save_inbox(core, &s);
    }
}

// ---- objects ------------------------------------------------------------------------------------

fn valid_obj_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(is_lower_hex)
}

fn cache_path(core: &Core, id: &str) -> PathBuf {
    let shard = id.get(..2).unwrap_or("00");
    sync_dir(core).join("cache").join(shard).join(id)
}

/// A ciphertext object: from the cache, else from the relay (then cached). `None` = the relay
/// no longer has it (404).
pub(crate) fn object(core: &Core, id: &str) -> Result<Option<Vec<u8>>, SvcError> {
    if !valid_obj_id(id) {
        return Err(SvcError::bad_param("id"));
    }
    let path = cache_path(core, id);
    if let Ok(bytes) = std::fs::read(&path) {
        let opened = std::fs::File::options().write(true).open(&path);
        let _ = opened.and_then(|f| f.set_modified(SystemTime::now()));
        return Ok(Some(bytes));
    }
    let Some(bytes) = syncnet::get_obj(core, id)? else {
        return Ok(None);
    };
    if let Err(e) = atomic_write(&path, &bytes) {
        core.log(&format!("sync: could not cache an object: {e}"));
    }
    Ok(Some(bytes))
}

/// Stores a received ciphertext object (the live path).
pub(crate) fn cache_object(core: &Core, id: &str, bytes: &[u8]) -> Result<(), SvcError> {
    if !valid_obj_id(id) {
        return Err(SvcError::bad_param("id"));
    }
    let path = cache_path(core, id);
    match atomic_write(&path, bytes) {
        Ok(()) => Ok(()),
        Err(e) => Err(SvcError::io("write", &crate::util::display(&path), &e)),
    }
}

/// The object is in the cache.
pub(crate) fn has_object(core: &Core, id: &str) -> bool {
    valid_obj_id(id) && cache_path(core, id).is_file()
}

/// Drops cached objects older than 30 days, then the least recently used above `cap` bytes.
fn trim_cache(core: &Core, cap: u64) {
    let root = sync_dir(core).join("cache");
    let Ok(shards) = std::fs::read_dir(&root) else {
        return;
    };
    let now = SystemTime::now();
    let mut files: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    for shard in shards.flatten() {
        let Ok(entries) = std::fs::read_dir(shard.path()) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let modified = meta.modified().unwrap_or(now);
            let age = now.duration_since(modified).unwrap_or_default();
            if age > Duration::from_millis(KEEP_MS) {
                let _ = std::fs::remove_file(entry.path());
                continue;
            }
            files.push((modified, meta.len(), entry.path()));
        }
    }
    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= cap {
        return;
    }
    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in files {
        if total <= cap {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

// ---- merge marks ----------------------------------------------------------------------------

fn merge_key(l: &str, b: &str, t: &str) -> String {
    format!("{l}\n{b}\n{t}")
}

/// Remembers the conflicts of a merge of (L, B, T) (§6.1 background check).
pub(crate) fn mark_merge(core: &Core, l: &str, b: &str, t: &str, conflicts: u32) {
    let mut marks = lock(&core.sync.merges);
    if marks.len() >= MERGE_MARKS_MAX {
        marks.clear();
    }
    marks.insert(merge_key(l, b, t), conflicts);
}

/// The remembered conflicts of a merge of (L, B, T).
pub(crate) fn merge_mark(core: &Core, l: &str, b: &str, t: &str) -> Option<u32> {
    lock(&core.sync.merges).get(&merge_key(l, b, t)).copied()
}

// ---- server state -----------------------------------------------------------------------------

/// `GET /usage` answered.
pub(crate) fn note_usage(core: &Core, answer: &Value) {
    let mut u = lock(&core.sync.usage);
    u.at = Some(Instant::now());
    u.value = Some(answer.clone());
}

/// The relay answered 507.
pub(crate) fn note_full(core: &Core) {
    lock(&core.sync.usage).full_at = Some(Instant::now());
}

/// `SyncStatus.server` (§4.3, §7.2).
pub(crate) fn server_value(core: &Core) -> Value {
    let net = syncnet::net_state(core);
    let (warning, other) = {
        let s = store(core);
        let fresh = now_ms().saturating_sub(s.state.warning_at) < DAY_MS;
        let warning = s.state.warning.clone().filter(|_| fresh);
        let other: Vec<Value> = s
            .state
            .other_key
            .iter()
            .map(|(dev, count)| {
                let name = s.state.names.get(dev).unwrap_or(dev);
                json!({"name": name, "count": count})
            })
            .collect();
        (warning, other)
    };
    let (usage, full_at) = {
        let u = lock(&core.sync.usage);
        (u.value.clone(), u.full_at)
    };
    let usage = usage.unwrap_or_else(|| json!({}));
    let get = |k: &str| usage.get(k).and_then(Value::as_u64);
    let said_full = usage.get("full").and_then(Value::as_bool);
    let (used, quota) = (get("used"), get("quota"));
    let over = matches!((used, quota), (Some(u), Some(q)) if q > 0 && u >= q);
    let recent_507 = full_at.is_some_and(|t| t.elapsed() < FULL_FOR);
    let full = recent_507 || over || said_full == Some(true);
    let mut state = net.state.as_str();
    if full && (state == "ok" || state == "unreachable") {
        state = "full";
    }
    let mut v = json!({"state": state, "push": net.push});
    if let Value::Object(map) = &mut v {
        for name in ["used", "quota", "ttlDays"] {
            if let Some(n) = get(name) {
                map.insert(name.to_string(), Value::from(n));
            }
        }
        if let Some(w) = warning {
            map.insert("warning".to_string(), Value::from(w));
        }
        if !other.is_empty() {
            map.insert("otherKey".to_string(), Value::from(other));
        }
    }
    v
}

/// Reads `/usage` when the cached answer is older than 60 s (errors are ignored).
fn refresh_usage(core: &Core) {
    let stale = {
        let mut u = lock(&core.sync.usage);
        let stale = u.at.is_none_or(|t| t.elapsed() >= USAGE_TTL);
        if stale {
            u.at = Some(Instant::now());
        }
        stale
    };
    if stale {
        let _ = syncnet::usage(core);
    }
}

/// The engine's report changed (see `syncnet::on_state`; the newest state is read again, so
/// two reports handled out of order still end right).
pub(crate) fn on_net_change(core: &Arc<Core>, dev_changed: bool, changed: bool) {
    let next = syncnet::net_state(core);
    if note_away(core, next.state == "ok", Instant::now()) {
        // Before the fetch: the links' uploads wait for the Get after it.
        crate::syncauto::after_away(core);
        request_fetch(core, "wake");
    }
    if dev_changed && !next.dev.is_empty() {
        {
            let mut s = store(core);
            if s.state.dev != next.dev {
                s.state.dev = next.dev.clone();
                let _ = save_state(core, &s);
            }
        }
        if loaded_key(core).is_some() {
            core.sync.announce.store(true, Ordering::SeqCst);
        }
    }
    if changed {
        emit_rooms(core, "server");
        if next.state == "ok" {
            request_fetch(core, "server");
        }
    }
}

/// Notes since when the relay is unreachable. True when it is back after more than 30 s.
fn note_away(core: &Core, ok: bool, now: Instant) -> bool {
    let mut away = lock(&core.sync.away);
    if !ok {
        if away.is_none() {
            *away = Some(now);
        }
        return false;
    }
    let Some(since) = away.take() else {
        return false;
    };
    now.saturating_duration_since(since) > AWAY_GET_FIRST
}

/// `{"op":"sync.push",…}` from the engine: the relay's `{t:"sync"}` (tags of new records),
/// its hello, or a reset. Runs on the link's reader: the work is left to the fetch thread.
pub(crate) fn on_push(core: &Arc<Core>, msg: &Value) {
    if msg.get("reset").and_then(Value::as_bool) == Some(true) {
        let mut epoch = str_of(msg, "epoch").to_string();
        if epoch.len() != 16 || !epoch.bytes().all(is_lower_hex) {
            epoch.clear();
        }
        lock(&core.sync.fetch).reset = Some(epoch);
        queue_fetch(core, None, "reset");
        return;
    }
    let valid = |t: &&str| t.len() == 32 && t.bytes().all(is_lower_hex);
    let list = msg.get("tags").and_then(Value::as_array);
    let tags: Option<Vec<String>> = list.map(|list| {
        let names = list.iter().filter_map(Value::as_str).filter(valid);
        names.take(64).map(str::to_string).collect()
    });
    let hello = msg.get("hello").and_then(Value::as_bool) == Some(true);
    let only = match tags {
        Some(tags) if !hello && !tags.is_empty() => Some(tags),
        _ => None,
    };
    queue_fetch(core, only, "push");
}

// ---- events ---------------------------------------------------------------------------------

/// `sync.changed {ws, reason}`, coalesced per workspace for 500 ms (the newest reason wins).
pub(crate) fn emit_changed(core: &Arc<Core>, ws: &str, reason: &str) {
    {
        let mut emits = lock(&core.sync.emits);
        let pending = emits.contains_key(ws);
        emits.insert(ws.to_string(), reason.to_string());
        if pending {
            return;
        }
    }
    let weak = Arc::downgrade(core);
    let target = ws.to_string();
    let spawned = std::thread::Builder::new()
        .name("tp-sync-emit".to_string())
        .spawn(move || {
            std::thread::sleep(EMIT_DELAY);
            if let Some(core) = weak.upgrade() {
                flush_emit(&core, &target);
            }
        });
    if spawned.is_err() {
        flush_emit(core, ws);
    }
}

fn flush_emit(core: &Core, ws: &str) {
    let reason = lock(&core.sync.emits).remove(ws);
    if let Some(reason) = reason {
        core.emit_ws(ws, "sync.changed", json!({"reason": reason}));
    }
}

/// `sync.changed` to every workspace with a non-empty room.
fn emit_rooms(core: &Arc<Core>, reason: &str) {
    for w in core.loaded() {
        if core.room_size(&w.ws) > 0 {
            emit_changed(core, &w.ws, reason);
        }
    }
}

// ---- fetch ----------------------------------------------------------------------------------

/// Asks the fetch thread to run (never blocks).
pub(crate) fn request_fetch(core: &Arc<Core>, reason: &str) {
    queue_fetch(core, None, reason);
}

/// A fetch is queued or running (C11.7: not caught up yet).
pub(crate) fn fetch_pending(core: &Core) -> bool {
    let f = lock(&core.sync.fetch);
    f.running || f.finished < f.queued
}

/// The fetches queued so far: a fetch queued later ends past this mark (C5.5).
pub(crate) fn fetch_mark(core: &Core) -> u64 {
    lock(&core.sync.fetch).queued
}

/// The newest ticket of a finished fetch.
pub(crate) fn fetches_done(core: &Core) -> u64 {
    lock(&core.sync.fetch).finished
}

/// `sync.status {refresh:true}` (§4.4): when the last fetch started more than 15 s ago, fetches
/// first and waits for it (at most 15 s; its errors end up in the server state, never here).
pub(crate) fn refresh(core: &Arc<Core>) {
    let started = lock(&core.sync.fetch).started;
    if started.is_some_and(|t| t.elapsed() < STATUS_FETCH_GAP) {
        return;
    }
    let ticket = queue_fetch(core, None, "status");
    let deadline = Instant::now() + REFRESH_WAIT;
    let mut f = lock(&core.sync.fetch);
    while f.running && f.finished < ticket {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        let waited = core.sync.fetched.wait_timeout(f, left);
        f = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// Queues a fetch of every repository (`None`) or of those with these tags. Returns its ticket:
/// it is done once `FetchFlags::finished` reaches it.
fn queue_fetch(core: &Arc<Core>, tags: Option<Vec<String>>, reason: &str) -> u64 {
    let ticket = {
        let mut f = lock(&core.sync.fetch);
        match tags {
            None => f.all = true,
            Some(tags) => f.tags.extend(tags),
        }
        f.reason = reason.to_string();
        f.queued += 1;
        let ticket = f.queued;
        if f.running {
            f.again = true;
            return ticket;
        }
        f.running = true;
        ticket
    };
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-sync-fetch".to_string())
        .spawn(move || fetch_loop(&weak));
    if let Err(e) = spawned {
        {
            let mut f = lock(&core.sync.fetch);
            f.running = false;
            f.finished = f.queued;
        }
        core.sync.fetched.notify_all();
        core.log(&format!("sync: could not start a fetch: {e}"));
    }
    ticket
}

fn fetch_loop(weak: &Weak<Core>) {
    loop {
        let Some(core) = weak.upgrade() else {
            return;
        };
        let (filter, reason, reset, ticket) = {
            let mut f = lock(&core.sync.fetch);
            let tags = std::mem::take(&mut f.tags);
            let filter = if f.all { None } else { Some(tags) };
            f.all = false;
            f.again = false;
            f.started = Some(Instant::now());
            let reason = std::mem::take(&mut f.reason);
            (filter, reason, f.reset.take(), f.queued)
        };
        if let Some(epoch) = reset {
            relay_reset(&core, &epoch);
        }
        if !core.is_stopping() {
            fetch(&core, filter.as_ref(), &reason);
        }
        let mut f = lock(&core.sync.fetch);
        f.finished = f.finished.max(ticket);
        core.sync.fetched.notify_all();
        if !f.again || core.is_stopping() {
            f.running = false;
            return;
        }
    }
}

/// The relay's sync data was reset: its records are gone (the cursors and the received server
/// streams with them); `maxDseq` and the processed set stay (§7.1 step 2).
fn relay_reset(core: &Arc<Core>, epoch: &str) {
    {
        let mut s = store(core);
        s.state.cursors.clear();
        drop_server_streams(&mut s.inbox);
        if !epoch.is_empty() && s.state.epoch != epoch {
            let old = std::mem::replace(&mut s.state.epoch, epoch.to_string());
            s.replaced_epoch = Some(old);
        }
        let _ = save_state(core, &s);
        let _ = save_inbox(core, &s);
    }
    emit_rooms(core, "server");
}

/// What one fetch changed.
#[derive(Default)]
struct Fetched {
    records: usize,
    streams: BTreeSet<String>,
}

/// §7.1: per known repository, the new records since its cursor, decrypted, checked and
/// materialised into `inbox.json`; then the windows of the affected repositories hear about it.
fn fetch(core: &Arc<Core>, only: Option<&BTreeSet<String>>, reason: &str) {
    let net = syncnet::net_state(core);
    if net.state != "ok" {
        return;
    }
    refresh_usage(core);
    let Some(key) = loaded_key(core) else {
        return;
    };
    let mut repos = begin_fetch(core, &net, only);
    // This computer's relay id: from the engine, else the last one it reported. Unknown → no
    // fetch: its own uploads would show as incoming.
    let own = store(core).state.dev.clone();
    if own.is_empty() {
        repos.clear();
    }
    let mut done = Fetched::default();
    for (repo_key, tags) in repos {
        if let Err(e) = fetch_repo(core, &key, &own, &repo_key, &tags, &mut done) {
            core.log(&format!("sync: fetch stopped: {}", e.message));
            break;
        }
    }
    hygiene(core);
    learn_names(core);
    if done.records > 0 {
        core.log(&format!(
            "sync: received {} uploads ({reason})",
            done.records
        ));
    }
    announce_changes(core, &done.streams);
    crate::syncweb::after_fetch(core);
    if done.records > 0 {
        crate::syncauto::after_fetch(core);
    }
}

/// Epoch check (§7.1 step 2) and the list of repositories to fetch (seen in the last 30 days).
fn begin_fetch(
    core: &Core,
    net: &NetState,
    only: Option<&BTreeSet<String>>,
) -> Vec<(String, Vec<String>)> {
    let now = now_ms();
    let mut s = store(core);
    // Right after a reset this computer heard of first, the engine may still report the epoch
    // that reset replaced: not a new reset (it would drop what was fetched since).
    let lagging = s.replaced_epoch.as_deref() == Some(net.epoch.as_str());
    if !net.epoch.is_empty() && s.state.epoch != net.epoch && !lagging {
        if !s.state.epoch.is_empty() {
            s.state.cursors.clear();
            drop_server_streams(&mut s.inbox);
            let _ = save_inbox(core, &s);
        }
        s.state.epoch = net.epoch.clone();
    }
    if s.state.epoch == net.epoch {
        s.replaced_epoch = None;
    }
    if !net.dev.is_empty() {
        s.state.dev = net.dev.clone();
    }
    s.state.last_fetch = now;
    let _ = save_state(core, &s);
    let mut out = Vec::new();
    for (key, entry) in &s.repos.repos {
        if now.saturating_sub(entry.last_seen) > KEEP_MS || entry.tags.is_empty() {
            continue;
        }
        if only.is_some_and(|tags| !entry.tags.iter().any(|t| tags.contains(t))) {
            continue;
        }
        out.push((key.clone(), entry.tags.clone()));
    }
    out
}

/// A raw relay line, checked before anything else (§7.1 step 3).
fn parse_line(v: &Value) -> Option<RelayLine> {
    let line: RelayLine = serde_json::from_value(v.clone()).ok()?;
    let tag_ok = |t: &String| t.len() == 32 && t.bytes().all(is_lower_hex);
    let ok = syncnet::valid_dev(&line.dev)
        && line.seq > 0
        && line.dseq > 0
        && (1..=2).contains(&line.tags.len())
        && line.tags.iter().all(tag_ok)
        && line.objs.len() <= 256
        && line.objs.iter().all(|id| valid_obj_id(id))
        && line.body.len() <= 65_536;
    ok.then_some(line)
}

/// Fetches one repository page by page (§7.1 steps 2a–5).
fn fetch_repo(
    core: &Core,
    key: &SyncKey,
    own_dev: &str,
    repo_key: &str,
    tags: &[String],
    done: &mut Fetched,
) -> Result<(), SvcError> {
    let mut cursor = {
        let mut s = store(core);
        if s.state.repo_tags.get(repo_key).map(Vec::as_slice) != Some(tags) {
            s.state.cursors.remove(repo_key);
            s.state.max_dseq.remove(repo_key);
            let key = repo_key.to_string();
            s.state.repo_tags.insert(key, tags.to_vec());
        }
        s.state.cursors.get(repo_key).copied().unwrap_or(0)
    };
    for _ in 0..LOG_PAGES_MAX {
        let page = syncnet::get_log(core, tags, cursor, LOG_LIMIT)?;
        let mut opened = Vec::with_capacity(page.records.len());
        for raw in &page.records {
            let Some(line) = parse_line(raw) else {
                continue;
            };
            if line.dev == own_dev {
                continue;
            }
            let body = open_record(key, &line);
            opened.push((line, body));
        }
        cursor = cursor.max(page.next);
        apply_page(core, repo_key, opened, cursor, &page.seen, done);
        if !page.more {
            break;
        }
    }
    if cursor > 0 {
        let acks: Vec<(String, u64)> = tags.iter().map(|t| (t.clone(), cursor)).collect();
        let _ = syncnet::ack(core, &acks);
    }
    Ok(())
}

/// Checks and materialises one page of records, then saves the cursor (all under one lock).
fn apply_page(
    core: &Core,
    repo_key: &str,
    opened: Vec<(RelayLine, Result<Body, SvcError>)>,
    cursor: u64,
    seen: &BTreeMap<String, u64>,
    done: &mut Fetched,
) {
    let now = now_ms();
    let mut s = store(core);
    let st = &mut *s;
    for (line, body) in opened {
        let mut body = match body {
            Ok(body) => body,
            Err(e) if e.code == "E_SYNC_KEY" => {
                *st.state.other_key.entry(line.dev).or_default() += 1;
                continue;
            }
            Err(_) => {
                let text = "an upload on your server was damaged; it was ignored";
                warn(&mut st.state, text, now);
                continue;
            }
        };
        let dropped = match validate_body(&mut body, &line.objs) {
            Ok(n) => n,
            Err(why) => {
                let text = format!("an upload from {} was ignored: {why}", body.stream.name);
                warn(&mut st.state, &clean(&text), now);
                continue;
            }
        };
        let max = st.state.max_dseq.entry(repo_key.to_string()).or_default();
        match check_dseq(max, &mut st.state.seen, &line.dev, line.dseq, now) {
            Seen::Duplicate => continue,
            Seen::Rollback => {
                let text = format!(
                    "Your server sent an older upload from {} again; it was ignored.",
                    body.stream.name
                );
                warn(&mut st.state, &clean(&text), now);
                continue;
            }
            Seen::New => {}
        }
        if !body.stream.name.is_empty() {
            let name = body.stream.name.clone();
            st.state.names.insert(line.dev.clone(), name);
        }
        let got = body.got.clone();
        let rec = Incoming {
            dev: line.dev,
            dseq: line.dseq,
            tags: line.tags,
            body,
        };
        let (streams, pending) = (&mut st.inbox.streams, &mut st.inbox.pending_sets);
        let changed = apply_record(streams, pending, rec, "server", now);
        done.records += 1;
        if let Some(id) = changed {
            keep_got(&mut st.inbox, &id, got);
            if dropped > 0 {
                if let Some(stream) = st.inbox.streams.get_mut(&id) {
                    let text = "some uploaded files were not valid and were skipped";
                    stream.warning = Some(text.to_string());
                }
            }
            done.streams.insert(id);
        }
    }
    let key = repo_key.to_string();
    st.state.cursors.insert(key.clone(), cursor);
    let relay_seen = st.state.relay_seen.entry(key).or_default();
    for (dev, seq) in seen {
        let top = relay_seen.entry(dev.clone()).or_default();
        *top = (*top).max(*seq);
    }
    let _ = save_state(core, &s);
    let _ = save_inbox(core, &s);
}

fn clean(text: &str) -> String {
    crate::syncfmt::clean_text(text, 300)
}

fn warn(state: &mut StateFile, text: &str, now: u64) {
    state.warning = Some(text.to_string());
    state.warning_at = now;
}

/// §7.3: incomplete sets, streams with nothing newer than 30 days, the object cache.
fn hygiene(core: &Core) {
    let now = now_ms();
    {
        let mut s = store(core);
        let st = &mut *s;
        let inbox = &mut st.inbox;
        let mut changed = expire_sets(&mut inbox.streams, &mut inbox.pending_sets, now);
        let before = inbox.streams.len();
        let fresh = |_: &String, x: &mut StreamState| now.saturating_sub(x.received) <= KEEP_MS;
        inbox.streams.retain(fresh);
        changed |= inbox.streams.len() != before;
        let streams = &inbox.streams;
        inbox.dismissed.retain(|id, _| streams.contains_key(id));
        if changed {
            let _ = save_inbox(core, &s);
        }
    }
    trim_cache(core, CACHE_MAX);
}

/// Names of relay devices whose records this computer cannot read (`server.otherKey`).
fn learn_names(core: &Core) {
    let unknown = {
        let s = store(core);
        let names = &s.state.names;
        s.state.other_key.keys().any(|dev| !names.contains_key(dev))
    };
    if !unknown {
        return;
    }
    let Ok(list) = syncnet::devices(core) else {
        return;
    };
    let mut s = store(core);
    for d in &list {
        let id = str_of(d, "id");
        let name = crate::syncfmt::clean_text(str_of(d, "name"), 64);
        if syncnet::valid_dev(id) && !name.is_empty() {
            s.state.names.insert(id.to_string(), name);
        }
    }
    let _ = save_state(core, &s);
}

/// `sync.changed {reason:"incoming"}` to the workspaces of every repository whose tags match a
/// changed stream: the workspaces that showed it, and every open workspace whose folder is that
/// repository's top, inside it or around it.
fn announce_changes(core: &Arc<Core>, streams: &BTreeSet<String>) {
    if streams.is_empty() {
        return;
    }
    let (mut wss, tops) = {
        let s = store(core);
        let mut tags: BTreeSet<&String> = BTreeSet::new();
        for id in streams {
            if let Some(st) = s.inbox.streams.get(id) {
                tags.extend(st.tags.iter());
            }
        }
        let mut wss: BTreeSet<String> = BTreeSet::new();
        let mut tops: Vec<PathBuf> = Vec::new();
        for (key, entry) in &s.repos.repos {
            if entry.tags.iter().any(|t| tags.contains(t)) {
                wss.extend(s.repos.wss.get(key).cloned().unwrap_or_default());
                if !entry.top.is_empty() {
                    tops.push(PathBuf::from(&entry.top));
                }
            }
        }
        (wss, tops)
    };
    for w in core.loaded() {
        let near = |root: &PathBuf| {
            let related =
                |top: &PathBuf| path_starts_with(root, top) || path_starts_with(top, root);
            tops.iter().any(related)
        };
        if w.roots.iter().any(near) {
            wss.insert(w.ws.clone());
        }
    }
    for ws in wss {
        if core.room_size(&ws) > 0 {
            emit_changed(core, &ws, "incoming");
        }
    }
}

/// The ids a stream's files and commits refer to (the live path marks the missing ones).
pub(crate) fn stream_objs(st: &StreamState) -> Vec<String> {
    let body = Body {
        files: st.files.values().cloned().collect(),
        commits: st.commits.clone(),
        ..Body::default()
    };
    body_objs(&body)
}

// ---- the timer --------------------------------------------------------------------------------

/// Starts `tp-sync-timer` once: every second it tags this device with its kid when needed and
/// expires export packs; every 2 minutes it fetches while the relay does not push and a folder
/// window is open (§7.1).
pub(crate) fn start_timer(core: &Arc<Core>) {
    if core.sync.timer.swap(true, Ordering::SeqCst) {
        return;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("tp-sync-timer".to_string())
        .spawn(move || timer_loop(&weak));
    if let Err(e) = spawned {
        core.sync.timer.store(false, Ordering::SeqCst);
        core.log(&format!("sync: could not start the timer: {e}"));
    }
}

fn timer_loop(weak: &Weak<Core>) {
    let mut poll_wait: u64 = TIMER_TICKS;
    let mut announce_wait: u64 = 0;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        crate::synclive::cleanup(&core);
        announce_wait = announce_wait.saturating_sub(1);
        if announce_wait == 0 && !announce(&core) {
            announce_wait = 60;
        }
        cold_fetch(&core);
        poll_wait = poll_wait.saturating_sub(1);
        if poll_wait == 0 {
            poll_wait = TIMER_TICKS;
            poll(&core);
        }
    }
}

/// The first fetch after K was loaded (a cold start), once the relay is reachable.
fn cold_fetch(core: &Arc<Core>) {
    if syncnet::net_state(core).state != "ok" {
        return;
    }
    if core.sync.cold_fetch.swap(false, Ordering::SeqCst) {
        request_fetch(core, "key");
    }
}

/// `devices/self {kid}` when K is loaded and the relay is reachable. False when it failed.
fn announce(core: &Core) -> bool {
    if !core.sync.announce.load(Ordering::SeqCst) {
        return true;
    }
    let net = syncnet::net_state(core);
    let Some(key) = loaded_key(core) else {
        return true;
    };
    if net.state != "ok" || net.dev.is_empty() {
        return true;
    }
    core.sync.announce.store(false, Ordering::SeqCst);
    match syncnet::devices_self(core, &key.kid_hex()) {
        Ok(()) => true,
        Err(e) => {
            let why = e.message;
            core.log(&format!(
                "sync: could not tag this device with its key: {why}"
            ));
            core.sync.announce.store(true, Ordering::SeqCst);
            false
        }
    }
}

/// The 2-minute fetch of computers without relay pushes (while a folder window is open or a
/// folder is linked for auto-sync).
fn poll(core: &Arc<Core>) {
    let net = syncnet::net_state(core);
    if net.push || net.state != "ok" || loaded_key(core).is_none() {
        return;
    }
    let open = core.loaded().iter().any(|w| core.room_size(&w.ws) > 0);
    if open {
        request_fetch(core, "timer");
        return;
    }
    let linked = crate::syncauto::linked_tags(core);
    if !linked.is_empty() {
        queue_fetch(core, Some(linked), "timer");
    }
}

#[cfg(test)]
pub(crate) fn test_set_key(core: &Core) {
    lock(&core.sync.key).key = Some(Arc::new(crate::synckey::test_key()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use crate::syncfmt::{plan_blob, seal_record, FileEntry, RepoInfo, StreamInfo, LIVE_CHUNK};
    use crate::synckey::test_key;

    const STORED: &str = "v1.bdf301efdecf499b.AAECAwQFBgcICQoLDA0ODw";
    const KID: &str = "bdf301efdecf499b";
    const DEV1: &str = "s_000000000000000000000001";
    const REPO: &str = "0123456789abcdef";

    fn provider(answer: Result<Option<&'static str>, &'static str>) -> SyncKeyFn {
        Arc::new(move || -> Result<Option<String>, String> {
            match answer {
                Ok(stored) => Ok(stored.map(str::to_string)),
                Err(e) => Err(e.to_string()),
            }
        })
    }

    #[test]
    fn the_provider_is_called_lazily_and_throttled() {
        let (core, base) = test_core("syncstore-key");
        assert_eq!(key_state(&core)["state"], "none");
        let calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&calls);
        let failing: SyncKeyFn = Arc::new(move || -> Result<Option<String>, String> {
            counter.fetch_add(1, Ordering::SeqCst);
            Err("denied".to_string())
        });
        set_provider(&core, failing);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "not called when set");
        assert_eq!(key(&core).unwrap_err().data.unwrap()["state"], "locked");
        assert_eq!(key_state(&core)["state"], "locked");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "once per 60 s");
        set_provider(&core, provider(Ok(Some(STORED))));
        assert_eq!(key_state(&core), json!({"state": "set", "kid": KID}));
        set_provider(&core, provider(Ok(Some("garbage"))));
        assert_eq!(key(&core).unwrap().kid_hex(), KID, "kept once loaded");
        let (other, base2) = test_core("syncstore-key2");
        set_provider(&other, provider(Ok(Some("v1.x.y"))));
        assert_eq!(key_state(&other)["state"], "error");
        set_provider(&other, provider(Ok(None)));
        assert_eq!(key_state(&other)["state"], "none");
        set_provider(&other, provider(Err("no keychain")));
        assert_eq!(key_state(&other)["state"], "locked");
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&base2);
    }

    #[test]
    fn the_first_key_load_asks_for_a_fetch() {
        let (core, base) = test_core("syncstore-cold");
        let queued = |core: &Arc<Core>| lock(&core.sync.fetch).queued;
        set_provider(&core, provider(Ok(Some(STORED))));
        key(&core).unwrap();
        assert!(core.sync.cold_fetch.load(Ordering::SeqCst));
        // Not before the relay can be reached.
        cold_fetch(&core);
        assert!(core.sync.cold_fetch.load(Ordering::SeqCst));
        assert_eq!(queued(&core), 0);
        let net = json!({"op": "sync.net", "state": "ok", "dev": DEV1});
        syncnet::on_state(&core, &net);
        for _ in 0..300 {
            if queued(&core) > 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let before = queued(&core);
        assert_eq!(before, 1, "the server state's own fetch");
        cold_fetch(&core);
        assert!(!core.sync.cold_fetch.load(Ordering::SeqCst));
        assert_eq!(queued(&core), before + 1);
        cold_fetch(&core);
        assert_eq!(queued(&core), before + 1, "once");
        // A key that is loaded already asks for nothing.
        key(&core).unwrap();
        assert!(!core.sync.cold_fetch.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dseqs_are_reserved_and_persisted() {
        let (core, base) = test_core("syncstore-dseq");
        let before = now_ms();
        let first = next_dseqs(&core, 3).unwrap();
        assert!(first >= before);
        let saved = crate::util::read_json(&sync_dir(&core).join(STATE_FILE)).unwrap();
        assert_eq!(saved["dseq"], first + 2);
        assert!(next_dseqs(&core, 1).unwrap() >= first + 3);
        let far = now_ms() + 10_000_000;
        set_dseq_floor(&core, far).unwrap();
        assert_eq!(next_dseqs(&core, 1).unwrap(), far + 1);
        let _guard = post_lock(&core);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn stream(id: &str, source: &str, dseq: u64, tags: &[&str]) -> StreamState {
        let mut files = BTreeMap::new();
        for p in ["a.txt", "b.txt"] {
            let entry = FileEntry {
                path: p.to_string(),
                op: "delete".to_string(),
                orig: None,
                mode: None,
                oid: None,
                size: None,
                chunk: None,
                objs: None,
                base: None,
                prev: None,
            };
            files.insert(p.to_string(), entry);
        }
        StreamState {
            id: id.to_string(),
            source: source.to_string(),
            hash: "sha1".to_string(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
            dseq,
            received: now_ms(),
            files,
            ..StreamState::default()
        }
    }

    const ROOT: &str = "d70bb4348da240ef48f3c0c3697b9a99";
    const REMOTE: &str = "fbfa57677ef63f874b0136c646e75471";
    const FORK: &str = "3b42ad19f945d59381fc0c2156d43c56";

    #[test]
    fn epoch_changes_drop_server_streams_but_keep_max_dseq() {
        let (core, base) = test_core("syncstore-epoch");
        {
            let mut s = store(&core);
            s.state.epoch = "1111111111111111".to_string();
            s.state.cursors.insert(REPO.to_string(), 99);
            let mut max = BTreeMap::new();
            max.insert(DEV1.to_string(), 7);
            s.state.max_dseq.insert(REPO.to_string(), max);
            let server = stream("1111111111111111", "server", 7, &[ROOT]);
            let live = stream("2222222222222222", "live", 0, &[ROOT]);
            s.inbox.streams.insert(server.id.clone(), server);
            s.inbox.streams.insert(live.id.clone(), live);
        }
        let mut net = syncnet::net_state(&core);
        net.epoch = "2222222222222222".to_string();
        begin_fetch(&core, &net, None);
        let s = store(&core);
        assert!(s.state.cursors.is_empty());
        assert_eq!(s.state.max_dseq.len(), 1);
        assert_eq!(s.state.epoch, "2222222222222222");
        let ids: Vec<&String> = s.inbox.streams.keys().collect();
        assert_eq!(ids, vec!["2222222222222222"]);
        drop(s);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_pushed_reset_is_not_undone_by_a_late_engine_report() {
        let (core, base) = test_core("syncstore-reset");
        store(&core).state.epoch = "1111111111111111".to_string();
        relay_reset(&core, "2222222222222222");
        // The engine still reports the old epoch: not a reset back.
        let mut net = syncnet::net_state(&core);
        net.epoch = "1111111111111111".to_string();
        begin_fetch(&core, &net, None);
        assert_eq!(store(&core).state.epoch, "2222222222222222");
        // What was fetched meanwhile stays when the engine catches up.
        {
            let mut s = store(&core);
            let server = stream("3333333333333333", "server", 9, &[ROOT]);
            s.inbox.streams.insert(server.id.clone(), server);
        }
        net.epoch = "2222222222222222".to_string();
        begin_fetch(&core, &net, None);
        assert_eq!(store(&core).inbox.streams.len(), 1);
        // A later change of epoch is a reset again.
        net.epoch = "4444444444444444".to_string();
        begin_fetch(&core, &net, None);
        assert!(store(&core).inbox.streams.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Another Core on the same folders (a restart of the services).
    fn restart(core: &Core) -> Core {
        let log: crate::svccore::LogFn = Arc::new(|_: &str| {});
        let (config, data) = (core.config_dir.clone(), core.data_dir.clone());
        Core::new(config, data, "0".into(), log)
    }

    #[test]
    fn a_corrupt_inbox_resets_the_cursors() {
        let (core, base) = test_core("syncstore-corrupt");
        {
            let mut s = store(&core);
            s.state.cursors.insert(REPO.to_string(), 99);
            s.state.seen.insert(DEV1.to_string(), vec![[5, 1]]);
            s.state.max_dseq.insert(REPO.to_string(), BTreeMap::new());
            save_state(&core, &s).unwrap();
        }
        std::fs::write(sync_dir(&core).join(INBOX_FILE), b"{broken").unwrap();
        // A new services start (the same data folder).
        let fresh = restart(&core);
        let s = store(&fresh);
        assert!(s.state.cursors.is_empty());
        assert!(s.state.seen.is_empty());
        assert!(s.state.max_dseq.is_empty());
        drop(s);
        let bad = std::fs::read_dir(sync_dir(&core))
            .unwrap()
            .flatten()
            .any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("inbox.json.bad-")
            });
        assert!(bad);
        // A corrupt state.json drops the server streams.
        {
            let mut s = store(&fresh);
            let server = stream("1111111111111111", "server", 7, &[ROOT]);
            s.inbox.streams.insert(server.id.clone(), server);
            save_inbox(&fresh, &s).unwrap();
        }
        std::fs::write(sync_dir(&core).join(STATE_FILE), b"[1,2").unwrap();
        let third = restart(&core);
        assert!(store(&third).inbox.streams.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn streams_dismissals_and_other_remotes() {
        let (core, base) = test_core("syncstore-streams");
        {
            let mut s = store(&core);
            let mut a = stream("aaaaaaaaaaaaaaaa", "server", 7, &[ROOT, REMOTE]);
            a.at = 2;
            let mut fork = stream("bbbbbbbbbbbbbbbb", "server", 3, &[ROOT, FORK]);
            fork.at = 1;
            s.inbox.streams.insert(a.id.clone(), a);
            s.inbox.streams.insert(fork.id.clone(), fork);
        }
        let local = vec![ROOT.to_string(), REMOTE.to_string()];
        let found = streams_for(&core, &local, "sha1");
        assert_eq!(found.len(), 2);
        assert!(!found[0].other_remote);
        assert!(found[1].other_remote);
        assert!(streams_for(&core, &local, "sha256").is_empty());
        assert_eq!(streams_for(&core, &[FORK.to_string()], "sha1").len(), 1);
        let one = [("a.txt".to_string(), None)];
        dismiss(&core, "aaaaaaaaaaaaaaaa", Some(&one)).unwrap();
        let found = streams_for(&core, &local, "sha1");
        assert_eq!(found[0].files.len(), 1);
        dismiss(&core, "bbbbbbbbbbbbbbbb", None).unwrap();
        assert_eq!(streams_for(&core, &local, "sha1").len(), 1);
        // A newer record brings the stream back.
        store(&core)
            .inbox
            .streams
            .get_mut("bbbbbbbbbbbbbbbb")
            .unwrap()
            .dseq = 4;
        assert_eq!(streams_for(&core, &local, "sha1").len(), 2);
        let unknown = dismiss(&core, "cccccccccccccccc", None).unwrap_err();
        assert_eq!(unknown.code, "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn uploads_follow_kinds_and_scopes() {
        let (core, base) = test_core("syncstore-uploads");
        let wt = "8137a7268401bf52";
        let f = |p: &str| (p.to_string(), Some("a".repeat(40)), "put".to_string());
        record_upload(&core, wt, "put", &[f("src/a"), f("docs/b")], 5, 50);
        record_upload(&core, wt, "set:src", &[f("src/c")], 6, 60);
        let marks = uploads_for(&core, wt);
        let paths: Vec<&String> = marks.keys().collect();
        assert_eq!(paths, vec!["docs/b", "src/c"]);
        record_upload(&core, wt, "retract", &[f("docs/b")], 7, 70);
        record_upload(&core, wt, "set", &[f("x")], 8, 80);
        let marks = uploads_for(&core, wt);
        assert_eq!(marks.keys().collect::<Vec<_>>(), vec!["x"]);
        // seenBy: the relay's acks for this repository.
        let entry = RepoEntry {
            tags: vec![ROOT.to_string()],
            wt: wt.to_string(),
            ws: "0123456789abcdef".to_string(),
            hash: "sha1".to_string(),
            ..RepoEntry::default()
        };
        note_repo(&core, REPO, entry);
        {
            let mut s = store(&core);
            let (dev2, dev3) = ("s_000000000000000000000002", "s_000000000000000000000003");
            let mut seen = BTreeMap::new();
            seen.insert(dev2.to_string(), 80);
            seen.insert(dev3.to_string(), 10);
            s.state.relay_seen.insert(REPO.to_string(), seen);
            let name = "LAPTOP-B".to_string();
            s.state.names.insert(dev2.to_string(), name);
        }
        let marks = uploads_for(&core, wt);
        assert_eq!(marks["x"].seen_by, vec!["LAPTOP-B".to_string()]);
        let found = repos_matching(&core, &[ROOT.to_string()]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].wt, wt);
        assert!(repos_matching(&core, &[FORK.to_string()]).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_cache_is_trimmed_to_its_cap() {
        let (core, base) = test_core("syncstore-cache");
        let big = vec![7u8; 1024];
        for i in 0..40u32 {
            let id = format!("{i:064x}");
            cache_object(&core, &id, &big).unwrap();
        }
        let old = cache_path(&core, &format!("{:064x}", 0));
        let file = std::fs::File::options().write(true).open(&old).unwrap();
        let long_ago = SystemTime::now() - Duration::from_secs(3600);
        file.set_modified(long_ago).unwrap();
        drop(file);
        let cap = 30 * 1024;
        trim_cache(&core, cap);
        assert!(!old.exists(), "the least recently used goes first");
        let mut total = 0;
        let shards = std::fs::read_dir(sync_dir(&core).join("cache")).unwrap();
        for shard in shards.flatten() {
            for f in std::fs::read_dir(shard.path()).unwrap().flatten() {
                total += f.metadata().unwrap().len();
            }
        }
        assert!(total <= cap && total >= cap - 1024);
        assert!(!has_object(&core, "../x"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_marks() {
        let (core, base) = test_core("syncstore-merge");
        assert_eq!(merge_mark(&core, "l", "b", "t"), None);
        mark_merge(&core, "l", "b", "t", 2);
        assert_eq!(merge_mark(&core, "l", "b", "t"), Some(2));
        assert_eq!(merge_mark(&core, "l", "t", "b"), None);
        let _ = std::fs::remove_dir_all(&base);
    }

    fn put_body(key: &SyncKey, name: &str, path: &str) -> Body {
        let oid = "c".repeat(40);
        let plan = plan_blob(key, &oid, 5, LIVE_CHUNK);
        Body {
            v: 1,
            kind: "put".to_string(),
            at: 1,
            stream: StreamInfo {
                machine: "01JF0000000000000000000000".to_string(),
                name: name.to_string(),
                wt: "8137a7268401bf52".to_string(),
                branch: "main".to_string(),
                ..StreamInfo::default()
            },
            repo: RepoInfo {
                hash: "sha1".to_string(),
            },
            files: vec![FileEntry {
                path: path.to_string(),
                op: "put".to_string(),
                orig: None,
                mode: Some("100644".to_string()),
                oid: Some(oid),
                size: Some(5),
                chunk: Some(LIVE_CHUNK),
                objs: Some(plan.ids),
                base: None,
                prev: None,
            }],
            ..Body::default()
        }
    }

    fn line(key: &SyncKey, dev: &str, dseq: u64, body: &Body) -> RelayLine {
        let tags = vec![ROOT.to_string()];
        let sealed = seal_record(key, dev, dseq, &tags, body).unwrap();
        RelayLine {
            seq: dseq,
            dev: dev.to_string(),
            dseq,
            tags,
            objs: sealed.objs,
            body: sealed.body,
        }
    }

    #[test]
    fn pages_apply_with_the_rollback_check() {
        let (core, base) = test_core("syncstore-pages");
        let key = test_key();
        let dev = "s_000000000000000000000009";
        let other = crate::synckey::SyncKey::from_bytes([9u8; 16]).unwrap();
        let first = line(&key, dev, 7, &put_body(&key, "LAPTOP-A", "a.txt"));
        let older = line(&key, dev, 5, &put_body(&key, "LAPTOP-A", "b.txt"));
        let dev_x = "s_00000000000000000000000a";
        let foreign = line(&other, dev_x, 3, &put_body(&other, "X", "c"));
        let opened: Vec<(RelayLine, Result<Body, SvcError>)> = [first.clone(), older, foreign]
            .into_iter()
            .map(|l| {
                let body = open_record(&key, &l);
                (l, body)
            })
            .collect();
        let mut done = Fetched::default();
        let seen = BTreeMap::new();
        apply_page(&core, REPO, opened, 9, &seen, &mut done);
        assert_eq!(done.records, 1);
        let s = store(&core);
        let stream = s.inbox.streams.values().next().unwrap();
        assert_eq!(stream.files.keys().collect::<Vec<_>>(), vec!["a.txt"]);
        assert!(s
            .state
            .warning
            .as_ref()
            .unwrap()
            .contains("older upload from LAPTOP-A"));
        assert_eq!(s.state.other_key.get(dev_x), Some(&1));
        assert_eq!(s.state.cursors.get(REPO), Some(&9));
        drop(s);
        // The same record again (another repository): a duplicate, nothing applied.
        let again = vec![(first.clone(), open_record(&key, &first))];
        let mut done = Fetched::default();
        apply_page(&core, "fedcba9876543210", again, 9, &seen, &mut done);
        assert_eq!(done.records, 0);
        let bad = json!({"seq": 1, "dev": "s_bad", "dseq": 1, "tags": [ROOT], "body": "x"});
        assert!(parse_line(&bad).is_none());
        let good = json!({"seq": 1, "dev": dev, "dseq": 1, "tags": [ROOT], "body": "x"});
        assert!(parse_line(&good).is_some());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn changed_tags_fetch_the_repository_again() {
        let (core, base) = test_core("syncstore-tags");
        {
            let mut s = store(&core);
            s.state
                .repo_tags
                .insert(REPO.to_string(), vec![ROOT.to_string()]);
            s.state.cursors.insert(REPO.to_string(), 50);
            let mut max = BTreeMap::new();
            max.insert(DEV1.to_string(), 7);
            s.state.max_dseq.insert(REPO.to_string(), max);
        }
        let key = test_key();
        let tags = vec![ROOT.to_string(), REMOTE.to_string()];
        let mut done = Fetched::default();
        // No engine link: the first page fails, after the reset (§7.1 step 2a).
        let e = fetch_repo(&core, &key, DEV1, REPO, &tags, &mut done).unwrap_err();
        assert_eq!(e.code, "E_SYNC_OFFLINE");
        let s = store(&core);
        assert!(!s.state.cursors.contains_key(REPO));
        assert!(!s.state.max_dseq.contains_key(REPO));
        assert_eq!(s.state.repo_tags.get(REPO), Some(&tags));
        drop(s);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn keys_change_and_clear_what_was_received() {
        let (core, base) = test_core("syncstore-setkey");
        {
            let mut s = store(&core);
            let server = stream("1111111111111111", "server", 7, &[ROOT]);
            s.inbox.streams.insert(server.id.clone(), server);
            s.state.cursors.insert(REPO.to_string(), 5);
        }
        assert_eq!(set_key(&core, Some(STORED)).unwrap(), Some(KID.to_string()));
        assert!(store(&core).inbox.streams.is_empty());
        assert!(store(&core).state.cursors.is_empty());
        assert!(set_key(&core, Some("nope")).is_err());
        assert!(loaded_key(&core).is_some());
        assert_eq!(set_key(&core, None).unwrap(), None);
        assert!(loaded_key(&core).is_none());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn limits_clamp_and_server_value() {
        let (core, base) = test_core("syncstore-server");
        note_usage(&core, &json!({"used": 10, "quota": 100, "ttlDays": 30}));
        let v = server_value(&core);
        assert_eq!(v["state"], "unreachable");
        assert_eq!(v["used"], 10);
        assert_eq!(v["push"], false);
        note_usage(&core, &json!({"used": 100, "quota": 100}));
        assert_eq!(server_value(&core)["state"], "full");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stream_objects_are_listed() {
        let key = test_key();
        let body = put_body(&key, "A", "a.txt");
        let mut st = StreamState::default();
        for f in body.files.clone() {
            st.files.insert(f.path.clone(), f);
        }
        assert_eq!(stream_objs(&st), body_objs(&body));
    }

    #[test]
    fn link_maps_and_record_got_are_kept() {
        let (core, base) = test_core("syncstore-maps");
        let mut maps = LinkMaps::default();
        let o1 = Some("o1".to_string());
        maps.got.insert("a.txt".to_string(), o1);
        maps.got_at.insert("a.txt".to_string(), 5);
        maps.sent = Some("fp".to_string());
        save_link_maps(&core, vec![("wt1".to_string(), maps.clone())]);
        assert_eq!(link_maps(&core, "wt1"), maps);
        assert_eq!(link_maps(&core, "wt2"), LinkMaps::default());
        // On disk: loaded again after a restart; a 2.3 file has none.
        lock(&core.sync.store).loaded = false;
        assert_eq!(link_maps(&core, "wt1"), maps);
        let old: UploadsFile = serde_json::from_value(json!({"v": 1, "wt": {}})).unwrap();
        assert!(old.maps.is_empty());
        // The record-level got of a stream; a stream that is gone loses it.
        let mut inbox = InboxFile::default();
        let fresh = StreamState::default();
        inbox.streams.insert("s1".to_string(), fresh);
        let got = BTreeMap::from([("a.txt".to_string(), "o1".to_string())]);
        keep_got(&mut inbox, "s1", got.clone());
        keep_got(&mut inbox, "s9", got.clone());
        assert_eq!(inbox.got.get("s1"), Some(&got));
        assert!(!inbox.got.contains_key("s9"));
        inbox.streams.clear();
        keep_got(&mut inbox, "s1", BTreeMap::new());
        assert!(inbox.got.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_newest_peer_stream_and_the_way_back() {
        let (core, base) = test_core("syncstore-newest");
        let tags = vec!["t1".to_string()];
        let stream = |id: &str, machine: &str, wt: &str, at: u64| StreamState {
            id: id.to_string(),
            machine: machine.to_string(),
            wt: wt.to_string(),
            hash: "h".to_string(),
            tags: tags.clone(),
            at,
            ..StreamState::default()
        };
        {
            let mut s = store(&core);
            for st in [
                stream("a", "PEER", "w1", 5),
                stream("b", "PEER", "w2", 9),
                stream("c", "OTHER", "w1", 20),
            ] {
                s.inbox.streams.insert(st.id.clone(), st);
            }
        }
        let newest = |wt: Option<&str>| newest_stream(&core, &tags, "h", "PEER", wt);
        assert_eq!(newest(None), Some(("b".to_string(), 9)));
        assert_eq!(newest(Some("w1")), Some(("a".to_string(), 5)));
        assert_eq!(newest(Some("w3")), None);
        let any_hash = newest_stream(&core, &tags, "", "PEER", None);
        assert_eq!(any_hash.map(|v| v.1), Some(9));
        assert_eq!(newest_stream(&core, &tags, "x", "PEER", None), None);
        // Fetch tickets.
        assert!(!fetch_pending(&core));
        assert_eq!((fetch_mark(&core), fetches_done(&core)), (0, 0));
        lock(&core.sync.fetch).queued = 1;
        assert!(fetch_pending(&core));
        // Back after 30 s away, not after a short drop.
        let t0 = Instant::now();
        assert!(!note_away(&core, false, t0));
        assert!(!note_away(&core, false, t0 + Duration::from_secs(20)));
        assert!(note_away(&core, true, t0 + Duration::from_secs(31)));
        assert!(!note_away(&core, true, t0 + Duration::from_secs(40)));
        assert!(!note_away(&core, false, t0 + Duration::from_secs(50)));
        assert!(!note_away(&core, true, t0 + Duration::from_secs(60)));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_key_helper() {
        let (core, base) = test_core("syncstore-testkey");
        test_set_key(&core);
        assert_eq!(key(&core).unwrap().kid_hex(), KID);
        let _ = std::fs::remove_dir_all(&base);
    }
}
