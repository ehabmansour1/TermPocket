//! The server copy for the website (PROTOCOL.md §10.15.2, feature `syncWeb`). With Server copy
//! turned on (`sync.web.set {on:true}`), the sync key and a relay 1.4, this computer keeps an
//! encrypted copy of every known checkout in the relay's vault, so the website can open and edit
//! it while every computer is off:
//!
//! - `tree\n<machine>\n<repoKey>`: the root (branch, HEAD, the working changes) of a checkout, its
//!   HEAD manifest object and the content of the text files that fit the budget;
//! - `webidx\n<machine>`: the projects and the acks of the website's edits applied here.
//!
//! The website writes `webedits\n<web id>\n<tree tag>`; this computer applies them through
//! `syncget::apply` with the choice `copy` (never over local work) and acks them in its index.
//! State: `<data>/sync/web.json`, one cache per tree in `<data>/sync/web/`. The thread `sync-web`
//! does the work; the lock `Web::st` is a leaf: it is never held while calling git or the relay.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::git::{self, RepoProbe};
use crate::params::{clamp_int, req_str};
use crate::svccore::{Caller, Core, Workspace};
use crate::syncfmt::{self, clean_text, FileEntry, StreamState};
use crate::syncget::{self, ApplyReq};
use crate::syncgit::{self, RepoRef};
use crate::synckey::{self, SyncKey};
use crate::syncnet::{self, VaultListing, VaultRef};
use crate::syncstore;
use crate::syncup;
use crate::util::{
    atomic_write, display, hex, is_lower_hex, json_bytes, load_json, lock, now_ms,
    path_starts_with, random_bytes, sha256, str_of,
};

const WEB_FILE: &str = "web.json";
const CACHE_DIR: &str = "web";
/// A sealed vault body (relay limit) and the target of a tree root.
const BODY_MAX: usize = 65_536;
const ROOT_TARGET: usize = 8192;
/// webidx caps (C3).
const PROJECTS_MAX: usize = 128;
const ACKS_MAX: usize = 32;
const ACK_FILES: usize = 64;
const ACK_FILES_LESS: usize = 16;
/// webedits caps (C5).
const EDIT_FILES_MAX: usize = 128;
const EDIT_IDS_MAX: usize = 256;
/// The longest path an ack names (the path rule's limit).
const PATH_MAX: usize = 4096;
/// Tree caps (Decision 9).
const TREE_FILES_MAX: usize = 20_000;
const MANY_FILES: &str = "more than 20,000 files";
const OVERLAY_MAX: usize = 5_000;
/// Text files up to this size are kept; a NUL in the first 8000 bytes is binary.
const KEEP_MAX: u64 = 1024 * 1024;
const SNIFF: usize = 8000;
/// Bytes a sealed object adds to its chunk (header and tag), counted in the budget.
const OBJ_OVERHEAD: u64 = 64;
const KEPT_OBJS_MAX: u64 = 50_000;
/// Ids in a ref's `objs`, stable pin sets, delta pin sets and their size.
const OBJS_MAX: usize = 256;
const SHARDS: usize = 8;
const DELTA_MAX: usize = 4;
const DELTA_IDS: usize = 16_384;
/// Blob bytes read from git at once while uploading or sniffing.
const READ_BATCH: u64 = 8 * 1024 * 1024;
const DAY_MS: u64 = 86_400_000;
const ACK_KEEP_MS: u64 = 30 * DAY_MS;
const BROWSER_KEEP_MS: u64 = 90 * DAY_MS;
const OFF_KEEP_MS: u64 = 30 * DAY_MS;
const FOLDER_GONE_MS: u64 = DAY_MS;
const MACHINE_GONE_MS: u64 = 7 * DAY_MS;
const EDIT_SHOW_MS: u64 = DAY_MS;
/// The worker's clock.
const SLICE: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_secs(5);
const FIRST_LOOK: Duration = Duration::from_secs(30);
const SEED_JITTER_S: u64 = 120;
const BUILD_GAP: Duration = Duration::from_secs(2);
/// A tree is put 60 s after the last change, at most 5 minutes late, 10 s after a HEAD move or
/// an applied edit, at least 60 s after its last put.
const QUIET: Duration = Duration::from_secs(60);
const LATE_MAX: Duration = Duration::from_secs(300);
const FAST: Duration = Duration::from_secs(10);
const SPACING: Duration = Duration::from_secs(60);
const SLOW_PASS: Duration = Duration::from_secs(1800);
const ERROR_WAIT: Duration = Duration::from_secs(900);
const WRITES_PER_MIN: usize = 20;
/// Upload speed of the content (bytes per second).
const RATE: u64 = 150 * 1024;
/// At least this long between two object PUTs of a normal pass: the relay counts requests per
/// device, and Upload/Get and the mirror use the same one.
const PUT_GAP: Duration = Duration::from_millis(250);
/// A normal pass stops after this (an upload goes on in the next one): the edits and the index
/// get their turn.
const PASS_MAX: Duration = Duration::from_secs(300);
const KEY_RETRY: Duration = Duration::from_secs(600);
const DEVICES_TTL: Duration = Duration::from_secs(600);
const USAGE_TTL: Duration = Duration::from_secs(600);
const EDITS_EVERY: Duration = Duration::from_secs(600);
const IDX_DELAY: Duration = Duration::from_secs(10);
const IDX_ACK_DELAY: Duration = Duration::from_secs(2);
const OFF_APPLY: Duration = Duration::from_secs(30);
const RESET_APPLY: Duration = Duration::from_secs(60);
const EDITS_PER_PASS: usize = 16;
const DROPS_PER_PASS: usize = 8;
/// Refs of devices never seen in `GET /devices` read in a pass (each version once).
const STRAYS_PER_PASS: usize = 4;
const DROP_RETRY_MS: u64 = 60_000;
const DROP_RETRY_MAX_MS: u64 = 1_800_000;
const NAME_MAX: usize = 64;
/// The devices a browser had before, remembered with it (their edits still apply).
const OLD_DEVS_MAX: usize = 8;
const OLD: &str = "Your server needs relay 1.4 for the server copy.";
const STALE: &str = "the copy on your server changed meanwhile";
const TOO_MANY: &str = "too many copies";
const NO_KEY: &str = "Upload/Get has no sync key on this computer";

type Put = Result<Result<u64, u64>, SvcError>;

// ---- web.json ----------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default, rename_all = "camelCase")]
struct WebFile {
    v: u32,
    on: bool,
    kid: String,
    machine: String,
    /// The writer counter of every body (only grows).
    n: u64,
    /// When Server copy was turned off (the trees go, webidx says `on:false`).
    off_at: Option<u64>,
    /// The edits were applied and the trees deleted after turning off.
    off_done: bool,
    idx: IdxRec,
    trees: BTreeMap<String, TreeRec>,
    browsers: BTreeMap<String, BrowserRec>,
    seqs: BTreeMap<String, u64>,
    edits: BTreeMap<String, EditRec>,
    /// The edits applied here that were forgotten or left with the key before the last rotation
    /// (30 days, at most 32): what a browser sends again with the new key keeps that outcome.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    carried: Vec<EditRec>,
    acks: Vec<Ack>,
    gone: Vec<Gone>,
    /// Other computers and when `GET /vault` last listed them.
    peers: BTreeMap<String, u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct IdxRec {
    tag: String,
    ver: u64,
    n: u64,
    fp: String,
    at: u64,
    on: bool,
    bytes: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct ObjRef {
    o: String,
    size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct Shard {
    /// The pin set id ("" while the shard is empty).
    id: String,
    at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct TreeRec {
    tag: String,
    ver: u64,
    n: u64,
    fp: String,
    at: u64,
    changed: u64,
    head: Option<String>,
    branch: Option<String>,
    manifest: Option<ObjRef>,
    shards: Vec<Shard>,
    delta: Vec<String>,
    files: u64,
    kept: u64,
    bytes: u64,
    /// The sealed root's size (the budget counts 10 × it).
    root_bytes: u64,
    /// new, ok, partial, too-big or error.
    state: String,
    why: Option<String>,
    top: String,
    ws: String,
    name: String,
    remote: String,
    tags: Vec<String>,
    gone_since: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct BrowserRec {
    dev: String,
    name: String,
    seen: u64,
    /// The devices it had before (set up again after Remove): their edits still apply.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    old: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct EditRec {
    ver: u64,
    seq: u64,
    /// waiting, applied, orphan or unreadable.
    state: String,
    files: Vec<AckFile>,
    at: u64,
    browser: String,
    name: String,
    tree: String,
    project: String,
    top: String,
    /// The ref is deleted once the ack that says `done` is on the relay.
    free: bool,
    /// What the body said of each path (`entry_mark`): a newer body that says the same of a
    /// path applied here keeps that outcome.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    marks: BTreeMap<String, String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct AckFile {
    path: String,
    /// saved, merged, same, copy, kept or waiting.
    how: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    oid: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    copy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    why: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct Ack {
    tag: String,
    seq: u64,
    at: u64,
    done: bool,
    files: Vec<AckFile>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct Gone {
    tag: String,
    ver: u64,
    next: u64,
    tries: u32,
}

/// `<data>/sync/web/<repoKey>.json`: what the last build of a tree found.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct TreeCache {
    head: String,
    tree: String,
    /// The HEAD files: `[path, mode, oid, size, natural flag]`, sorted by path bytes.
    files: Vec<MEntry>,
    overlay: Vec<OEntry>,
    /// Content flags (`k` or `binary`) of the blobs looked at.
    sniffed: BTreeMap<String, String>,
    /// The oids whose content was kept at the last put.
    kept: BTreeSet<String>,
    /// The objects uploaded (`o` values: oids, `manifest:…`, `overlay:…`).
    up: BTreeSet<String>,
    /// The ids of each stable pin set and of each delta set as last put.
    shards: Vec<Vec<String>>,
    delta: Vec<Vec<String>>,
    /// A HEAD with more than 20,000 files: not listed again.
    #[serde(skip_serializing_if = "String::is_empty")]
    big: String,
}

type MEntry = (String, String, String, u64, String);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase")]
struct OEntry {
    path: String,
    /// put or delete.
    op: String,
    mode: Option<String>,
    oid: Option<String>,
    size: Option<u64>,
    flag: String,
}

// ---- memory ------------------------------------------------------------------------------------

/// When a tree is due (the worker's view).
#[derive(Debug, Clone, Copy, Default)]
struct Run {
    /// The first and the last change since the last put.
    since: Option<Instant>,
    last: Option<Instant>,
    /// A HEAD move or an applied edit.
    fast: Option<Instant>,
    put: Option<Instant>,
    /// Not before (after an error).
    retry: Option<Instant>,
    /// The slow pass asks for a look.
    slow: bool,
}

impl Run {
    fn touch(&mut self, now: Instant) {
        self.since.get_or_insert(now);
        self.last = Some(now);
    }

    fn dirty(&self) -> bool {
        self.since.is_some() || self.fast.is_some() || self.slow
    }

    /// Due now (`seed`: never put yet).
    fn due(&self, now: Instant, seed: bool) -> bool {
        let spaced = self.put.is_none_or(|p| now.duration_since(p) >= SPACING);
        let allowed = self.retry.is_none_or(|r| now >= r);
        if !spaced || !allowed {
            return false;
        }
        if seed || self.slow {
            return true;
        }
        if self.fast.is_some_and(|f| now.duration_since(f) >= FAST) {
            return true;
        }
        match (self.since, self.last) {
            (Some(s), Some(l)) => {
                now.duration_since(l) >= QUIET || now.duration_since(s) >= LATE_MAX
            }
            _ => false,
        }
    }

    /// After a put that began at `begun`: what changed before it is in the copy.
    fn settled(&mut self, begun: Instant, now: Instant) {
        if self.last.is_none_or(|l| l <= begun) {
            self.since = None;
            self.last = None;
        }
        if self.fast.is_some_and(|f| f <= begun) {
            self.fast = None;
        }
        self.slow = false;
        self.retry = None;
        self.put = Some(now);
    }
}

#[derive(Debug, Clone, Default)]
struct Status {
    /// "", ok, old, nokey, full or error.
    state: &'static str,
    detail: String,
}

#[derive(Default)]
struct State {
    loaded: bool,
    started: bool,
    file: WebFile,
    status: Status,
    wake: bool,
    key_try: Option<Instant>,
    halt: Option<Instant>,
    offline: u32,
    runs: HashMap<String, Run>,
    seed_at: Option<Instant>,
    built_at: Option<Instant>,
    slow_at: Option<Instant>,
    edits_due: bool,
    edits_at: Option<Instant>,
    fetched: bool,
    idx_due: Option<Instant>,
    vault_gen: Option<u64>,
    devices: Option<(Instant, Vec<Value>)>,
    /// The refs read of devices never seen in `GET /devices`: tag → (ver, it is an edit of the
    /// browser its body names).
    strays: HashMap<String, (u64, bool)>,
    /// When each edit ref was last read, at which version: the ones never read at their version,
    /// then the oldest, go first.
    looked: HashMap<String, (u64, Instant)>,
    /// The sync devices of the computers (`GET /vault` machines): a push of another device's write
    /// brings a look for edits.
    computers: HashSet<String>,
    usage: Option<(Instant, Value)>,
    /// The budget of this computer (the last pass worked it out).
    limit: u64,
    writes: VecDeque<Instant>,
}

/// One pass at a time (the worker's, a flush's, `before_reset`'s); the tree caches live here.
#[derive(Default)]
struct Work {
    caches: HashMap<String, TreeCache>,
}

#[derive(Default)]
struct Web {
    st: Mutex<State>,
    wake: Condvar,
    gate: Mutex<Work>,
    /// Flush and reset passes that wait for the gate: the worker's pass stops at its next check.
    urgent: AtomicUsize,
}

/// What a pass does: the worker's look, the quit flush (dirty roots only, the last manifest
/// reused) or the key rotation's apply (every pending edit, copies for anything not clean).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    Flush,
    Reset,
}

type Slot = (Weak<Core>, Arc<Web>);

/// The server copy of every Core (Core has no field for it), found by the Core's address: an
/// entry's `Weak` keeps the allocation, so no other Core can have that address meanwhile.
static WEBS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn web_of(core: &Arc<Core>) -> Arc<Web> {
    let mut all = lock(&WEBS);
    all.retain(|(w, _)| w.strong_count() > 0);
    let me = Arc::as_ptr(core);
    if let Some((_, web)) = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me)) {
        return Arc::clone(web);
    }
    let web = Arc::new(Web::default());
    all.push((Arc::downgrade(core), Arc::clone(&web)));
    web
}

/// The Core's server copy if it has one (the hooks never make one).
fn find(core: &Core) -> Option<Arc<Web>> {
    let all = lock(&WEBS);
    let me: *const Core = core;
    let found = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me));
    found.map(|(_, web)| Arc::clone(web))
}

// ---- methods -----------------------------------------------------------------------------------

/// `sync.web.get {}` → `{on, state, detail?, budget, projects, edits, pending}`.
pub(crate) fn get(core: &Arc<Core>, _p: &Value) -> SvcResult {
    let web = web_of(core);
    let mut st = lock(&web.st);
    load(core, &mut st);
    Ok(status_value(&st))
}

/// `sync.web.set {on}` → as `sync.web.get`. Off: the pending edits are applied first (up to
/// 30 s), then the trees are deleted and the index says `on:false`.
pub(crate) fn set(core: &Arc<Core>, p: &Value) -> SvcResult {
    let Some(on) = p.get("on").and_then(Value::as_bool) else {
        return Err(SvcError::bad_param("on"));
    };
    let web = web_of(core);
    let value = {
        let mut st = lock(&web.st);
        load(core, &mut st);
        let was = st.file.on;
        if on && !was {
            st.file.on = true;
            st.file.off_at = None;
            st.file.off_done = false;
            st.idx_due = Some(Instant::now());
            st.halt = None;
            for run in st.runs.values_mut() {
                run.slow = true;
            }
        } else if !on && was {
            st.file.on = false;
            st.file.off_at = Some(now_ms());
            st.file.off_done = false;
            st.halt = None;
        }
        if on != was {
            save(core, &st.file);
            let word = if on { "on" } else { "off" };
            core.log(&format!("web: server copy {word}"));
        }
        st.wake = true;
        status_value(&st)
    };
    web.wake.notify_all();
    emit_changed(core);
    Ok(value)
}

/// `sync.web.flush {budgetMs?}` → `{done, left}`: the dirty trees are put now (at most
/// `budgetMs`, default 5000; it goes on in the background).
pub(crate) fn flush_call(core: &Arc<Core>, p: &Value) -> SvcResult {
    let ms = clamp_int(p, "budgetMs", 0, 60_000, 5000);
    let budget = Duration::from_millis(u64::try_from(ms).unwrap_or(5000));
    let done = run_bounded(core, Mode::Flush, budget);
    let web = web_of(core);
    let st = lock(&web.st);
    let left = st.runs.values().filter(|r| r.dirty()).count();
    Ok(json!({"done": done && left == 0, "left": left}))
}

/// `sync.web.proof {machineId, nonce, proof}` → `{ok, kid}`: the door's enrolment check that a
/// browser holds the sync key (local callers only; the door refuses it from `/ws`).
pub(crate) fn proof(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    if !caller.local || !caller.client.is_empty() {
        let msg = "only this computer's front door may check a browser";
        return Err(SvcError::new("E_FORBIDDEN", msg));
    }
    let machine = req_str(p, "machineId")?;
    if !valid_web_id(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let nonce = req_str(p, "nonce")?;
    if nonce.len() != 32 || !nonce.bytes().all(is_lower_hex) {
        return Err(SvcError::bad_param("nonce"));
    }
    let given = req_str(p, "proof")?;
    let key = syncstore::key(core)?;
    let ok = proof_ok(&key, nonce, machine, given);
    Ok(json!({"ok": ok, "kid": key.kid_hex()}))
}

/// The proof equals `vault_tag("web-enroll\n"+nonce+"\n"+machineId)` (constant time).
fn proof_ok(key: &SyncKey, nonce: &str, machine: &str, given: &str) -> bool {
    let want = key.vault_tag(&enroll_label(nonce, machine));
    let (a, b) = (want.as_bytes(), given.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn status_value(st: &State) -> Value {
    let f = &st.file;
    let state = if !f.on {
        "off"
    } else if st.status.state.is_empty() {
        "ok"
    } else {
        st.status.state
    };
    let mut projects = Vec::new();
    let (mut used, mut files) = (0u64, 0u64);
    for (key, t) in &f.trees {
        used += t.bytes + 10 * t.root_bytes;
        files += t.kept;
        let mut p = json!({
            "key": key, "name": t.name, "top": t.top, "ws": t.ws, "state": t.state,
            "files": t.files, "kept": t.kept, "bytes": t.bytes, "at": t.at, "changed": t.changed,
        });
        if let Some(why) = &t.why {
            set_field(&mut p, "why", json!(why));
        }
        projects.push(p);
    }
    used += 10 * f.idx.bytes;
    let mut edits = Vec::new();
    let mut pending = 0usize;
    for (tag, e) in &f.edits {
        let waiting = e.files.iter().filter(|x| x.how == "waiting").count();
        pending += match e.state.as_str() {
            "unreadable" => 1,
            _ => waiting,
        };
        let list: Vec<Value> = e.files.iter().map(ack_file_value).collect();
        edits.push(json!({
            "tag": tag, "browser": {"machine": e.browser, "name": e.name},
            "project": {"name": e.project, "top": e.top}, "seq": e.seq, "state": e.state,
            "files": list, "at": e.at,
        }));
    }
    let limit = st.limit;
    let mut v = json!({
        "on": f.on, "state": state, "budget": {"limit": limit, "used": used, "files": files},
        "projects": projects, "edits": edits, "pending": pending,
    });
    if !st.status.detail.is_empty() && f.on {
        set_field(&mut v, "detail", json!(st.status.detail));
    }
    v
}

fn ack_file_value(f: &AckFile) -> Value {
    serde_json::to_value(f).unwrap_or_else(|_| json!({}))
}

fn emit_changed(core: &Core) {
    core.emit_all("sync.web.changed", json!({}));
}

/// `keep` ms after `t` (both ms) has passed at `ms`.
fn past(t: u64, keep: u64, ms: u64) -> bool {
    ms >= t.saturating_add(keep)
}

/// How long ago `t` was at `now`.
fn since(t: Instant, now: Instant) -> Duration {
    now.saturating_duration_since(t)
}

// ---- hooks -------------------------------------------------------------------------------------

/// File or editor activity in `w` (syncauto): its checkouts' trees get dirty.
pub(crate) fn on_activity(core: &Core, w: &Workspace) {
    let Some(web) = find(core) else {
        return;
    };
    let now = Instant::now();
    let mut st = lock(&web.st);
    if !st.file.on {
        return;
    }
    let hits: Vec<String> = st
        .file
        .trees
        .iter()
        .filter(|(_, t)| touches(t, w))
        .map(|(k, _)| k.clone())
        .collect();
    for key in hits {
        st.runs.entry(key).or_default().touch(now);
    }
}

fn touches(t: &TreeRec, w: &Workspace) -> bool {
    if t.ws == w.ws {
        return true;
    }
    let top = Path::new(&t.top);
    w.roots
        .iter()
        .any(|r| path_starts_with(r, top) || path_starts_with(top, r))
}

/// A checkout's HEAD or branch moved (syncmirror): its tree is put within 10 s.
pub(crate) fn note_head(core: &Core, top: &str) {
    let Some(web) = find(core) else {
        return;
    };
    let now = Instant::now();
    let mut st = lock(&web.st);
    if !st.file.on {
        return;
    }
    let hits: Vec<String> = st
        .file
        .trees
        .iter()
        .filter(|(_, t)| t.top == top)
        .map(|(k, _)| k.clone())
        .collect();
    for key in hits {
        st.runs.entry(key).or_default().fast = Some(now);
    }
}

/// After a fetch of Upload/Get (syncstore): the first one after start looks for edits.
pub(crate) fn after_fetch(core: &Core) {
    let Some(web) = find(core) else {
        return;
    };
    {
        let mut st = lock(&web.st);
        if st.fetched || !st.file.on {
            return;
        }
        st.fetched = true;
        st.edits_due = true;
        st.wake = true;
    }
    web.wake.notify_all();
}

/// `{"op":"sync.vault", gen?, tag?, dev?}` from the engine: a new vault generation, or a ref a
/// browser (any device that is not a computer's) wrote, brings a look for edits.
pub(crate) fn on_vault(core: &Arc<Core>, msg: &Value) {
    let Some(web) = find(core) else {
        return;
    };
    let due = {
        let mut st = lock(&web.st);
        if !st.file.on {
            return;
        }
        let mut due = false;
        if let Some(generation) = msg.get("gen").and_then(Value::as_u64) {
            if st.vault_gen != Some(generation) {
                st.vault_gen = Some(generation);
                due = true;
            }
        }
        // A browser's write (also one of a device it had before), or one of a device that is not
        // a computer's: a browser not in `GET /devices` yet, or one this computer never saw.
        let dev = str_of(msg, "dev");
        let had = |b: &BrowserRec| b.dev == dev || b.old.iter().any(|o| o == dev);
        let known = st.file.browsers.values().any(had);
        let other = !st.computers.is_empty() && !st.computers.contains(dev);
        if !dev.is_empty() && (known || other) {
            due = true;
        }
        if due {
            st.edits_due = true;
            st.wake = true;
        }
        due
    };
    if due {
        web.wake.notify_all();
    }
}

/// Before the sync key is rotated (syncstore::rotate_key): every pending edit is applied, with
/// copies for anything that is not clean (at most 60 s). What is left stays in the browsers.
pub(crate) fn before_reset(core: &Arc<Core>) {
    let web = web_of(core);
    let on = {
        let mut st = lock(&web.st);
        load(core, &mut st);
        st.file.on || st.file.off_at.is_some()
    };
    if on {
        run_bounded(core, Mode::Reset, RESET_APPLY);
    }
}

/// App quit: the dirty trees are put (the last manifest reused), waiting at most `budget`.
pub(crate) fn flush(core: &Arc<Core>, budget: Duration) {
    if core.is_stopping() {
        return;
    }
    run_bounded(core, Mode::Flush, budget);
}

/// A pass in a thread of its own, waited for at most `budget`; true when it finished. The
/// worker's pass (a long upload) stops at its next check meanwhile, so this one gets the gate.
fn run_bounded(core: &Arc<Core>, mode: Mode, budget: Duration) -> bool {
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let target = Arc::clone(core);
    let web = web_of(core);
    let shared = Arc::clone(&web);
    let deadline = Instant::now() + budget;
    web.urgent.fetch_add(1, Ordering::SeqCst);
    let spawned = std::thread::Builder::new()
        .name("sync-web-now".to_string())
        .spawn(move || {
            tick(&target, &shared, mode, Some(deadline));
            shared.urgent.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
    if spawned.is_err() {
        web.urgent.fetch_sub(1, Ordering::SeqCst);
        return false;
    }
    rx.recv_timeout(budget).is_ok()
}

/// Starts the thread `sync-web` once.
pub(crate) fn start(core: &Arc<Core>) {
    let web = web_of(core);
    {
        let mut st = lock(&web.st);
        if st.started {
            return;
        }
        st.started = true;
        let now = Instant::now();
        let jitter = random_bytes::<1>().map_or(0, |b| u64::from(b[0]) % (SEED_JITTER_S + 1));
        st.seed_at = Some(now + FIRST_LOOK + Duration::from_secs(jitter));
        st.slow_at = Some(now);
    }
    let weak = Arc::downgrade(core);
    let shared = Arc::clone(&web);
    let spawned = std::thread::Builder::new()
        .name("sync-web".to_string())
        .spawn(move || worker(&weak, &shared));
    if let Err(e) = spawned {
        lock(&web.st).started = false;
        core.log(&format!("web: could not start: {e}"));
    }
}

// ---- the worker --------------------------------------------------------------------------------

fn worker(weak: &Weak<Core>, web: &Web) {
    let begun = Instant::now();
    let mut last: Option<Instant> = None;
    loop {
        let woke = wait_slice(web);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        let due = last.is_none_or(|t| t.elapsed() >= TICK);
        if woke || (due && begun.elapsed() >= FIRST_LOOK) {
            last = Some(Instant::now());
            tick(&core, web, Mode::Normal, None);
        }
    }
}

/// Sleeps up to a second, or until woken; true when woken.
fn wait_slice(web: &Web) -> bool {
    let mut st = lock(&web.st);
    if !st.wake {
        let waited = web.wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    std::mem::take(&mut st.wake)
}

/// One look: the gates (nothing due → no relay call), then a pass.
fn tick(core: &Arc<Core>, web: &Web, mode: Mode, deadline: Option<Instant>) {
    let mut work = lock(&web.gate);
    let now = Instant::now();
    let go = {
        let mut st = lock(&web.st);
        load(core, &mut st);
        let halted = st.halt.is_some_and(|t| now < t) && mode == Mode::Normal;
        let active = st.file.on || st.file.off_at.is_some() || !st.file.gone.is_empty();
        active && !halted && (mode != Mode::Normal || anything_due(&st, now))
    };
    if !go {
        return;
    }
    let net = syncnet::net_state(core);
    if net.state != "ok" {
        let (state, detail) = match net.state.as_str() {
            "old" => ("old", OLD),
            "unreachable" => ("error", "your server cannot be reached"),
            _ => ("error", "this computer has no server for Upload/Get"),
        };
        set_status(core, web, state, detail);
        return;
    }
    let Some(key) = key_for(core, web, now) else {
        set_status(core, web, "nokey", NO_KEY);
        return;
    };
    let machine = match core.machine_id() {
        Ok(m) => m,
        Err(e) => {
            set_status(core, web, "error", &e.message);
            return;
        }
    };
    let vault = Relay {
        core,
        key: Arc::clone(&key),
    };
    // A normal pass stops after 5 minutes: a long upload goes on in the next pass, so the edits
    // and the index are not held up meanwhile.
    let deadline = match (mode, deadline) {
        (Mode::Normal, None) => Some(Instant::now() + PASS_MAX),
        _ => deadline,
    };
    let cx = Ctx {
        core,
        web,
        vault: &vault,
        key: &key,
        machine: &machine,
        chunk: net.limits.obj.saturating_sub(1024).max(1),
        have_max: usize::try_from(net.limits.have).unwrap_or(1024).max(1),
        mode,
        deadline,
    };
    let result = run_pass(&cx, &mut work);
    settle(core, web, result);
}

/// Something asks for a pass now.
fn anything_due(st: &State, now: Instant) -> bool {
    let f = &st.file;
    let ms = now_ms();
    if f.gone.iter().any(|g| g.next <= ms) {
        return true;
    }
    if !f.on {
        let expired = f.off_at.is_some_and(|t| past(t, OFF_KEEP_MS, ms));
        return f.off_at.is_some() && (!f.off_done || expired);
    }
    if st.edits_due || st.edits_at.is_none_or(|t| since(t, now) >= EDITS_EVERY) {
        return true;
    }
    if f.idx.ver == 0 || st.idx_due.is_some_and(|t| now >= t) {
        return true;
    }
    if st.slow_at.is_none_or(|t| since(t, now) >= SLOW_PASS) {
        return true;
    }
    let seeding = seeding(st, now);
    f.trees.iter().any(|(k, t)| {
        let run = st.runs.get(k).copied().unwrap_or_default();
        let seed = is_seed(t);
        (!seed || seeding) && run.due(now, seed)
    })
}

/// The first seed has started and the last build is 2 s ago.
fn seeding(st: &State, now: Instant) -> bool {
    let started = st.seed_at.is_none_or(|t| now >= t);
    started && st.built_at.is_none_or(|t| since(t, now) >= BUILD_GAP)
}

fn is_seed(t: &TreeRec) -> bool {
    t.ver == 0 && t.state == "new"
}

/// The loaded key; without one the keychain is asked at most every 10 minutes.
fn key_for(core: &Core, web: &Web, now: Instant) -> Option<Arc<SyncKey>> {
    if let Some(key) = syncstore::loaded_key(core) {
        return Some(key);
    }
    {
        let mut st = lock(&web.st);
        if st.key_try.is_some_and(|t| since(t, now) < KEY_RETRY) {
            return None;
        }
        st.key_try = Some(now);
    }
    syncstore::key(core).ok()
}

/// After a pass: an error with the relay leaves it alone a while.
fn settle(core: &Core, web: &Web, result: Result<(), SvcError>) {
    let mut st = lock(&web.st);
    let Err(e) = result else {
        st.offline = 0;
        st.halt = None;
        status_to(core, &mut st, "ok", "");
        return;
    };
    let (state, wait) = halt_for(e.code, st.offline);
    if let Some(wait) = wait {
        st.halt = Some(Instant::now() + wait);
        if e.code == "E_SYNC_OFFLINE" {
            st.offline += 1;
        }
    }
    let detail = if e.code == "E_TOOMANY" {
        TOO_MANY.to_string()
    } else {
        e.message
    };
    status_to(core, &mut st, state, &detail);
}

/// The state after an error, and how long the relay is left alone (None: not the relay's).
fn halt_for(code: &str, offline: u32) -> (&'static str, Option<Duration>) {
    let mins = |m: u64| Some(Duration::from_secs(m * 60));
    match code {
        "E_RELAY_OLD" => ("old", mins(60)),
        "E_SYNC_OFFLINE" if offline == 0 => ("error", mins(1)),
        "E_SYNC_OFFLINE" => ("error", mins(5)),
        "E_SYNC_NOSERVER" => ("error", mins(5)),
        "E_SYNC_FULL" => ("full", mins(15)),
        "E_SYNC_NOKEY" => ("nokey", mins(10)),
        "E_TOOMANY" => ("error", mins(15)),
        _ => ("error", None),
    }
}

/// The relay as a whole cannot be used now (the pass stops).
fn relay_wide(e: &SvcError) -> bool {
    halt_for(e.code, 0).1.is_some()
}

fn set_status(core: &Core, web: &Web, state: &'static str, detail: &str) {
    status_to(core, &mut lock(&web.st), state, detail);
}

/// Sets the state; a change is logged and announced.
fn status_to(core: &Core, st: &mut State, state: &'static str, detail: &str) {
    if st.status.state == state && st.status.detail == detail {
        return;
    }
    st.status = Status {
        state,
        detail: detail.to_string(),
    };
    if detail.is_empty() {
        core.log(&format!("web: {state}"));
    } else {
        core.log(&format!("web: {state}: {detail}"));
    }
    emit_changed(core);
}

// ---- a pass ------------------------------------------------------------------------------------

/// What a pass works with.
struct Ctx<'a> {
    core: &'a Arc<Core>,
    web: &'a Web,
    vault: &'a dyn Vault,
    key: &'a SyncKey,
    machine: &'a str,
    /// The chunk size of every object this computer writes (`limits.obj - 1024`).
    chunk: u64,
    have_max: usize,
    mode: Mode,
    deadline: Option<Instant>,
}

impl Ctx<'_> {
    /// The pass must stop (quit, the time given is over, or a flush or reset waits).
    fn late(&self) -> bool {
        let urgent = self.mode == Mode::Normal && self.web.urgent.load(Ordering::SeqCst) > 0;
        urgent || self.core.is_stopping() || self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// At most 20 vault writes a minute (flush and reset are not counted out).
    fn spend(&self, n: usize) -> bool {
        let now = Instant::now();
        let mut st = lock(&self.web.st);
        let minute = Duration::from_secs(60);
        while st.writes.front().is_some_and(|t| since(*t, now) >= minute) {
            st.writes.pop_front();
        }
        if self.mode == Mode::Normal && st.writes.len() + n > WRITES_PER_MIN {
            return false;
        }
        for _ in 0..n {
            st.writes.push_back(now);
        }
        true
    }
}

/// One pass: the key and machine check, `GET /vault` (relay 1.4), the edits, the trees, the
/// index, the deletions. Err: the relay cannot be used now.
fn run_pass(cx: &Ctx, work: &mut Work) -> Result<(), SvcError> {
    rebase(cx, work);
    // The edits flag is taken before the listing (a push while it is read brings another pass),
    // and given back when this pass does not look for edits.
    let flagged = std::mem::take(&mut lock(&cx.web.st).edits_due);
    let give_back = || {
        lock(&cx.web.st).edits_due |= flagged;
    };
    let listing = match cx.vault.listing() {
        Ok(l) => l,
        Err(e) => {
            give_back();
            return Err(e);
        }
    };
    if !listing.web {
        give_back();
        return Err(SvcError::new("E_RELAY_OLD", OLD));
    }
    note_peers(cx, &listing);
    let (on, off) = {
        let st = lock(&cx.web.st);
        (st.file.on, st.file.off_at.is_some())
    };
    if !on {
        give_back();
        if off {
            off_pass(cx, work, &listing)?;
        }
        return drop_gone(cx, DROPS_PER_PASS);
    }
    if cx.mode == Mode::Flush {
        give_back();
    } else {
        edits_pass(cx, &listing, cx.mode == Mode::Reset, flagged)?;
    }
    if cx.mode == Mode::Reset {
        return idx_pass(cx, &listing);
    }
    let trees = trees_pass(cx, work, &listing);
    if let Err(e) = &trees {
        if !matches!(e.code, "E_SYNC_FULL" | "E_TOOMANY") {
            return trees;
        }
    }
    idx_pass(cx, &listing)?;
    if cx.mode == Mode::Normal {
        drop_gone(cx, DROPS_PER_PASS)?;
        drop_lost_peers(cx, &listing)?;
    }
    trees
}

/// Another key or machine id: the refs made with the old one are deleted, the copy starts over.
fn rebase(cx: &Ctx, work: &mut Work) {
    let kid = cx.key.kid_hex();
    {
        let mut st = lock(&cx.web.st);
        let f = &mut st.file;
        if f.kid == kid && f.machine == cx.machine {
            return;
        }
        retire_all(f);
        carry(f, now_ms());
        f.kid = kid;
        f.machine = cx.machine.to_string();
        st.runs.clear();
        st.strays.clear();
        st.looked.clear();
        save(cx.core, &st.file);
    }
    work.caches.clear();
    let _ = std::fs::remove_dir_all(cache_dir(cx.core));
}

/// Every tree and the index are to be deleted.
fn retire_all(f: &mut WebFile) {
    let trees = std::mem::take(&mut f.trees);
    for t in trees.into_values() {
        add_gone(f, t.tag, t.ver);
    }
    let idx = std::mem::take(&mut f.idx);
    add_gone(f, idx.tag, idx.ver);
}

/// The edits applied with the old key are kept 30 days (at most 32): the browsers send again
/// what is left after a key rotation, under new tags, and what this computer applied stays.
fn carry(f: &mut WebFile, ms: u64) {
    let edits: Vec<EditRec> = f.edits.values().cloned().collect();
    carry_these(&mut f.carried, edits, ms);
}

/// Keeps what was applied of these edits (the ones with a final how and marks) in `list`: once
/// each, 30 days, at most 32, the oldest first.
fn carry_these(list: &mut Vec<EditRec>, edits: Vec<EditRec>, ms: u64) {
    let done = |f: &AckFile| !matches!(f.how.as_str(), "" | "waiting");
    for e in edits {
        if e.files.iter().any(done) && !e.marks.is_empty() && !list.contains(&e) {
            list.push(e);
        }
    }
    list.retain(|e| !past(e.at, ACK_KEEP_MS, ms));
    list.sort_by_key(|e| e.at);
    let extra = list.len().saturating_sub(ACKS_MAX);
    list.drain(..extra);
}

fn add_gone(f: &mut WebFile, tag: String, ver: u64) {
    if tag.is_empty() || ver == 0 {
        return;
    }
    if let Some(g) = f.gone.iter_mut().find(|g| g.tag == tag) {
        g.ver = g.ver.max(ver);
        return;
    }
    f.gone.push(Gone {
        tag,
        ver,
        ..Gone::default()
    });
}

/// Deletes refs that are to go (at most `limit`); a failed deletion waits 60 s, doubling up to
/// 30 minutes. A tag that is in use again (a tree or the index put since) is not deleted: the
/// delete would take the version just put.
fn drop_gone(cx: &Ctx, limit: usize) -> Result<(), SvcError> {
    let ms = now_ms();
    let todo: Vec<Gone> = {
        let mut st = lock(&cx.web.st);
        let f = &mut st.file;
        let live: HashSet<String> = f
            .trees
            .values()
            .map(|t| (&t.tag, t.ver))
            .chain([(&f.idx.tag, f.idx.ver)])
            .filter(|(_, ver)| *ver > 0)
            .map(|(tag, _)| tag.clone())
            .collect();
        let before = f.gone.len();
        f.gone.retain(|g| !live.contains(&g.tag));
        if f.gone.len() != before {
            save(cx.core, f);
        }
        let due = f.gone.iter().filter(|g| g.next <= ms);
        due.take(limit).cloned().collect()
    };
    for g in todo {
        if !cx.spend(1) {
            return Ok(());
        }
        let done = match delete_ref(cx.vault, &g.tag, g.ver) {
            Ok(()) => true,
            Err(e) if relay_wide(&e) => return Err(e),
            Err(_) => false,
        };
        let mut st = lock(&cx.web.st);
        let gone = &mut st.file.gone;
        if done {
            gone.retain(|x| x.tag != g.tag);
        } else if let Some(x) = gone.iter_mut().find(|x| x.tag == g.tag) {
            x.tries += 1;
            x.next = ms + (DROP_RETRY_MS << x.tries.min(5)).min(DROP_RETRY_MAX_MS);
        }
        save(cx.core, &st.file);
    }
    Ok(())
}

/// Deletes one ref (E_STALE: the relay's version, at most 3 tries); one that is gone already
/// counts as deleted.
fn delete_ref(vault: &dyn Vault, tag: &str, ver: u64) -> Result<(), SvcError> {
    let mut expect = ver;
    for _ in 0..3 {
        if expect == 0 {
            match vault.get(tag)? {
                Some(r) => expect = r.ver,
                None => return Ok(()),
            }
        }
        match vault.delete(tag, expect) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.code, "E_NOREF" | "E_NOTFOUND") => return Ok(()),
            Err(e) if e.code == "E_STALE" => expect = 0,
            Err(e) => return Err(e),
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

/// Server copy turned off: the pending edits are applied (up to 30 s), the trees go and the
/// index says `on:false`; 30 days later the index goes too.
fn off_pass(cx: &Ctx, work: &mut Work, listing: &VaultListing) -> Result<(), SvcError> {
    let (off_at, done) = {
        let st = lock(&cx.web.st);
        (st.file.off_at.unwrap_or(0), st.file.off_done)
    };
    if done {
        if now_ms() >= off_at.saturating_add(OFF_KEEP_MS) {
            let mut st = lock(&cx.web.st);
            let idx = std::mem::take(&mut st.file.idx);
            add_gone(&mut st.file, idx.tag, idx.ver);
            st.file.off_at = None;
            st.file.off_done = false;
            save(cx.core, &st.file);
        }
        return Ok(());
    }
    let local = Instant::now() + OFF_APPLY;
    let sub = Ctx {
        deadline: Some(cx.deadline.map_or(local, |d| d.min(local))),
        ..*cx
    };
    edits_pass(&sub, listing, true, false)?;
    {
        let mut st = lock(&cx.web.st);
        let trees = std::mem::take(&mut st.file.trees);
        for t in trees.into_values() {
            add_gone(&mut st.file, t.tag, t.ver);
        }
        st.runs.clear();
        // The index says `on:false` now (an index put before is not due again by itself).
        st.idx_due = Some(Instant::now());
        save(cx.core, &st.file);
    }
    work.caches.clear();
    let _ = std::fs::remove_dir_all(cache_dir(cx.core));
    idx_pass(cx, listing)?;
    let mut st = lock(&cx.web.st);
    st.file.off_done = st.file.idx.ver > 0 && !st.file.idx.on;
    save(cx.core, &st.file);
    Ok(())
}

/// The other computers `GET /vault` lists (their last sighting, for the 7-day cleanup), their
/// sync devices, and the vault generation seen (a push of the same one brings no new look).
fn note_peers(cx: &Ctx, listing: &VaultListing) {
    let ms = now_ms();
    let mut st = lock(&cx.web.st);
    st.vault_gen = Some(listing.gen);
    let devs = listing.machines.iter().map(|m| m.dev.clone());
    st.computers = devs.filter(|d| !d.is_empty()).collect();
    for m in &listing.machines {
        if m.machine_id != cx.machine && syncfmt::valid_machine(&m.machine_id) {
            st.file.peers.insert(m.machine_id.clone(), ms);
        }
    }
}

/// A computer missing from `GET /vault machines` for 7 days: its webidx and the trees it
/// lists are deleted.
fn drop_lost_peers(cx: &Ctx, listing: &VaultListing) -> Result<(), SvcError> {
    let ms = now_ms();
    let lost: Vec<String> = {
        let st = lock(&cx.web.st);
        let peers = &st.file.peers;
        let old = peers.iter().filter(|(_, t)| past(**t, MACHINE_GONE_MS, ms));
        old.map(|(m, _)| m.clone()).take(2).collect()
    };
    for machine in lost {
        if listing.machines.iter().any(|m| m.machine_id == machine) {
            continue;
        }
        let tag = cx.vault.tag(&idx_label(&machine));
        let mut doomed: Vec<(String, u64)> = Vec::new();
        if let Some(found) = cx.vault.get(&tag)? {
            let body = cx.vault.open(&tag, &found.body).ok();
            let value = body.and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            for p in value.iter().flat_map(|v| list_of(v, "projects")) {
                let t = str_of(p, "tag");
                if syncnet::valid_tag(t) {
                    doomed.push((t.to_string(), 0));
                }
            }
            doomed.push((tag.clone(), found.ver));
        }
        for (t, ver) in doomed {
            if let Err(e) = delete_ref(cx.vault, &t, ver) {
                if relay_wide(&e) {
                    return Err(e);
                }
            }
        }
        let mut st = lock(&cx.web.st);
        st.file.peers.remove(&machine);
        save(cx.core, &st.file);
        let msg = format!("web: removed the server copy of {machine} (gone 7 days)");
        cx.core.log(&msg);
    }
    Ok(())
}

fn list_of<'a>(v: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    v.get(key).and_then(Value::as_array).into_iter().flatten()
}

// ---- the budget --------------------------------------------------------------------------------

/// The room this computer has: `content` (what is left of its share of the vault for objects
/// after the history of the roots and the index) and `grow` (the vault is below 85%).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Room {
    content: u64,
    grow: bool,
}

fn room(cx: &Ctx, listing: &VaultListing) -> Result<Room, SvcError> {
    let cached = {
        let st = lock(&cx.web.st);
        st.usage.clone().filter(|(t, _)| t.elapsed() < USAGE_TTL)
    };
    let usage = match cached {
        Some((_, u)) => u,
        None => {
            let u = cx.vault.usage()?;
            lock(&cx.web.st).usage = Some((Instant::now(), u.clone()));
            u
        }
    };
    let present: HashSet<&str> = listing.refs.iter().map(|r| r.tag.as_str()).collect();
    let mut count = 0u64;
    let mut me = false;
    for m in &listing.machines {
        if present.contains(cx.vault.tag(&idx_label(&m.machine_id)).as_str()) {
            count += 1;
            me |= m.machine_id == cx.machine;
        }
    }
    if !me {
        count += 1;
    }
    let limit = budget_limit(&usage, count);
    let mut st = lock(&cx.web.st);
    st.limit = limit;
    let roots: u64 = st.file.trees.values().map(|t| t.root_bytes).sum();
    let history = 10 * (roots + st.file.idx.bytes);
    let vault = usage.get("vault");
    let num = |k: &str| vault.and_then(|v| v[k].as_u64()).unwrap_or(0);
    let (used, quota) = (num("used"), num("quota"));
    Ok(Room {
        content: limit.saturating_sub(history),
        grow: quota == 0 || used.saturating_mul(100) <= quota.saturating_mul(85),
    })
}

/// `floor(0.5 × usage.vault.quota / max(1, webidx refs present))`.
fn budget_limit(usage: &Value, indexes: u64) -> u64 {
    let quota = usage["vault"]["quota"].as_u64().unwrap_or(0);
    quota / 2 / indexes.max(1)
}

// ---- the trees ---------------------------------------------------------------------------------

/// The known repositories become trees (a repository that left them, or whose folder has been
/// gone 24 h, loses its tree), then the trees that are due are put: one build per look, every
/// dirty one in a flush.
fn trees_pass(cx: &Ctx, work: &mut Work, listing: &VaultListing) -> Result<(), SvcError> {
    sync_known(cx, work);
    let room = room(cx, listing)?;
    {
        let now = Instant::now();
        let mut st = lock(&cx.web.st);
        let slow = st.slow_at.is_none_or(|t| since(t, now) >= SLOW_PASS);
        if cx.mode == Mode::Normal && slow {
            st.slow_at = Some(now);
            let keys: Vec<String> = st.file.trees.keys().cloned().collect();
            for k in keys {
                st.runs.entry(k).or_default().slow = true;
            }
        }
    }
    let mut tried: HashSet<String> = HashSet::new();
    while !cx.late() {
        let Some(key) = next_due(cx, &tried) else {
            break;
        };
        tried.insert(key.clone());
        if !cx.spend(2) {
            break;
        }
        match put_tree(cx, work, &key, room) {
            Ok(()) => {}
            Err(e) if relay_wide(&e) => {
                tree_failed(cx, &key, &e, false);
                return Err(e);
            }
            // At quit a HEAD that moved is put after the next start: the tree keeps its state.
            Err(e) if cx.mode == Mode::Flush && e.code == "E_BUSY" => {
                let msg = format!("web: the copy of {key} waits: {}", e.message);
                cx.core.log(&msg);
            }
            Err(e) => tree_failed(cx, &key, &e, true),
        }
        if cx.mode == Mode::Normal {
            break;
        }
    }
    Ok(())
}

/// The tree to put next: a HEAD move or an applied edit first, then a dirty one, then a seed.
fn next_due(cx: &Ctx, tried: &HashSet<String>) -> Option<String> {
    let st = lock(&cx.web.st);
    let now = Instant::now();
    let seeding = seeding(&st, now);
    let mut best: Option<(u8, String)> = None;
    for (k, t) in &st.file.trees {
        if tried.contains(k) || t.gone_since.is_some() {
            continue;
        }
        let run = st.runs.get(k).copied().unwrap_or_default();
        let seed = is_seed(t);
        let prio = match cx.mode {
            Mode::Flush => (t.ver > 0 && run.dirty()).then_some(0),
            _ if seed && !seeding => None,
            _ if !run.due(now, seed) => None,
            _ if run.fast.is_some() => Some(0),
            _ if seed => Some(2),
            _ => Some(1),
        };
        if let Some(p) = prio {
            if best.as_ref().is_none_or(|(b, _)| p < *b) {
                best = Some((p, k.clone()));
            }
        }
    }
    best.map(|(_, k)| k)
}

fn sync_known(cx: &Ctx, work: &mut Work) {
    let known = syncstore::known_repos(cx.core);
    let ms = now_ms();
    let mut dropped: Vec<String> = Vec::new();
    {
        let mut st = lock(&cx.web.st);
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut changed = false;
        for e in known.iter().take(PROJECTS_MAX) {
            let key = syncgit::repo_key(Path::new(&e.common));
            if !seen.insert(key.clone()) {
                continue;
            }
            let here = Path::new(&e.top).is_dir();
            let tag = cx.vault.tag(&tree_label(cx.machine, &key));
            let t = st.file.trees.entry(key).or_insert_with(|| TreeRec {
                tag,
                state: "new".to_string(),
                ..TreeRec::default()
            });
            if t.top != e.top || t.ws != e.ws {
                t.top.clone_from(&e.top);
                t.ws.clone_from(&e.ws);
                t.name = folder_name(&e.top);
                changed = true;
            }
            if here {
                changed |= t.gone_since.take().is_some();
            } else if t.gone_since.is_none() {
                t.gone_since = Some(ms);
                changed = true;
            }
        }
        let doomed: Vec<String> = st
            .file
            .trees
            .iter()
            .filter(|(k, t)| {
                !seen.contains(*k) || t.gone_since.is_some_and(|g| past(g, FOLDER_GONE_MS, ms))
            })
            .map(|(k, _)| k.clone())
            .collect();
        for k in doomed {
            if let Some(t) = st.file.trees.remove(&k) {
                add_gone(&mut st.file, t.tag, t.ver);
            }
            st.runs.remove(&k);
            dropped.push(k);
            changed = true;
        }
        if changed {
            save(cx.core, &st.file);
            idx_soon(&mut st, IDX_DELAY);
        }
    }
    for k in dropped {
        work.caches.remove(&k);
        let _ = std::fs::remove_file(cache_path(cx.core, &k));
    }
}

fn folder_name(top: &str) -> String {
    let name = Path::new(top).file_name();
    let name = name.map_or_else(|| top.into(), |n| n.to_string_lossy());
    clean_text(&name, NAME_MAX)
}

/// The index is put within `delay` (an earlier time stays).
fn idx_soon(st: &mut State, delay: Duration) {
    let at = Instant::now() + delay;
    if st.idx_due.is_none_or(|t| at < t) {
        st.idx_due = Some(at);
    }
}

/// A tree that could not be put: its state says why, it is tried again in 15 minutes.
fn tree_failed(cx: &Ctx, key: &str, e: &SvcError, own: bool) {
    let mut st = lock(&cx.web.st);
    if own {
        if let Some(t) = st.file.trees.get_mut(key) {
            t.state = "error".to_string();
            t.why = Some(clean_text(&e.message, 200));
        }
        save(cx.core, &st.file);
        idx_soon(&mut st, IDX_DELAY);
    }
    st.runs.entry(key.to_string()).or_default().retry = Some(Instant::now() + ERROR_WAIT);
    drop(st);
    let msg = format!("web: the copy of {key} was not put: {}", e.message);
    cx.core.log(&msg);
}

/// What a build found besides the cache: the repository's identity.
struct Info {
    hash: String,
    tags: Vec<String>,
    remote: String,
    branch: Option<String>,
    head: Option<String>,
}

enum Built {
    Ready(Info),
    TooBig(&'static str),
}

/// Builds, plans and puts one tree.
fn put_tree(cx: &Ctx, work: &mut Work, key: &str, room: Room) -> Result<(), SvcError> {
    let begun = Instant::now();
    let rec = {
        let mut st = lock(&cx.web.st);
        st.built_at = Some(begun);
        st.file.trees.get(key).cloned()
    };
    let Some(rec) = rec else {
        return Ok(());
    };
    let mut cache = take_cache(cx.core, work, key);
    let built = build(cx, &rec, &mut cache);
    let info = match built {
        Ok(Built::Ready(info)) => info,
        Ok(Built::TooBig(why)) => {
            save_cache(cx.core, key, &cache);
            work.caches.insert(key.to_string(), cache);
            too_big(cx, key, why, begun);
            return Ok(());
        }
        Err(e) => {
            work.caches.insert(key.to_string(), cache);
            return Err(e);
        }
    };
    work.caches.insert(key.to_string(), cache);
    let kept_all = plan_all(cx, work, room);
    let Some(mut cache) = work.caches.remove(key) else {
        return Ok(());
    };
    let result = put_built(cx, key, &rec, &info, &mut cache, &kept_all, begun);
    save_cache(cx.core, key, &cache);
    work.caches.insert(key.to_string(), cache);
    result
}

/// `ls-tree` of a new HEAD (else the last manifest) and the working changes.
fn build(cx: &Ctx, rec: &TreeRec, cache: &mut TreeCache) -> Result<Built, SvcError> {
    let top = PathBuf::from(&rec.top);
    let loc = match git::repo_loc(&top) {
        RepoProbe::Repo(loc) => loc,
        RepoProbe::NotARepo => {
            let msg = "it is not a Git repository any more";
            return Err(SvcError::new("E_NOREPO", msg));
        }
        RepoProbe::Refused(line) => return Err(SvcError::new("E_GIT", line)),
    };
    let scan = syncgit::scan(&loc.top, "")?;
    let repo = syncgit::repo_from(cx.machine, &loc, &scan.info, Some(cx.key))?;
    let head = repo.head.clone().unwrap_or_default();
    if head != cache.head || (cache.files.is_empty() && !head.is_empty()) {
        // A HEAD found too big is not listed again (ls-tree reads the size of every blob).
        if !head.is_empty() && head == cache.big {
            return Ok(Built::TooBig(MANY_FILES));
        }
        if cx.mode == Mode::Flush {
            let msg = "its HEAD moved: the copy is put after the next start";
            return Err(SvcError::new("E_BUSY", msg));
        }
        if let Some(why) = read_head(&repo, cache)? {
            return Ok(Built::TooBig(why));
        }
    }
    if let Some(why) = read_overlay(&repo, &scan.entries, cache)? {
        return Ok(Built::TooBig(why));
    }
    let used: HashSet<&str> = cache
        .files
        .iter()
        .map(|f| f.2.as_str())
        .chain(cache.overlay.iter().filter_map(|o| o.oid.as_deref()))
        .collect();
    let sniffed = std::mem::take(&mut cache.sniffed);
    cache.sniffed = sniffed
        .into_iter()
        .filter(|(o, _)| used.contains(o.as_str()))
        .collect();
    let found = syncgit::remote_url(&repo.top, repo.branch.as_deref());
    let raw = found.ok().flatten();
    let remote = raw.as_deref().map(crate::syncmirror::catalog_remote);
    Ok(Built::Ready(Info {
        hash: repo.hash.clone(),
        tags: repo.tags.clone(),
        remote: remote.unwrap_or_default(),
        branch: repo.branch.clone(),
        head: repo.head.clone(),
    }))
}

/// The HEAD files with their natural flags (only new blobs are read). Some(why): too big.
fn read_head(repo: &RepoRef, cache: &mut TreeCache) -> Result<Option<&'static str>, SvcError> {
    let Some(head) = repo.head.clone() else {
        cache.head.clear();
        cache.tree.clear();
        cache.files.clear();
        return Ok(None);
    };
    let items = syncgit::ls_tree_long(&repo.top, &head)?;
    if items.len() > TREE_FILES_MAX {
        cache.big = head;
        return Ok(Some(MANY_FILES));
    }
    let tree = syncgit::rev_parse(&repo.top, &format!("{head}^{{tree}}"))?.unwrap_or_default();
    let blobs: Vec<String> = items
        .iter()
        .filter(|i| i.kind == "blob" && i.mode != "120000")
        .map(|i| i.path.clone())
        .collect();
    let lfs = syncgit::lfs_paths(&repo.top, &blobs)?;
    let mut need: BTreeMap<String, u64> = BTreeMap::new();
    for i in &items {
        let size = i.size.unwrap_or(0);
        let wanted = i.kind == "blob" && i.mode != "120000" && size <= KEEP_MAX;
        if wanted && !cache.sniffed.contains_key(&i.oid) && !lfs.contains(&i.path) {
            need.insert(i.oid.clone(), size);
        }
    }
    sniff(&repo.top, &need, &mut cache.sniffed)?;
    let mut files: Vec<MEntry> = items
        .iter()
        .map(|i| {
            let size = i.size.unwrap_or(0);
            let content = cache.sniffed.get(&i.oid).map(String::as_str);
            let flag = natural_flag(&i.mode, &i.path, size, lfs.contains(&i.path), content);
            let (path, mode, oid) = (i.path.clone(), i.mode.clone(), i.oid.clone());
            (path, mode, oid, size, flag.to_string())
        })
        .collect();
    files.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    files.dedup_by(|a, b| a.0 == b.0);
    cache.head = head;
    cache.tree = tree;
    cache.files = files;
    cache.big.clear();
    Ok(None)
}

/// The working changes as Upload sees them (`syncup::candidates`), hashed into the object
/// database so this computer always has their bases. Some(why): too many.
fn read_overlay(
    repo: &RepoRef,
    entries: &[crate::gitparse::Entry],
    cache: &mut TreeCache,
) -> Result<Option<&'static str>, SvcError> {
    let cands = match syncup::candidates(repo, entries, None, &HashSet::new()) {
        Ok(c) => c,
        Err(e) if e.code == "E_TOOBIG" => return Ok(Some("too many changed files")),
        Err(e) => return Err(e),
    };
    let mut puts: Vec<(String, String)> = Vec::new();
    let mut dels: Vec<String> = Vec::new();
    for c in &cands.list {
        match c.op {
            syncup::Op::Put => puts.push((c.rel.clone(), c.mode.clone())),
            syncup::Op::Delete => dels.push(c.rel.clone()),
            syncup::Op::Rename => {
                puts.push((c.rel.clone(), c.mode.clone()));
                if let Some(orig) = &c.orig {
                    dels.push(orig.clone());
                }
            }
        }
    }
    if puts.len() + dels.len() > OVERLAY_MAX {
        return Ok(Some("more than 5,000 changed files"));
    }
    let rels: Vec<String> = puts.iter().map(|(r, _)| r.clone()).collect();
    let oids = if rels.is_empty() {
        Vec::new()
    } else {
        syncgit::hash_paths(&repo.top, &rels, true)?
    };
    let sizes = syncgit::blob_sizes(&repo.top, &oids)?;
    let mut need: BTreeMap<String, u64> = BTreeMap::new();
    for oid in &oids {
        if let Some(size) = sizes.get(oid).copied().filter(|s| *s <= KEEP_MAX) {
            if !cache.sniffed.contains_key(oid) {
                need.insert(oid.clone(), size);
            }
        }
    }
    sniff(&repo.top, &need, &mut cache.sniffed)?;
    let mut overlay: Vec<OEntry> = Vec::new();
    for ((rel, mode), oid) in puts.iter().zip(&oids) {
        let size = sizes.get(oid).copied().unwrap_or(0);
        let content = cache.sniffed.get(oid).map(String::as_str);
        overlay.push(OEntry {
            path: rel.clone(),
            op: "put".to_string(),
            mode: Some(mode.clone()),
            oid: Some(oid.clone()),
            size: Some(size),
            flag: natural_flag(mode, rel, size, false, content).to_string(),
        });
    }
    for rel in dels {
        overlay.push(OEntry {
            path: rel,
            op: "delete".to_string(),
            ..OEntry::default()
        });
    }
    overlay.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    overlay.dedup_by(|a, b| a.path == b.path);
    cache.overlay = overlay;
    Ok(None)
}

/// Reads blobs (at most 8 MiB at once) and notes `k` or `binary` for each.
fn sniff(
    top: &Path,
    need: &BTreeMap<String, u64>,
    out: &mut BTreeMap<String, String>,
) -> Result<(), SvcError> {
    let list: Vec<(String, u64)> = need.iter().map(|(o, s)| (o.clone(), *s)).collect();
    for batch in batches(&list, READ_BATCH) {
        let oids: Vec<String> = batch.iter().map(|(o, _)| o.clone()).collect();
        let blobs = syncgit::read_blobs(top, &oids)?;
        for (oid, bytes) in blobs {
            out.insert(oid, content_flag(&bytes).to_string());
        }
    }
    Ok(())
}

/// Consecutive runs of `items` of at most `max` bytes (at least one item each).
fn batches(items: &[(String, u64)], max: u64) -> Vec<&[(String, u64)]> {
    let mut out = Vec::new();
    let (mut start, mut sum) = (0usize, 0u64);
    for (i, (_, size)) in items.iter().enumerate() {
        if i > start && sum + size > max {
            out.push(items.get(start..i).unwrap_or_default());
            start = i;
            sum = 0;
        }
        sum += size;
    }
    if start < items.len() {
        out.push(items.get(start..).unwrap_or_default());
    }
    out
}

/// `binary` when the first 8000 bytes have a NUL, else `k`.
fn content_flag(bytes: &[u8]) -> &'static str {
    let head = bytes.get(..SNIFF.min(bytes.len())).unwrap_or(bytes);
    if head.contains(&0) {
        "binary"
    } else {
        "k"
    }
}

/// The flag of a file before the budget: `k` = text that can be kept.
fn natural_flag(
    mode: &str,
    path: &str,
    size: u64,
    lfs: bool,
    content: Option<&str>,
) -> &'static str {
    if mode == "120000" {
        "link"
    } else if mode == "160000" {
        "module"
    } else if !syncfmt::valid_path(path) {
        "name"
    } else if syncup::is_secret(path) {
        "secret"
    } else if lfs {
        "lfs"
    } else if size > KEEP_MAX {
        "large"
    } else if content == Some("k") {
        "k"
    } else {
        "binary"
    }
}

/// The flag as written: a `k` file whose content is not kept is `quota`.
fn eff_flag(flag: &str, kept: bool) -> &str {
    if flag == "k" && !kept {
        "quota"
    } else {
        flag
    }
}

/// The tree's cache from memory, else from disk.
fn take_cache(core: &Core, work: &mut Work, key: &str) -> TreeCache {
    if let Some(c) = work.caches.remove(key) {
        return c;
    }
    match load_json(&cache_path(core, key)) {
        Ok(Some(v)) => serde_json::from_value(v).unwrap_or_default(),
        _ => TreeCache::default(),
    }
}

fn save_cache(core: &Core, key: &str, cache: &TreeCache) {
    let path = cache_path(core, key);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let bytes = serde_json::to_vec(cache).unwrap_or_default();
    if let Err(e) = atomic_write(&path, &bytes) {
        core.log(&format!("web: could not save {}: {e}", display(&path)));
    }
}

/// A tree over the caps: no tree on the relay, the index says `too-big`.
fn too_big(cx: &Ctx, key: &str, why: &'static str, begun: Instant) {
    let mut st = lock(&cx.web.st);
    let mut gone: Option<(String, u64)> = None;
    if let Some(t) = st.file.trees.get_mut(key) {
        if t.ver > 0 {
            gone = Some((t.tag.clone(), t.ver));
        }
        t.ver = 0;
        t.fp.clear();
        t.state = "too-big".to_string();
        t.why = Some(why.to_string());
        t.root_bytes = 0;
        t.bytes = 0;
        t.kept = 0;
    }
    if let Some((tag, ver)) = gone {
        add_gone(&mut st.file, tag, ver);
    }
    let run = st.runs.entry(key.to_string()).or_default();
    run.settled(begun, Instant::now());
    save(cx.core, &st.file);
    idx_soon(&mut st, IDX_DELAY);
}

// ---- what is kept ------------------------------------------------------------------------------

/// The content candidates of one tree: (1) its overlay's text, (2) the HEAD versions of the
/// overlay's paths, (3) the other HEAD text files, smallest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PlanTree {
    changed: u64,
    first: Vec<(String, u64)>,
    second: Vec<(String, u64)>,
    rest: Vec<(String, u64)>,
}

fn plan_input(changed: u64, cache: &TreeCache) -> PlanTree {
    let over: HashSet<&str> = cache.overlay.iter().map(|o| o.path.as_str()).collect();
    let mut p = PlanTree {
        changed,
        ..PlanTree::default()
    };
    for o in &cache.overlay {
        if let (Some(oid), Some(size), "k") = (&o.oid, o.size, o.flag.as_str()) {
            p.first.push((oid.clone(), size));
        }
    }
    for (path, _, oid, size, flag) in &cache.files {
        if flag != "k" {
            continue;
        }
        if over.contains(path.as_str()) {
            p.second.push((oid.clone(), *size));
        } else {
            p.rest.push((oid.clone(), *size));
        }
    }
    p.rest.sort_by_key(|(_, s)| *s);
    p
}

/// Chunks of a blob (an empty one has one).
fn chunks(size: u64, chunk: u64) -> u64 {
    size.div_ceil(chunk.max(1)).max(1)
}

/// What a kept blob costs: its bytes and 64 bytes per object.
fn cost(size: u64, chunk: u64) -> u64 {
    size + OBJ_OVERHEAD * chunks(size, chunk)
}

/// The oids kept: in the order of [`PlanTree`], projects newest `changed` first, within
/// `budget` and 50,000 objects. The last set stays while it is at most 10% over the budget (new
/// ones are added when they fit); `grow` false (the vault is above 85%) adds nothing new.
fn plan_kept(
    trees: &[PlanTree],
    prev: &HashSet<String>,
    budget: u64,
    grow: bool,
    chunk: u64,
) -> HashSet<String> {
    let mut order: Vec<&PlanTree> = trees.iter().collect();
    order.sort_by_key(|t| std::cmp::Reverse(t.changed));
    let mut items: Vec<(&str, u64)> = Vec::new();
    for t in &order {
        let pairs = t.first.iter().chain(&t.second);
        items.extend(pairs.map(|(o, s)| (o.as_str(), *s)));
    }
    for t in &order {
        items.extend(t.rest.iter().map(|(o, s)| (o.as_str(), *s)));
    }
    let mut unique: HashSet<&str> = HashSet::new();
    items.retain(|(o, _)| unique.insert(*o));
    let before: u64 = items
        .iter()
        .filter(|(o, _)| prev.contains(*o))
        .map(|(_, s)| cost(*s, chunk))
        .sum();
    let keep_prev = !prev.is_empty() && before <= budget.saturating_add(budget / 10);
    let mut kept: HashSet<String> = HashSet::new();
    let (mut used, mut objs) = (0u64, 0u64);
    if keep_prev {
        for (o, s) in items.iter().filter(|(o, _)| prev.contains(*o)) {
            kept.insert((*o).to_string());
            used += cost(*s, chunk);
            objs += chunks(*s, chunk);
        }
    }
    for (o, s) in &items {
        if kept.contains(*o) || !(grow || prev.contains(*o)) {
            continue;
        }
        let (c, n) = (cost(*s, chunk), chunks(*s, chunk));
        if used + c <= budget && objs + n <= KEPT_OBJS_MAX {
            kept.insert((*o).to_string());
            used += c;
            objs += n;
        }
    }
    kept
}

/// The plan over every tree of this computer (their caches are loaded for it).
fn plan_all(cx: &Ctx, work: &mut Work, room: Room) -> HashSet<String> {
    let trees: Vec<(String, u64)> = {
        let st = lock(&cx.web.st);
        let live = st.file.trees.iter().filter(|(_, t)| t.state != "too-big");
        live.map(|(k, t)| (k.clone(), t.changed)).collect()
    };
    let mut inputs = Vec::new();
    let mut prev: HashSet<String> = HashSet::new();
    for (key, changed) in &trees {
        let cache = take_cache(cx.core, work, key);
        prev.extend(cache.kept.iter().cloned());
        inputs.push(plan_input(*changed, &cache));
        work.caches.insert(key.clone(), cache);
    }
    plan_kept(&inputs, &prev, room.content, room.grow, cx.chunk)
}

// ---- putting a tree ----------------------------------------------------------------------------

/// The ids of a tree's objects and the stable pin sets they go into.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PinPlan {
    objs: Vec<String>,
    shards: Vec<Vec<String>>,
    rebuild: Vec<bool>,
    delta: Vec<Vec<String>>,
}

/// The stable pin set of an id (by its first hex digit: 0-1 … e-f).
fn shard_of(id: &str) -> usize {
    let digit = id.chars().next().and_then(|c| c.to_digit(16)).unwrap_or(0);
    usize::try_from(digit / 2).unwrap_or(0).min(SHARDS - 1)
}

/// `must` (manifest and overlay objects) and `over` (overlay content) go into `objs` first; the
/// base content ids into 8 stable pin sets, each rebuilt only when it never was, when more than
/// 20% of its ids are no longer kept, or 24 h after its last build when it changed. Base ids
/// that are in no pin set fill `objs` (≤ 256), then up to 4 delta sets; beyond that every
/// changed pin set is rebuilt now.
fn plan_pins(
    must: &[String],
    over: &[String],
    base: &BTreeSet<String>,
    old: &[Vec<String>],
    old_at: &[u64],
    now: u64,
) -> PinPlan {
    let mut by: Vec<Vec<String>> = vec![Vec::new(); SHARDS];
    for id in base {
        if let Some(s) = by.get_mut(shard_of(id)) {
            s.push(id.clone());
        }
    }
    let mut plan = PinPlan {
        shards: Vec::with_capacity(SHARDS),
        rebuild: vec![false; SHARDS],
        ..PinPlan::default()
    };
    for (s, cur) in by.iter().enumerate() {
        let prev = old.get(s).cloned().unwrap_or_default();
        let at = old_at.get(s).copied().unwrap_or(0);
        let now_set: HashSet<&String> = cur.iter().collect();
        let stale = prev.iter().filter(|id| !now_set.contains(id)).count();
        let same = stale == 0 && prev.len() == cur.len();
        let rebuild =
            !same && (at == 0 || prev.is_empty() || stale * 5 > prev.len() || now >= at + DAY_MS);
        if let Some(r) = plan.rebuild.get_mut(s) {
            *r = rebuild;
        }
        plan.shards.push(if rebuild { cur.clone() } else { prev });
    }
    let (mut objs, mut extra) = loose_ids(must, over, base, &plan.shards);
    if extra.len() > DELTA_MAX * DELTA_IDS {
        for (s, cur) in by.iter().enumerate() {
            if plan.shards.get(s) != Some(cur) {
                if let (Some(slot), Some(r)) = (plan.shards.get_mut(s), plan.rebuild.get_mut(s)) {
                    slot.clone_from(cur);
                    *r = true;
                }
            }
        }
        (objs, extra) = loose_ids(must, over, base, &plan.shards);
    }
    plan.objs = objs;
    plan.delta = extra.chunks(DELTA_IDS).map(<[String]>::to_vec).collect();
    plan
}

/// `objs` (≤ 256) and the ids left for delta sets.
fn loose_ids(
    must: &[String],
    over: &[String],
    base: &BTreeSet<String>,
    shards: &[Vec<String>],
) -> (Vec<String>, Vec<String>) {
    let pinned: HashSet<&String> = shards.iter().flatten().collect();
    let mut objs: Vec<String> = Vec::new();
    let mut taken: HashSet<&String> = HashSet::new();
    let mut extra: Vec<String> = Vec::new();
    let loose = base.iter().filter(|id| !pinned.contains(id));
    for id in must.iter().chain(over).chain(loose) {
        if !taken.insert(id) {
            continue;
        }
        if objs.len() < OBJS_MAX {
            objs.push(id.clone());
        } else {
            extra.push(id.clone());
        }
    }
    (objs, extra)
}

/// One planned object: its `o`, size and chunk index.
#[derive(Debug, Clone)]
struct Part {
    o: String,
    size: u64,
}

/// Puts the content, the pin sets and the root of a built tree.
#[allow(clippy::too_many_arguments)]
fn put_built(
    cx: &Ctx,
    key: &str,
    rec: &TreeRec,
    info: &Info,
    cache: &mut TreeCache,
    kept_all: &HashSet<String>,
    begun: Instant,
) -> Result<(), SvcError> {
    let key_of = |oid: &str| kept_all.contains(oid);
    let mut kept: BTreeSet<String> = BTreeSet::new();
    let (mut kept_files, mut bytes, mut partial) = (0u64, 0u64, false);
    let mut base_ids: BTreeSet<String> = BTreeSet::new();
    let mut over_ids: Vec<String> = Vec::new();
    let mut parts: HashMap<String, Part> = HashMap::new();
    let plan_of = |o: &str, size: u64, parts: &mut HashMap<String, Part>| -> Vec<String> {
        let plan = syncfmt::plan_blob(cx.key, o, size, cx.chunk);
        for id in &plan.ids {
            let part = Part {
                o: o.to_string(),
                size,
            };
            parts.insert(id.clone(), part);
        }
        plan.ids
    };
    for (_, _, oid, size, flag) in &cache.files {
        if flag != "k" {
            continue;
        }
        if key_of(oid.as_str()) {
            kept.insert(oid.clone());
            kept_files += 1;
            bytes += cost(*size, cx.chunk);
            base_ids.extend(plan_of(oid.as_str(), *size, &mut parts));
        } else {
            partial = true;
        }
    }
    for o in &cache.overlay {
        let (Some(oid), Some(size)) = (&o.oid, o.size) else {
            continue;
        };
        if o.flag != "k" {
            continue;
        }
        if key_of(oid.as_str()) {
            kept.insert(oid.clone());
            kept_files += 1;
            bytes += cost(size, cx.chunk);
            over_ids.extend(plan_of(oid.as_str(), size, &mut parts));
        } else {
            partial = true;
        }
    }
    let manifest = manifest_json(
        &info.hash,
        &cache.head,
        &cache.tree,
        cx.chunk,
        &cache.files,
        &key_of,
    );
    let m_o = format!("manifest:{}", hex(&sha256(manifest.as_bytes())));
    let m_size = manifest.len() as u64;
    let mut must = plan_of(&m_o, m_size, &mut parts);
    let rows = overlay_rows(&cache.overlay, &key_of);
    let (n, at) = {
        let mut st = lock(&cx.web.st);
        st.file.n += 1;
        (st.file.n, now_ms())
    };
    let state = if partial { "partial" } else { "ok" };
    let base = (m_o.as_str(), m_size, kept_files, bytes);
    let mut root = root_value(cx, key, rec, info, cache, base, (n, at));
    set_field(&mut root, "state", json!(state));
    if partial {
        set_field(&mut root, "why", json!("no room"));
    }
    let seal = |plain: &[u8]| cx.vault.seal(&rec.tag, plain);
    let (sealed, root, spill) = with_overlay(root, rows, &seal)?;
    let mut extra: HashMap<String, Vec<u8>> = HashMap::new();
    extra.insert(m_o.clone(), manifest.into_bytes());
    if let Some((o, text)) = spill {
        must.extend(plan_of(&o, text.len() as u64, &mut parts));
        extra.insert(o, text.into_bytes());
    }
    // The content first (the pin sets and the root need it on the relay).
    let mut todo: Vec<(String, u64)> = Vec::new();
    for id in must.iter().chain(&over_ids).chain(&base_ids) {
        if let Some(p) = parts.get(id) {
            if !cache.up.contains(&p.o) && !todo.iter().any(|(o, _)| *o == p.o) {
                todo.push((p.o.clone(), p.size));
            }
        }
    }
    if !upload(cx, &PathBuf::from(&rec.top), &todo, &extra, &mut cache.up)? {
        return Ok(());
    }
    let ms = now_ms();
    let old_at: Vec<u64> = rec.shards.iter().map(|s| s.at).collect();
    let pins = plan_pins(&must, &over_ids, &base_ids, &cache.shards, &old_at, ms);
    let mut shards = rec.shards.clone();
    shards.resize(SHARDS, Shard::default());
    cache.shards.resize(SHARDS, Vec::new());
    let top = PathBuf::from(&rec.top);
    let ctx_up = Upload {
        top: &top,
        parts: &parts,
        extra: &extra,
    };
    for s in 0..SHARDS {
        if !pins.rebuild.get(s).copied().unwrap_or(false) {
            continue;
        }
        let ids = pins.shards.get(s).cloned().unwrap_or_default();
        let id = if ids.is_empty() {
            String::new()
        } else {
            put_pin_set(cx, &ctx_up, &ids, &mut cache.up)?
        };
        if let (Some(slot), Some(c)) = (shards.get_mut(s), cache.shards.get_mut(s)) {
            *slot = Shard { id, at: ms };
            *c = ids;
        }
    }
    let mut delta_ids: Vec<String> = Vec::new();
    for set in &pins.delta {
        delta_ids.push(put_pin_set(cx, &ctx_up, set, &mut cache.up)?);
    }
    cache.delta.clone_from(&pins.delta);
    let mut pin_list: Vec<String> = shards
        .iter()
        .filter(|s| !s.id.is_empty())
        .map(|s| s.id.clone())
        .collect();
    pin_list.extend(delta_ids.iter().cloned());
    let fp = fingerprint(&root, &pins.objs, &pin_list);
    if fp == rec.fp && rec.ver > 0 {
        let mut st = lock(&cx.web.st);
        let run = st.runs.entry(key.to_string()).or_default();
        run.settled(begun, Instant::now());
        cache.kept = kept;
        return Ok(());
    }
    let ver = put_ref(
        cx,
        &ctx_up,
        &rec.tag,
        rec.ver,
        &sealed,
        &pins.objs,
        &pin_list,
        &mut cache.up,
    )?;
    cache.kept = kept;
    let mut st = lock(&cx.web.st);
    if let Some(t) = st.file.trees.get_mut(key) {
        t.ver = ver;
        t.n = n;
        t.fp = fp;
        t.at = at;
        t.changed = at;
        t.head.clone_from(&info.head);
        t.branch.clone_from(&info.branch);
        t.manifest = Some(ObjRef {
            o: m_o,
            size: m_size,
        });
        t.shards = shards;
        t.delta = delta_ids;
        t.files = cache.files.len() as u64;
        t.kept = kept_files;
        t.bytes = bytes;
        t.root_bytes = sealed.len() as u64;
        t.state = state.to_string();
        t.why = partial.then(|| "no room".to_string());
        t.remote.clone_from(&info.remote);
        t.tags.clone_from(&info.tags);
    }
    let run = st.runs.entry(key.to_string()).or_default();
    run.settled(begun, Instant::now());
    save(cx.core, &st.file);
    idx_soon(&mut st, IDX_DELAY);
    Ok(())
}

/// Where the bytes of a planned object come from.
struct Upload<'a> {
    top: &'a Path,
    parts: &'a HashMap<String, Part>,
    extra: &'a HashMap<String, Vec<u8>>,
}

/// Uploads the objects of `todo` (`o`, size) that the relay does not have (`have` first;
/// ≤ 150 KB/s in a normal pass). False: the pass ran out of time.
fn upload(
    cx: &Ctx,
    top: &Path,
    todo: &[(String, u64)],
    extra: &HashMap<String, Vec<u8>>,
    up: &mut BTreeSet<String>,
) -> Result<bool, SvcError> {
    let blobs: Vec<(String, u64)> = todo
        .iter()
        .filter(|(o, _)| !extra.contains_key(o))
        .cloned()
        .collect();
    let own: Vec<(&str, &[u8])> = todo
        .iter()
        .filter_map(|(o, _)| Some((o.as_str(), extra.get(o)?.as_slice())))
        .collect();
    if !send_all(cx, &own, up)? {
        return Ok(false);
    }
    for batch in batches(&blobs, READ_BATCH) {
        let oids: Vec<String> = batch.iter().map(|(o, _)| o.clone()).collect();
        let read = syncgit::read_blobs(top, &oids)?;
        let found: Vec<(&str, &[u8])> = oids
            .iter()
            .filter_map(|o| Some((o.as_str(), read.get(o)?.as_slice())))
            .collect();
        if !send_all(cx, &found, up)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Puts the chunks of these objects that the relay is missing: one `have` per `have_max` ids
/// for all of them, then the PUTs. False: the pass ran out of time.
fn send_all(
    cx: &Ctx,
    objects: &[(&str, &[u8])],
    up: &mut BTreeSet<String>,
) -> Result<bool, SvcError> {
    let mut ids: Vec<String> = Vec::new();
    for (o, bytes) in objects {
        let plan = syncfmt::plan_blob(cx.key, o, bytes.len() as u64, cx.chunk);
        ids.extend(plan.ids);
    }
    let mut missing: HashSet<String> = HashSet::new();
    for part in ids.chunks(cx.have_max) {
        missing.extend(cx.vault.have(part)?);
    }
    for (o, bytes) in objects {
        if !send(cx, o, bytes, &missing)? {
            return Ok(false);
        }
        up.insert(o.to_string());
    }
    Ok(true)
}

/// Seals and puts the chunks of one object that are `missing` on the relay. False: out of time.
fn send(cx: &Ctx, o: &str, bytes: &[u8], missing: &HashSet<String>) -> Result<bool, SvcError> {
    let plan = syncfmt::plan_blob(cx.key, o, bytes.len() as u64, cx.chunk);
    for (i, id) in plan.ids.iter().enumerate() {
        if !missing.contains(id) {
            continue;
        }
        if cx.late() {
            return Ok(false);
        }
        let i = u32::try_from(i).unwrap_or(u32::MAX);
        let raw = syncup::chunk_of(bytes, plan.chunk, i);
        let sealed = syncfmt::seal_chunk(cx.key, &plan, i, raw)
            .map_err(|e| SvcError::new("E_IO", format!("a copy could not be sealed: {e}")))?;
        cx.vault.put_obj(id, &sealed)?;
        if cx.mode == Mode::Normal {
            let ms = (sealed.len() as u64).saturating_mul(1000) / RATE;
            std::thread::sleep(Duration::from_millis(ms).max(PUT_GAP));
        }
    }
    Ok(true)
}

/// The objects behind `missing` ids are put again (they left the relay).
fn resend(
    cx: &Ctx,
    from: &Upload,
    missing: &[String],
    up: &mut BTreeSet<String>,
) -> Result<(), SvcError> {
    let mut todo: Vec<(String, u64)> = Vec::new();
    for id in missing {
        if let Some(p) = from.parts.get(id) {
            if !todo.iter().any(|(o, _)| *o == p.o) {
                up.remove(&p.o);
                todo.push((p.o.clone(), p.size));
            }
        }
    }
    upload(cx, from.top, &todo, from.extra, up).map(|_| ())
}

fn missing_of(e: &SvcError) -> Vec<String> {
    let list = e.data.as_ref().and_then(|d| d["missing"].as_array());
    let ids = list.into_iter().flatten().filter_map(Value::as_str);
    ids.map(str::to_string).collect()
}

/// `PUT /pins` (E_MISSING: the objects are put again, then once more).
fn put_pin_set(
    cx: &Ctx,
    from: &Upload,
    ids: &[String],
    up: &mut BTreeSet<String>,
) -> Result<String, SvcError> {
    match cx.vault.put_pins(ids) {
        Err(e) if e.code == "E_MISSING" => {
            resend(cx, from, &missing_of(&e), up)?;
            cx.vault.put_pins(ids)
        }
        other => other,
    }
}

/// `PUT` of a ref: E_STALE → the relay's version (at most 3 tries); E_MISSING → the objects
/// are put again, then once more.
#[allow(clippy::too_many_arguments)]
fn put_ref(
    cx: &Ctx,
    from: &Upload,
    tag: &str,
    expect: u64,
    sealed: &[u8],
    objs: &[String],
    pins: &[String],
    up: &mut BTreeSet<String>,
) -> Result<u64, SvcError> {
    let mut expect = expect;
    let mut resent = false;
    for _ in 0..3 {
        match cx.vault.put(tag, expect, sealed, objs, pins) {
            Ok(Ok(ver)) => return Ok(ver),
            Ok(Err(current)) => expect = current,
            Err(e) if e.code == "E_MISSING" && !resent => {
                resent = true;
                resend(cx, from, &missing_of(&e), up)?;
            }
            Err(e) => return Err(e),
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

/// The manifest object's exact text (no spaces, files sorted by path bytes).
fn manifest_json(
    hash: &str,
    commit: &str,
    tree: &str,
    chunk: u64,
    files: &[MEntry],
    kept: &dyn Fn(&str) -> bool,
) -> String {
    let mut out = format!(
        "{{\"v\":1,\"kind\":\"manifest\",\"hash\":{},\"commit\":{},\"tree\":{},\"chunk\":{chunk},\
         \"files\":[",
        js(hash),
        js(commit),
        js(tree)
    );
    for (i, (path, mode, oid, size, flag)) in files.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let flag = eff_flag(flag, kept(oid));
        let (p, m, o, f) = (js(path), js(mode), js(oid), js(flag));
        let row = format!("[{p},{m},{o},{size},{f}]");
        out.push_str(&row);
    }
    out.push_str("]}");
    out
}

fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

/// `[path, op, mode, oid, size, flag]` rows (null for what a delete has not).
fn overlay_rows(list: &[OEntry], kept: &dyn Fn(&str) -> bool) -> Vec<Value> {
    let row = |e: &OEntry| {
        let flag = match (e.op.as_str(), e.oid.as_deref()) {
            ("delete", _) | (_, None) => Value::Null,
            (_, Some(oid)) => json!(eff_flag(&e.flag, kept(oid))),
        };
        json!([e.path, e.op, e.mode, e.oid, e.size, flag])
    };
    list.iter().map(row).collect()
}

/// The root body without its overlay.
fn root_value(
    cx: &Ctx,
    key: &str,
    rec: &TreeRec,
    info: &Info,
    cache: &TreeCache,
    base: (&str, u64, u64, u64),
    stamp: (u64, u64),
) -> Value {
    let (o, size, kept, bytes) = base;
    let (n, at) = stamp;
    let name = machine_name(cx.core, cx.machine);
    json!({
        "v": 1, "kind": "tree", "n": n, "at": at, "changed": at,
        "machine": {"id": cx.machine, "name": name},
        "repo": {
            "name": rec.name, "hash": info.hash, "tags": info.tags, "remote": info.remote,
            "top": rec.top, "ws": rec.ws, "key": key,
        },
        "branch": info.branch, "head": info.head, "treeOid": cache.tree, "chunk": cx.chunk,
        "base": {"o": o, "size": size, "files": cache.files.len(), "kept": kept, "bytes": bytes},
    })
}

/// The sealed root with the overlay inline, or, when that is over 8 KiB, with the overlay in an
/// object `overlay:<sha256>` (returned with its text).
type Spill = Option<(String, String)>;

/// What a seal of the vault key gives.
type Sealed = Result<Vec<u8>, SvcError>;

fn with_overlay(
    root: Value,
    rows: Vec<Value>,
    seal: &dyn Fn(&[u8]) -> Sealed,
) -> Result<(Vec<u8>, Value, Spill), SvcError> {
    let mut inline = root.clone();
    set_field(&mut inline, "overlay", json!({"files": rows}));
    let sealed = seal(&json_bytes(&inline))?;
    if sealed.len() <= ROOT_TARGET {
        return Ok((sealed, inline, None));
    }
    let text = format!(
        "{{\"v\":1,\"kind\":\"overlay\",\"files\":{}}}",
        serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_string())
    );
    let o = format!("overlay:{}", hex(&sha256(text.as_bytes())));
    let mut spilled = root;
    set_field(&mut spilled, "overlay", json!({"o": o, "size": text.len()}));
    let sealed = seal(&json_bytes(&spilled))?;
    if sealed.len() > BODY_MAX {
        let msg = "the copy's root is larger than 64 KB";
        return Err(SvcError::new("E_TOOBIG", msg));
    }
    Ok((sealed, spilled, Some((o, text))))
}

/// The body's fingerprint without `at` and `n`, with the ref's objects and pin sets.
fn fingerprint(body: &Value, objs: &[String], pins: &[String]) -> String {
    let mut v = body.clone();
    if let Some(map) = v.as_object_mut() {
        map.remove("at");
        map.remove("n");
        map.remove("changed");
    }
    let mut text = json_bytes(&v);
    text.push(b'\n');
    text.extend_from_slice(objs.join(",").as_bytes());
    text.push(b'\n');
    text.extend_from_slice(pins.join(",").as_bytes());
    hex(&sha256(&text))
}

/// This computer's name (the engine's host name, else its machine id).
fn machine_name(core: &Core, machine: &str) -> String {
    let name = core.engine_host();
    clean_text(if name.is_empty() { machine } else { &name }, NAME_MAX)
}

// ---- the website's edits -----------------------------------------------------------------------

/// A `webedits` body as checked (C5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct EditBody {
    seq: u64,
    at: u64,
    machine: String,
    name: String,
    wt: String,
    branch: String,
    head: Option<String>,
    hash: String,
    tree: String,
    owner: String,
    ws: String,
    tags: Vec<String>,
    files: Vec<FileEntry>,
}

/// Where an edit applies here: the checkout and whether this computer owns the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    ws: String,
    top: String,
    key: String,
    name: String,
    owner: bool,
}

/// Who applies an edit (C6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Owner,
    Peer,
    Wait,
    Leave,
}

/// The owner applies; a linked peer only when the owner is offline or its index is missing,
/// off or does not list the tree (`force`: the key rotation applies what it can); otherwise
/// wait. Neither the owner nor linked: leave it.
fn who_applies(owner: bool, linked: bool, online: bool, has: bool, force: bool) -> Role {
    if owner {
        Role::Owner
    } else if !linked {
        Role::Leave
    } else if force || !online || !has {
        Role::Peer
    } else {
        Role::Wait
    }
}

/// The paths of an edit to apply now: a lower `seq` than the last applied is ignored, the same
/// one retries only the paths that were waiting.
fn edit_paths(
    seq: u64,
    last: Option<u64>,
    prev: Option<&EditRec>,
    paths: &[String],
) -> Option<Vec<String>> {
    match last {
        Some(l) if seq < l => None,
        Some(l) if seq == l => {
            let open = |p: &&String| {
                let found = prev.and_then(|e| e.files.iter().find(|f| f.path == **p));
                found.is_none_or(|f| f.how == "waiting")
            };
            Some(paths.iter().filter(open).cloned().collect())
        }
        _ => Some(paths.to_vec()),
    }
}

/// The ack word of an apply result (`applied` how or `skipped` reason): `(how, why)`.
fn how_of(list: &str, word: &str) -> (&'static str, Option<&'static str>) {
    match (list, word) {
        ("applied", "merge") => ("merged", None),
        ("applied", "copy") => ("copy", None),
        ("applied", _) => ("saved", None),
        ("skipped", "have") => ("same", None),
        ("skipped", "kept") => ("kept", None),
        ("skipped", "expired") => ("waiting", Some("missing")),
        ("skipped", w) if w.contains("sparse") => ("waiting", Some("sparse")),
        _ => ("waiting", Some("odd")),
    }
}

/// An edit that is not read again while its ref keeps its version.
fn finished(e: &EditRec) -> bool {
    matches!(e.state.as_str(), "applied" | "unreadable")
}

/// Done: no path is waiting.
fn all_done(files: &[AckFile]) -> bool {
    files.iter().all(|f| f.how != "waiting")
}

/// The oid an edit gives `path` (None: a delete, or not in it).
fn oid_in(body: &EditBody, path: &str) -> Option<String> {
    let found = body.files.iter().find(|f| f.path == path);
    found.and_then(|f| f.oid.clone())
}

/// What an edit says of `path` (op, mode, oid, base, orig); None: not in it.
fn entry_mark(body: &EditBody, path: &str) -> Option<String> {
    let f = body.files.iter().find(|f| f.path == path)?;
    let mode = f.mode.as_deref().unwrap_or_default();
    let oid = f.oid.as_deref().unwrap_or_default();
    let base = f.base.as_ref().map_or("", |b| b.oid.as_str());
    let orig = f.orig.as_deref().unwrap_or_default();
    Some(format!("{} {mode} {oid} {base} {orig}", f.op))
}

/// What a newer edit sends again just as this computer applied it from the one before (the same
/// entry, a final how): that outcome is kept, nothing is applied twice.
fn applied_before(prev: Option<&EditRec>, body: &EditBody) -> Vec<AckFile> {
    let Some(prev) = prev else {
        return Vec::new();
    };
    let again = |f: &&AckFile| {
        let mark = entry_mark(body, &f.path);
        let done = !matches!(f.how.as_str(), "" | "waiting");
        done && mark.is_some_and(|m| prev.marks.get(&f.path) == Some(&m))
    };
    prev.files.iter().filter(again).cloned().collect()
}

/// What a browser sends again just as this computer applied it with the key before the last
/// rotation (in checkout `top`): those outcomes, once per path, the newest first.
fn carried_again(list: &[EditRec], body: &EditBody, top: &str) -> Vec<AckFile> {
    let mut out: Vec<AckFile> = Vec::new();
    for e in list.iter().rev() {
        if e.browser != body.machine || e.top != top {
            continue;
        }
        for f in applied_before(Some(e), body) {
            if !out.iter().any(|x| x.path == f.path) {
                out.push(f);
            }
        }
    }
    out
}

fn waiting(path: &str, oid: Option<String>, why: &str) -> AckFile {
    AckFile {
        path: path.to_string(),
        how: "waiting".to_string(),
        oid,
        copy: None,
        why: Some(why.to_string()),
    }
}

/// Looks for the website's edits: the refs that browser devices wrote (when due: `flagged` by a
/// push before the listing was read, 10 minutes after the last look, or `force`).
fn edits_pass(
    cx: &Ctx,
    listing: &VaultListing,
    force: bool,
    flagged: bool,
) -> Result<(), SvcError> {
    let due = {
        let st = lock(&cx.web.st);
        let every = st.edits_at.is_none_or(|t| t.elapsed() >= EDITS_EVERY);
        force || flagged || every
    };
    if !due {
        return Ok(());
    }
    let result = edits_run(cx, listing, force);
    if let Err(e) = &result {
        // Looked for again after the pause a relay error brings, else in 10 minutes.
        let mut st = lock(&cx.web.st);
        st.edits_due |= relay_wide(e);
        st.edits_at = Some(Instant::now());
    }
    result
}

/// Reads and applies the edit refs of this pass (`edit_refs`), then forgets what is gone.
fn edits_run(cx: &Ctx, listing: &VaultListing, force: bool) -> Result<(), SvcError> {
    let devs = browsers(cx)?;
    let mut peers = Peers::default();
    // Turning off and the key rotation look at every edit (their time is bounded).
    let cap = if force { usize::MAX } else { EDITS_PER_PASS };
    let todo = edit_refs(&lock(&cx.web.st), listing, &devs, cap);
    for tag in &todo {
        if cx.late() {
            break;
        }
        let result = edit_one(cx, listing, &devs, tag, &mut peers);
        // Read at the version listed: a newer one counts as never read.
        let listed = listing.refs.iter().find(|r| r.tag == *tag);
        let look = (listed.map_or(0, |r| r.ver), Instant::now());
        lock(&cx.web.st).looked.insert(tag.clone(), look);
        match result {
            Ok(()) => {}
            Err(e) if relay_wide(&e) => return Err(e),
            Err(e) => {
                let msg = format!("web: an edit from the website waits: {}", e.message);
                cx.core.log(&msg);
            }
        }
    }
    let ms = now_ms();
    let present: HashSet<&str> = listing.refs.iter().map(|r| r.tag.as_str()).collect();
    let mut st = lock(&cx.web.st);
    st.edits_at = Some(Instant::now());
    st.strays.retain(|t, _| present.contains(t.as_str()));
    st.looked.retain(|t, _| present.contains(t.as_str()));
    if forget_edits(&mut st.file, &present, ms) {
        save(cx.core, &st.file);
    }
    Ok(())
}

/// Forgets the edits whose ref is gone (an applied one is shown a day first). What was applied
/// of them is carried 30 days (at most 32), as at a key rotation: a browser that never saw the
/// ack sends it again under the new key, and that outcome stays. True: something changed.
fn forget_edits(f: &mut WebFile, present: &HashSet<&str>, ms: u64) -> bool {
    let before = (f.edits.len(), f.carried.len());
    let mut left: Vec<EditRec> = Vec::new();
    f.edits.retain(|tag, e| {
        let recent = e.state == "applied" && !past(e.at, EDIT_SHOW_MS, ms);
        let keep = present.contains(tag.as_str()) || recent;
        if !keep {
            left.push(e.clone());
        }
        keep
    });
    carry_these(&mut f.carried, left, ms);
    (f.edits.len(), f.carried.len()) != before
}

/// The refs to read in a pass (at most `cap`): the edits of browser devices not finished at their
/// version, and the refs of devices never seen in `GET /devices` that are not a computer's: each
/// version read once, at most 4 new ones a pass. The refs never read at their version go first,
/// then the one read longest ago: refs that stay unfinished here (another computer's, orphans)
/// never take them all.
fn edit_refs(
    st: &State,
    listing: &VaultListing,
    devs: &HashMap<String, (String, String)>,
    cap: usize,
) -> Vec<String> {
    let devs_of = listing.machines.iter().map(|m| m.dev.as_str());
    let computers: HashSet<&str> = devs_of.collect();
    let mut fresh = STRAYS_PER_PASS;
    let mut out: Vec<(Option<Instant>, &str)> = Vec::new();
    for r in &listing.refs {
        let known = st.file.edits.get(&r.tag);
        if known.is_some_and(|e| e.ver == r.ver && finished(e)) {
            continue;
        }
        let seen = st.strays.get(&r.tag).filter(|s| s.0 == r.ver);
        let read = if devs.contains_key(&r.dev) {
            true
        } else if computers.contains(r.dev.as_str()) {
            false
        } else if let Some(&(_, edit)) = seen {
            edit
        } else if fresh > 0 {
            fresh -= 1;
            true
        } else {
            false
        };
        if read {
            // Read before at another version (a newer body): as if never read.
            let look = st.looked.get(&r.tag).filter(|l| l.0 == r.ver);
            out.push((look.map(|l| l.1), r.tag.as_str()));
        }
    }
    out.sort_by_key(|x| x.0);
    let picked = out.into_iter().take(cap);
    picked.map(|(_, tag)| tag.to_string()).collect()
}

/// The browser devices: dev id → (web machine id, name). `GET /devices` at most every 10
/// minutes; the browsers seen are remembered 90 days with the devices they had before (a removed
/// browser's edits still apply, also once it is set up again).
fn browsers(cx: &Ctx) -> Result<HashMap<String, (String, String)>, SvcError> {
    let cached = {
        let st = lock(&cx.web.st);
        let fresh = |d: &(Instant, Vec<Value>)| d.0.elapsed() < DEVICES_TTL;
        st.devices.clone().filter(fresh)
    };
    let fresh = cached.is_none();
    let list = match cached {
        Some((_, list)) => list,
        None => {
            let list = cx.vault.devices()?;
            lock(&cx.web.st).devices = Some((Instant::now(), list.clone()));
            list
        }
    };
    let ms = now_ms();
    let mut st = lock(&cx.web.st);
    if fresh {
        for d in &list {
            let (id, machine) = (str_of(d, "id"), str_of(d, "machineId"));
            if str_of(d, "kind") != "browser" || id.is_empty() || !valid_web_id(machine) {
                continue;
            }
            let dev: String = id.chars().take(64).collect();
            let rec = st.file.browsers.entry(machine.to_string()).or_default();
            // Set up again (a new device): the one before is kept, its edits still apply.
            let before = std::mem::replace(&mut rec.dev, dev);
            if !before.is_empty() && before != rec.dev {
                rec.old.retain(|o| *o != before);
                rec.old.push(before);
                let extra = rec.old.len().saturating_sub(OLD_DEVS_MAX);
                rec.old.drain(..extra);
            }
            rec.name = clean_text(str_of(d, "name"), NAME_MAX);
            rec.seen = ms;
        }
        let known = &mut st.file.browsers;
        known.retain(|_, b| !past(b.seen, BROWSER_KEEP_MS, ms));
        save(cx.core, &st.file);
    }
    let mut out = HashMap::new();
    for (m, b) in &st.file.browsers {
        for old in &b.old {
            out.insert(old.clone(), (m.clone(), b.name.clone()));
        }
        out.insert(b.dev.clone(), (m.clone(), b.name.clone()));
    }
    Ok(out)
}

/// The other computers' indexes, read once a pass.
#[derive(Default)]
struct Peers {
    read: HashMap<String, Option<Value>>,
}

impl Peers {
    fn body(
        &mut self,
        cx: &Ctx,
        listing: &VaultListing,
        machine: &str,
    ) -> Result<Option<&Value>, SvcError> {
        if !self.read.contains_key(machine) {
            let found = read_idx(cx, listing, machine)?;
            self.read.insert(machine.to_string(), found);
        }
        Ok(self.read.get(machine).and_then(Option::as_ref))
    }
}

/// Computer `machine`'s index when its own device wrote it.
fn read_idx(cx: &Ctx, listing: &VaultListing, machine: &str) -> Result<Option<Value>, SvcError> {
    let tag = cx.vault.tag(&idx_label(machine));
    if !listing.refs.iter().any(|r| r.tag == tag) {
        return Ok(None);
    }
    let Some(found) = cx.vault.get(&tag)? else {
        return Ok(None);
    };
    if listing.dev_of(machine) != Some(found.dev.as_str()) {
        return Ok(None);
    }
    let Ok(plain) = cx.vault.open(&tag, &found.body) else {
        return Ok(None);
    };
    let Ok(v) = serde_json::from_slice::<Value>(&plain) else {
        return Ok(None);
    };
    let ours = str_of(&v["machine"], "id") == machine;
    let kind = str_of(&v, "kind") == "webidx";
    Ok((kind && ours).then_some(v))
}

/// The paths of `tag` that an index acks with a final how: path → oid.
fn acked(idx: &Value, tag: &str) -> HashMap<String, Option<String>> {
    let mut out = HashMap::new();
    for a in list_of(idx, "acks").filter(|a| str_of(a, "tag") == tag) {
        for f in list_of(a, "files") {
            let how = str_of(f, "how");
            if how.is_empty() || how == "waiting" {
                continue;
            }
            let oid = f["oid"].as_str().map(str::to_string);
            out.insert(str_of(f, "path").to_string(), oid);
        }
    }
    out
}

/// Reads, checks and applies one `webedits` ref, then records what happened.
fn edit_one(
    cx: &Ctx,
    listing: &VaultListing,
    devs: &HashMap<String, (String, String)>,
    tag: &str,
    peers: &mut Peers,
) -> Result<(), SvcError> {
    let Some(found) = cx.vault.get(tag)? else {
        return Ok(());
    };
    let tag_of = |label: &str| cx.vault.tag(label);
    let opened = cx.vault.open(tag, &found.body).ok();
    let value = opened.and_then(|p| serde_json::from_slice::<Value>(&p).ok());
    let known = devs.get(&found.dev).cloned();
    let who = known.or_else(|| stray(cx, listing, &found, value.as_ref()));
    let Some((writer, browser)) = who else {
        return Ok(());
    };
    let parsed = match &value {
        Some(v) => parse_edit(v, tag, &found.objs, &writer, &tag_of),
        None => Err("it cannot be opened"),
    };
    let body = match parsed {
        Ok(b) => b,
        Err(why) => {
            record_unreadable(cx, &found, value.as_ref(), &writer, &browser, why);
            return Ok(());
        }
    };
    let place = place_of(cx, &body);
    // Only the key rotation applies for an owner that may still be on (its edits would be lost);
    // turning this computer's copy off leaves the owner's edits to the owner.
    let reset = cx.mode == Mode::Reset;
    let role = match &place {
        Some(p) if p.owner => Role::Owner,
        Some(_) if reset => Role::Peer,
        Some(_) => {
            // Checked right before applying: the owner may be on again.
            let fresh = cx.vault.listing()?;
            let online = fresh
                .machines
                .iter()
                .any(|m| m.machine_id == body.owner && m.online);
            let has = match peers.body(cx, &fresh, &body.owner)? {
                Some(idx) => {
                    let on = idx["on"].as_bool() == Some(true);
                    let mut list = list_of(idx, "projects");
                    on && list.any(|p| str_of(p, "tag") == body.tree)
                }
                None => false,
            };
            who_applies(false, true, online, has, reset)
        }
        None if body.owner == cx.machine => Role::Owner,
        None => Role::Leave,
    };
    if matches!(role, Role::Wait | Role::Leave) {
        return Ok(());
    }
    let all: Vec<String> = body.files.iter().map(|f| f.path.clone()).collect();
    let (last, prev) = {
        let st = lock(&cx.web.st);
        let last = st.file.seqs.get(tag).copied();
        (last, st.file.edits.get(tag).cloned())
    };
    let Some(mut paths) = edit_paths(body.seq, last, prev.as_ref(), &all) else {
        return Ok(());
    };
    // A newer body sends again what was applied here from the one before: that outcome stays.
    // So does what a browser sends again under a new key (a new tag) as applied with the old one.
    let again = match (last, &place) {
        (Some(l), _) if body.seq > l => applied_before(prev.as_ref(), &body),
        (None, Some(p)) => {
            let st = lock(&cx.web.st);
            carried_again(&st.file.carried, &body, &p.top)
        }
        _ => Vec::new(),
    };
    paths.retain(|p| !again.iter().any(|f| f.path == *p));
    // Paths that another computer already acked with the same content are done.
    let mut covered: HashMap<String, Option<String>> = HashMap::new();
    for m in &listing.machines {
        if m.machine_id == cx.machine {
            continue;
        }
        if let Some(idx) = peers.body(cx, listing, &m.machine_id)? {
            covered.extend(acked(idx, tag));
        }
    }
    paths.retain(|p| covered.get(p).is_none_or(|o| *o != oid_in(&body, p)));
    let results = match &place {
        Some(place) if !paths.is_empty() => apply_edit(cx, &body, place, &paths, &found.dev)?,
        Some(_) => Vec::new(),
        None => orphans(&body, &paths),
    };
    let mut files: BTreeMap<String, AckFile> = BTreeMap::new();
    if last == Some(body.seq) {
        for f in prev.iter().flat_map(|e| e.files.iter()) {
            files.insert(f.path.clone(), f.clone());
        }
    }
    for f in again.into_iter().chain(results) {
        files.insert(f.path.clone(), f);
    }
    let files: Vec<AckFile> = files.into_values().collect();
    record(cx, &found, &body, &browser, place.as_ref(), files);
    Ok(())
}

/// A ref of a device that is not in `GET /devices` and not a computer's (a browser this computer
/// never saw): an edit of the web id its body names (with the body's name) only when the ref's
/// tag is the one that id and its tree give, which only a holder of the sync key can make. The
/// verdict is kept for the ref's version.
fn stray(
    cx: &Ctx,
    listing: &VaultListing,
    found: &VaultRef,
    v: Option<&Value>,
) -> Option<(String, String)> {
    let computer = listing.machines.iter().any(|m| m.dev == found.dev);
    let who = v.filter(|_| !computer).and_then(|body| {
        let (stream, target) = (&body["stream"], &body["target"]);
        let machine = str_of(stream, "machine");
        let label = edits_label(machine, str_of(target, "tree"));
        let name = clean_text(str_of(stream, "name"), NAME_MAX);
        let ok = valid_web_id(machine) && cx.vault.tag(&label) == found.tag;
        ok.then(|| (machine.to_string(), name))
    });
    let verdict = (found.ver, who.is_some());
    let mut st = lock(&cx.web.st);
    st.strays.insert(found.tag.clone(), verdict);
    who
}

/// The checkout of the tree an edit is for: this computer's tree with that tag, else a linked
/// repository of the owner's workspace (same tags preferred).
fn place_of(cx: &Ctx, body: &EditBody) -> Option<Place> {
    if body.owner == cx.machine {
        let st = lock(&cx.web.st);
        let found = st.file.trees.iter().find(|(_, t)| t.tag == body.tree);
        return found.map(|(k, t)| Place {
            ws: t.ws.clone(),
            top: t.top.clone(),
            key: k.clone(),
            name: t.name.clone(),
            owner: true,
        });
    }
    let links = crate::syncauto::links_snapshot(cx.core);
    let peer_ws = Some(body.ws.as_str());
    let all: Vec<&crate::syncauto::LinkRec> = links
        .iter()
        .filter(|l| l.peer_machine == body.owner && l.peer_ws.as_deref() == peer_ws)
        .collect();
    let best = all
        .iter()
        .find(|l| l.tags.iter().any(|t| body.tags.contains(t)))
        .or_else(|| all.first())?;
    Some(Place {
        ws: best.ws.clone(),
        top: best.top.clone(),
        key: best.repo_key.clone(),
        name: folder_name(&best.top),
        owner: false,
    })
}

/// Every path waits: the checkout is not here.
fn orphans(body: &EditBody, paths: &[String]) -> Vec<AckFile> {
    let each = |p: &String| waiting(p, oid_in(body, p), "orphan");
    paths.iter().map(each).collect()
}

/// The choice of every path: `copy`; `copy-clean` before a key rotation; `copy-all` when
/// another branch is checked out here (a detached HEAD is the branch "" on both sides).
fn edit_choice(mode: Mode, here: Option<&str>, web: &str) -> &'static str {
    if here.unwrap_or_default() != web {
        syncget::COPY_ALL
    } else if mode == Mode::Reset {
        syncget::COPY_CLEAN
    } else {
        syncget::COPY
    }
}

/// Applies `paths` of an edit to the checkout through `syncget::apply` (the apply log, the
/// repository lock, no `expect`).
fn apply_edit(
    cx: &Ctx,
    body: &EditBody,
    place: &Place,
    paths: &[String],
    dev: &str,
) -> Result<Vec<AckFile>, SvcError> {
    let Ok(w) = cx.core.workspace_by_id(&place.ws) else {
        return Ok(orphans(body, paths));
    };
    let Ok(loc) = syncgit::pick_repo(&w, Some(place.top.as_str())) else {
        return Ok(orphans(body, paths));
    };
    let scan = syncgit::scan(&loc.top, &loc.sub)?;
    let repo = syncgit::repo_from(&w.machine_id, &loc, &scan.info, Some(cx.key))?;
    if repo.repo_key != place.key || repo.hash != body.hash {
        return Ok(orphans(body, paths));
    }
    // The lock first: a busy repository leaves no web stream in Get (the edit waits).
    let guard = crate::sync::lock_repo(&repo.repo_key, "get", &repo.top)?;
    let stream = web_stream(body, dev, &repo);
    let mut streams = BTreeMap::new();
    streams.insert(stream.id.clone(), stream.clone());
    syncstore::put_streams(cx.core, streams);
    let choice = edit_choice(cx.mode, repo.branch.as_deref(), &body.branch);
    let each = |p: &String| (p.clone(), choice.to_string());
    let req = ApplyReq {
        paths: Some(paths.to_vec()),
        commits: false,
        choices: paths.iter().map(each).collect(),
        expect: HashMap::new(),
        ..Default::default()
    };
    syncgit::clean_tmp(&repo.common);
    let result = syncget::apply(cx.core, &w, &repo, cx.key, &stream, &req);
    drop(guard);
    git::on_activity_now(cx.core, &w);
    syncstore::emit_changed(cx.core, &w.ws, "apply");
    if let Err(e) = syncstore::dismiss(cx.core, &stream.id, None) {
        cx.core.log(&format!("web: {}", e.message));
    }
    let out = result?;
    Ok(outcomes(&repo, body, paths, &out))
}

/// The files of an edit by path.
fn files_of(body: &EditBody) -> BTreeMap<String, FileEntry> {
    let each = |f: &FileEntry| (f.path.clone(), f.clone());
    body.files.iter().map(each).collect()
}

/// The stream of an edit (C6.5).
fn web_stream(body: &EditBody, dev: &str, repo: &RepoRef) -> StreamState {
    StreamState {
        id: synckey::stream_id("web", &body.machine, &body.wt, &body.branch),
        source: "web".to_string(),
        dev: dev.to_string(),
        machine: body.machine.clone(),
        name: body.name.clone(),
        wt: body.wt.clone(),
        branch: body.branch.clone(),
        head: body.head.clone(),
        hash: repo.hash.clone(),
        tags: repo.tags.clone(),
        at: body.at,
        dseq: body.seq,
        received: now_ms(),
        files: files_of(body),
        ..StreamState::default()
    }
}

/// The ack of every path from `syncget::apply`'s answer (absolute paths there).
fn outcomes(repo: &RepoRef, body: &EditBody, paths: &[String], out: &Value) -> Vec<AckFile> {
    let mut rel_of: HashMap<String, &String> = HashMap::new();
    for p in paths {
        rel_of.insert(display(&repo.abs(p)), p);
    }
    let mut found: HashMap<String, AckFile> = HashMap::new();
    for (list, word) in [("applied", "how"), ("skipped", "reason"), ("conflicts", "")] {
        for item in list_of(out, list) {
            let Some(rel) = rel_of.get(str_of(item, "path")) else {
                continue;
            };
            let (how, why) = how_of(list, str_of(item, word));
            let copy = item["copy"].as_str().and_then(|c| copy_rel(rel, c));
            let f = AckFile {
                path: (*rel).clone(),
                how: how.to_string(),
                oid: oid_in(body, rel),
                copy,
                why: why.map(str::to_string),
            };
            found.insert((*rel).clone(), f);
        }
    }
    let ack = |p: &String| {
        let missing = || waiting(p, oid_in(body, p), "odd");
        found.get(p).cloned().unwrap_or_else(missing)
    };
    paths.iter().map(ack).collect()
}

/// The top-relative path of a copy file next to `rel`.
fn copy_rel(rel: &str, copy_abs: &str) -> Option<String> {
    let name = Path::new(copy_abs).file_name()?.to_string_lossy();
    Some(match rel.rsplit_once('/') {
        Some((dir, _)) => format!("{dir}/{name}"),
        None => name.into_owned(),
    })
}

/// What an edit came to: the seq (kept forever), the edit's state, the ack in the index (put
/// within 2 s) and the tree put again soon.
fn record(
    cx: &Ctx,
    found: &VaultRef,
    body: &EditBody,
    browser: &str,
    place: Option<&Place>,
    files: Vec<AckFile>,
) {
    let ms = now_ms();
    let done = all_done(&files);
    let marks: BTreeMap<String, String> = files
        .iter()
        .filter_map(|x| Some((x.path.clone(), entry_mark(body, &x.path)?)))
        .collect();
    let state = match place {
        None => "orphan",
        Some(_) if done => "applied",
        Some(_) => "waiting",
    };
    let mut st = lock(&cx.web.st);
    let f = &mut st.file;
    f.seqs.insert(found.tag.clone(), body.seq);
    f.edits.insert(
        found.tag.clone(),
        EditRec {
            ver: found.ver,
            seq: body.seq,
            state: state.to_string(),
            files: files.clone(),
            at: ms,
            browser: body.machine.clone(),
            name: browser.to_string(),
            tree: body.tree.clone(),
            project: place.map(|p| p.name.clone()).unwrap_or_default(),
            top: place.map(|p| p.top.clone()).unwrap_or_default(),
            free: done,
            marks,
        },
    );
    f.acks.retain(|a| a.tag != found.tag);
    f.acks.push(Ack {
        tag: found.tag.clone(),
        seq: body.seq,
        at: ms,
        done,
        files,
    });
    prune_acks(&mut f.acks, ms);
    if let Some(p) = place {
        let keys: Vec<String> = f
            .trees
            .iter()
            .filter(|(k, t)| **k == p.key || t.top == p.top)
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys {
            st.runs.entry(k).or_default().fast = Some(Instant::now());
        }
    }
    save(cx.core, &st.file);
    idx_soon(&mut st, IDX_ACK_DELAY);
    drop(st);
    emit_changed(cx.core);
}

/// At most 32 acks, none older than 30 days.
fn prune_acks(acks: &mut Vec<Ack>, ms: u64) {
    acks.retain(|a| !past(a.at, ACK_KEEP_MS, ms));
    let extra = acks.len().saturating_sub(ACKS_MAX);
    acks.drain(..extra);
}

/// A ref that cannot be read: kept (never deleted), shown as unreadable. When its seq can be
/// read, its ack lists every path it names as waiting (`unreadable`), so the browser can say so.
fn record_unreadable(
    cx: &Ctx,
    found: &VaultRef,
    v: Option<&Value>,
    machine: &str,
    browser: &str,
    why: &str,
) {
    let ms = now_ms();
    let ack = v.and_then(|body| unreadable_ack(body, &found.tag, ms));
    let mut st = lock(&cx.web.st);
    // What was applied of the body before stays with it: a newer body that sends it again keeps
    // that outcome (applied_before), and a key rotation carries it.
    let prev = st.file.edits.remove(&found.tag).unwrap_or_default();
    let rec = EditRec {
        ver: found.ver,
        seq: ack.as_ref().map_or(prev.seq, |a| a.seq),
        state: "unreadable".to_string(),
        at: ms,
        browser: machine.to_string(),
        name: browser.to_string(),
        free: false,
        ..prev
    };
    st.file.edits.insert(found.tag.clone(), rec);
    if let Some(ack) = ack {
        st.file.acks.retain(|a| ack_stays(a, &ack));
        st.file.acks.push(ack);
        prune_acks(&mut st.file.acks, ms);
        idx_soon(&mut st, IDX_ACK_DELAY);
    }
    save(cx.core, &st.file);
    drop(st);
    let msg = format!("web: an edit from the website cannot be read: {why}");
    cx.core.log(&msg);
    emit_changed(cx.core);
}

/// The ack of a body that cannot be read but has a seq: every path it names waits, why
/// `unreadable`. None: no seq or no path.
fn unreadable_ack(v: &Value, tag: &str, ms: u64) -> Option<Ack> {
    let seq = v["seq"].as_u64()?;
    let mut files: Vec<AckFile> = Vec::new();
    for f in list_of(v, "files").take(EDIT_FILES_MAX) {
        let path = str_of(f, "path");
        let new = !files.iter().any(|x| x.path == path);
        if new && !path.is_empty() && path.len() <= PATH_MAX {
            files.push(waiting(path, None, "unreadable"));
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(Ack {
        tag: tag.to_string(),
        seq,
        at: ms,
        done: false,
        files,
    })
}

/// An earlier ack of the same tag stays beside an unreadable body's (`newer`), unless it is
/// one of an unreadable body too.
fn ack_stays(a: &Ack, newer: &Ack) -> bool {
    a.tag != newer.tag || (a.seq < newer.seq && !unreadable(a))
}

/// An ack that only says that its body cannot be read.
fn unreadable(a: &Ack) -> bool {
    let only = |f: &AckFile| f.why.as_deref() == Some("unreadable");
    a.files.iter().all(only)
}

/// Checks a `webedits` body (C6.2): the tag, the writer, the caps, the ids.
fn parse_edit(
    v: &Value,
    tag: &str,
    objs: &[String],
    writer: &str,
    tag_of: &dyn Fn(&str) -> String,
) -> Result<EditBody, &'static str> {
    if v["v"].as_u64() != Some(1) || str_of(v, "kind") != "webedits" {
        return Err("it is not an edit");
    }
    let (stream, target) = (&v["stream"], &v["target"]);
    let machine = str_of(stream, "machine");
    let tree = str_of(target, "tree");
    if !valid_web_id(machine) || !syncnet::valid_tag(tree) {
        return Err("its ids are not valid");
    }
    if tag_of(&edits_label(machine, tree)) != tag {
        return Err("it is under another tag");
    }
    if machine != writer {
        return Err("another device wrote it");
    }
    let hash = str_of(&v["repo"], "hash");
    if !matches!(hash, "sha1" | "sha256") {
        return Err("its hash is not valid");
    }
    let Some(seq) = v["seq"].as_u64() else {
        return Err("it has no seq");
    };
    let raw = v["files"].clone();
    let Ok(files) = serde_json::from_value::<Vec<FileEntry>>(raw) else {
        return Err("its files are not valid");
    };
    if files.len() > EDIT_FILES_MAX {
        return Err("it has too many files");
    }
    let mut paths: HashSet<&str> = HashSet::new();
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for f in &files {
        if !paths.insert(f.path.as_str()) || !syncfmt::valid_entry(f, hash) {
            return Err("a file of it is not valid");
        }
        ids.extend(f.objs.iter().flatten().cloned());
        if let Some(b) = &f.base {
            ids.extend(b.objs.iter().flatten().cloned());
        }
    }
    let listed: BTreeSet<String> = objs.iter().cloned().collect();
    if ids.len() > EDIT_IDS_MAX || ids != listed {
        return Err("its objects do not match");
    }
    let wt = str_of(stream, "wt");
    let wt = if wt.len() == 16 && wt.bytes().all(is_lower_hex) {
        wt
    } else {
        tree.get(..16).unwrap_or(tree)
    };
    let head = stream["head"].as_str().filter(|h| syncgit::valid_oid(h));
    let tags = list_of(target, "tags").filter_map(Value::as_str);
    let tags = tags.filter(|t| syncnet::valid_tag(t)).map(str::to_string);
    Ok(EditBody {
        seq,
        at: v["at"].as_u64().unwrap_or(0),
        machine: machine.to_string(),
        name: clean_text(str_of(stream, "name"), NAME_MAX),
        wt: wt.to_string(),
        branch: clean_text(str_of(stream, "branch"), 255),
        head: head.map(str::to_string),
        hash: hash.to_string(),
        tree: tree.to_string(),
        owner: str_of(target, "machine").to_string(),
        ws: str_of(target, "ws").to_string(),
        tags: tags.collect(),
        files,
    })
}

// ---- the index ---------------------------------------------------------------------------------

/// Puts this computer's index when due (10 s after a summary change, 2 s after an ack, skipped
/// when the body without `at`/`n` is unchanged); then the refs of finished edits are deleted
/// (also after a 507: the seqs are kept here).
fn idx_pass(cx: &Ctx, _listing: &VaultListing) -> Result<(), SvcError> {
    let now = Instant::now();
    let due = {
        let st = lock(&cx.web.st);
        let never = st.file.idx.ver == 0 && (st.file.on || st.file.off_at.is_some());
        never || st.idx_due.is_some_and(|t| now >= t) || cx.mode != Mode::Normal
    };
    if !due || !cx.spend(1) {
        return Ok(());
    }
    let tag = cx.vault.tag(&idx_label(cx.machine));
    let links = crate::syncauto::links_snapshot(cx.core);
    let ms = now_ms();
    let (head, projects, acks, expect, n, old_fp) = {
        let mut st = lock(&cx.web.st);
        let limit = st.limit;
        let f = &mut st.file;
        prune_acks(&mut f.acks, ms);
        let projects = if f.on {
            projects_of(f, &links)
        } else {
            Vec::new()
        };
        let (mut used, mut files) = (10 * f.idx.bytes, 0u64);
        for t in f.trees.values() {
            used += t.bytes + 10 * t.root_bytes;
            files += t.kept;
        }
        let n = f.n + 1;
        let head = json!({
            "v": 1, "kind": "webidx", "n": n, "at": ms, "on": f.on,
            "machine": {
                "id": cx.machine, "name": machine_name(cx.core, cx.machine), "os": os_name(),
            },
            "budget": {"limit": limit, "used": used, "files": files},
        });
        let expect = if f.idx.tag == tag { f.idx.ver } else { 0 };
        (head, projects, f.acks.clone(), expect, n, f.idx.fp.clone())
    };
    let seal = |plain: &[u8]| cx.vault.seal(&tag, plain);
    let (sealed, body) = fit_idx(&head, projects, acks, &seal)?;
    let fp = fingerprint(&body, &[], &[]);
    if fp == old_fp && expect > 0 {
        lock(&cx.web.st).idx_due = None;
        return free_done(cx);
    }
    let put = put_plain(cx.vault, &tag, expect, &sealed);
    let ver = match put {
        Ok(ver) => ver,
        Err(e) if e.code == "E_SYNC_FULL" => {
            free_done(cx)?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    {
        let mut st = lock(&cx.web.st);
        let on = st.file.on;
        st.file.n = n;
        st.file.idx = IdxRec {
            tag,
            ver,
            n,
            fp,
            at: ms,
            on,
            bytes: sealed.len() as u64,
        };
        st.idx_due = None;
        save(cx.core, &st.file);
    }
    free_done(cx)
}

/// A ref without objects or pin sets; E_STALE → the relay's version (at most 3 tries).
fn put_plain(vault: &dyn Vault, tag: &str, expect: u64, sealed: &[u8]) -> Result<u64, SvcError> {
    let mut expect = expect;
    for _ in 0..3 {
        match vault.put(tag, expect, sealed, &[], &[])? {
            Ok(ver) => return Ok(ver),
            Err(current) => expect = current,
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

fn os_name() -> &'static str {
    match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "mac",
        _ => "linux",
    }
}

/// The index's projects, newest `changed` first (at most 128).
fn projects_of(f: &WebFile, links: &[crate::syncauto::LinkRec]) -> Vec<Value> {
    let mut list: Vec<(&String, &TreeRec)> = f
        .trees
        .iter()
        .filter(|(_, t)| t.ver > 0 || matches!(t.state.as_str(), "too-big" | "error"))
        .collect();
    list.sort_by_key(|(_, t)| std::cmp::Reverse(t.changed));
    let mut out = Vec::new();
    for (key, t) in list.into_iter().take(PROJECTS_MAX) {
        let peers: Vec<Value> = links
            .iter()
            .filter(|l| l.repo_key == *key)
            .map(|l| json!({"machine": l.peer_machine, "ws": l.peer_ws}))
            .collect();
        let state = match t.state.as_str() {
            "ok" | "partial" | "too-big" => t.state.as_str(),
            _ => "error",
        };
        let mut p = json!({
            "key": key, "tag": t.tag, "name": t.name, "remote": t.remote, "tags": t.tags,
            "ws": t.ws, "top": t.top, "branch": t.branch, "head": t.head, "changed": t.changed,
            "at": t.at, "ver": t.ver, "n": t.n, "files": t.files, "kept": t.kept,
            "bytes": t.bytes, "state": state, "links": peers,
        });
        if let Some(why) = &t.why {
            set_field(&mut p, "why", json!(why));
        }
        out.push(p);
    }
    out
}

/// The index body with at most `per_ack` files listed per ack (`more`: the rest).
fn idx_body(head: &Value, projects: &[Value], acks: &[Ack], per_ack: usize) -> Value {
    let list: Vec<Value> = acks
        .iter()
        .map(|a| {
            let shown = a.files.iter().take(per_ack);
            let files: Vec<Value> = shown.map(ack_file_value).collect();
            let mut v = json!({
                "tag": a.tag, "seq": a.seq, "at": a.at, "done": a.done, "files": files,
            });
            if a.files.len() > per_ack {
                set_field(&mut v, "more", json!(a.files.len() - per_ack));
            }
            v
        })
        .collect();
    let mut body = head.clone();
    set_field(&mut body, "projects", json!(projects));
    set_field(&mut body, "acks", json!(list));
    body
}

/// The sealed index within 64 KiB: done acks go first (oldest first), then each ack lists 16
/// files, then the projects are cut to 3/4 (the oldest `changed` go; they come newest first).
fn fit_idx(
    head: &Value,
    mut projects: Vec<Value>,
    mut acks: Vec<Ack>,
    seal: &dyn Fn(&[u8]) -> Sealed,
) -> Result<(Vec<u8>, Value), SvcError> {
    let mut per_ack = ACK_FILES;
    loop {
        let body = idx_body(head, &projects, &acks, per_ack);
        let sealed = seal(&json_bytes(&body))?;
        if sealed.len() <= BODY_MAX {
            return Ok((sealed, body));
        }
        if let Some(i) = acks.iter().position(|a| a.done) {
            acks.remove(i);
        } else if per_ack > ACK_FILES_LESS {
            per_ack = ACK_FILES_LESS;
        } else if projects.len() > 1 {
            let keep = (projects.len() * 3 / 4).max(1);
            projects.truncate(keep);
        } else if !acks.is_empty() {
            acks.remove(0);
        } else {
            return Err(SvcError::new("E_TOOBIG", "the index is larger than 64 KB"));
        }
    }
}

/// Deletes the refs of the edits whose ack says done.
fn free_done(cx: &Ctx) -> Result<(), SvcError> {
    let todo: Vec<(String, u64, u64)> = {
        let st = lock(&cx.web.st);
        let done = st.file.edits.iter().filter(|(_, e)| e.free);
        done.map(|(t, e)| (t.clone(), e.ver, e.seq)).collect()
    };
    for (tag, ver, seq) in todo {
        match free_edit(cx.vault, &tag, ver, seq) {
            Ok(()) => {
                let mut st = lock(&cx.web.st);
                if let Some(e) = st.file.edits.get_mut(&tag) {
                    e.free = false;
                }
                save(cx.core, &st.file);
            }
            Err(e) if relay_wide(&e) => return Err(e),
            Err(_) => {}
        }
    }
    Ok(())
}

/// `DELETE` of an applied edit with `expect = ver`; E_STALE → read it again: a newer seq (or a
/// body that cannot be read) stays, the same one is deleted at its new version (3 tries).
fn free_edit(vault: &dyn Vault, tag: &str, ver: u64, seq: u64) -> Result<(), SvcError> {
    let mut expect = ver;
    for _ in 0..3 {
        match vault.delete(tag, expect) {
            Ok(()) => return Ok(()),
            Err(e) if e.code == "E_STALE" => {
                let Some(found) = vault.get(tag)? else {
                    return Ok(());
                };
                let plain = vault.open(tag, &found.body).ok();
                let value = plain.and_then(|p| serde_json::from_slice::<Value>(&p).ok());
                let newer = value.and_then(|v| v["seq"].as_u64());
                if newer.is_none_or(|s| s != seq) {
                    return Ok(());
                }
                expect = found.ver;
            }
            Err(e) => return Err(e),
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

// ---- the relay ---------------------------------------------------------------------------------

/// The relay's vault as the server copy uses it (a fake one in the tests).
trait Vault {
    /// The tag of a label.
    fn tag(&self, label: &str) -> String;
    fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError>;
    fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError>;
    /// `GET /vault`.
    fn listing(&self) -> Result<VaultListing, SvcError>;
    /// The ref, None when there is none.
    fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError>;
    fn put(&self, tag: &str, expect: u64, sealed: &[u8], objs: &[String], pins: &[String]) -> Put;
    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError>;
    /// The ids the relay does not have.
    fn have(&self, ids: &[String]) -> Result<Vec<String>, SvcError>;
    fn put_obj(&self, id: &str, bytes: &[u8]) -> Result<(), SvcError>;
    /// The pin set's id.
    fn put_pins(&self, ids: &[String]) -> Result<String, SvcError>;
    fn usage(&self) -> Result<Value, SvcError>;
    fn devices(&self) -> Result<Vec<Value>, SvcError>;
}

/// The relay through the engine (PROTOCOL.md §10.16), with the sync key.
struct Relay<'a> {
    core: &'a Core,
    key: Arc<SyncKey>,
}

impl Vault for Relay<'_> {
    fn tag(&self, label: &str) -> String {
        self.key.vault_tag(label)
    }

    fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
        syncfmt::seal_vault(&self.key, tag, plain)
    }

    fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
        syncfmt::open_vault(&self.key, tag, sealed)
    }

    fn listing(&self) -> Result<VaultListing, SvcError> {
        syncnet::vault_listing(self.core)
    }

    fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError> {
        syncnet::vault_get(self.core, tag)
    }

    fn put(&self, tag: &str, expect: u64, sealed: &[u8], objs: &[String], pins: &[String]) -> Put {
        syncnet::vault_put(self.core, tag, expect, sealed, objs, pins)
    }

    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
        syncnet::vault_delete(self.core, tag, expect)
    }

    fn have(&self, ids: &[String]) -> Result<Vec<String>, SvcError> {
        syncnet::have(self.core, ids)
    }

    fn put_obj(&self, id: &str, bytes: &[u8]) -> Result<(), SvcError> {
        syncnet::put_obj(self.core, id, bytes)
    }

    fn put_pins(&self, ids: &[String]) -> Result<String, SvcError> {
        syncnet::put_pins(self.core, ids)
    }

    fn usage(&self) -> Result<Value, SvcError> {
        syncnet::usage(self.core)
    }

    fn devices(&self) -> Result<Vec<Value>, SvcError> {
        syncnet::devices(self.core)
    }
}

// ---- labels and files --------------------------------------------------------------------------

fn idx_label(machine: &str) -> String {
    format!("webidx\n{machine}")
}

fn tree_label(machine: &str, repo_key: &str) -> String {
    format!("tree\n{machine}\n{repo_key}")
}

fn edits_label(web: &str, tree: &str) -> String {
    format!("webedits\n{web}\n{tree}")
}

fn enroll_label(nonce: &str, web: &str) -> String {
    format!("web-enroll\n{nonce}\n{web}")
}

/// A browser's machine id: `web_` and 20 lowercase hex.
fn valid_web_id(id: &str) -> bool {
    let hex20 = |h: &str| h.len() == 20 && h.bytes().all(is_lower_hex);
    id.strip_prefix("web_").is_some_and(hex20)
}

fn file_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(WEB_FILE)
}

fn cache_dir(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(CACHE_DIR)
}

fn cache_path(core: &Core, key: &str) -> PathBuf {
    let safe: String = key.chars().filter(char::is_ascii_hexdigit).collect();
    cache_dir(core).join(format!("{safe}.json"))
}

/// Reads `web.json` once.
fn load(core: &Core, st: &mut State) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    match load_json(&file_path(core)) {
        Ok(Some(v)) => st.file = serde_json::from_value(v).unwrap_or_default(),
        Ok(None) => {}
        Err(line) => core.log(&format!("web: {line}")),
    }
    st.file.v = 1;
}

/// Saves `web.json`; a failure is logged (the next change saves again).
fn save(core: &Core, f: &WebFile) {
    let path = file_path(core);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let written = serde_json::to_vec(f)
        .map_err(|e| e.to_string())
        .and_then(|bytes| atomic_write(&path, &bytes).map_err(|e| e.to_string()));
    if let Err(e) = written {
        core.log(&format!("web: could not save {}: {e}", display(&path)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};

    const A_OID: &str = "ce013625030ba8dba906f756967f9e9ca394464a";
    const WEB: &str = "web_0123456789abcdef0123";

    /// A vault in memory: bodies are not sealed; `full` answers every PUT with a 507.
    #[derive(Default)]
    struct Fake {
        refs: Mutex<BTreeMap<String, (u64, Vec<u8>)>>,
        deleted: Mutex<Vec<(String, u64)>>,
        full: bool,
        /// The device of every ref.
        dev: String,
        /// `have` calls made.
        haves: Mutex<usize>,
    }

    impl Vault for Fake {
        fn tag(&self, label: &str) -> String {
            crate::synckey::test_key().vault_tag(label)
        }

        fn seal(&self, _tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
            Ok(plain.to_vec())
        }

        fn open(&self, _tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
            Ok(sealed.to_vec())
        }

        fn listing(&self) -> Result<VaultListing, SvcError> {
            Ok(VaultListing {
                web: true,
                ..VaultListing::default()
            })
        }

        fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError> {
            let refs = lock(&self.refs);
            Ok(refs.get(tag).map(|(ver, body)| VaultRef {
                tag: tag.to_string(),
                ver: *ver,
                at: 0,
                dev: self.dev.clone(),
                body: body.clone(),
                objs: Vec::new(),
                pins: Vec::new(),
            }))
        }

        fn put(&self, tag: &str, expect: u64, sealed: &[u8], _o: &[String], _p: &[String]) -> Put {
            if self.full {
                return Err(SvcError::new("E_SYNC_FULL", "full"));
            }
            let mut refs = lock(&self.refs);
            let current = refs.get(tag).map_or(0, |(v, _)| *v);
            if current != expect {
                return Ok(Err(current));
            }
            refs.insert(tag.to_string(), (current + 1, sealed.to_vec()));
            Ok(Ok(current + 1))
        }

        fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
            let mut refs = lock(&self.refs);
            let Some((ver, _)) = refs.get(tag).cloned() else {
                return Ok(());
            };
            if ver != expect {
                return Err(SvcError::new("E_STALE", STALE).with_data(json!({"ver": ver})));
            }
            refs.remove(tag);
            lock(&self.deleted).push((tag.to_string(), ver));
            Ok(())
        }

        fn have(&self, ids: &[String]) -> Result<Vec<String>, SvcError> {
            *lock(&self.haves) += 1;
            Ok(ids.to_vec())
        }

        fn put_obj(&self, _id: &str, _bytes: &[u8]) -> Result<(), SvcError> {
            Ok(())
        }

        fn put_pins(&self, ids: &[String]) -> Result<String, SvcError> {
            let text = syncnet::pins_text(ids).unwrap();
            Ok(hex(&sha256(text.as_bytes())))
        }

        fn usage(&self) -> Result<Value, SvcError> {
            Ok(json!({"vault": {"used": 0, "quota": 1_000_000}}))
        }

        fn devices(&self) -> Result<Vec<Value>, SvcError> {
            Ok(Vec::new())
        }
    }

    fn cx<'a>(core: &'a Arc<Core>, web: &'a Web, vault: &'a Fake, key: &'a SyncKey) -> Ctx<'a> {
        Ctx {
            core,
            web,
            vault,
            key,
            machine: TEST_MACHINE,
            chunk: syncfmt::LIVE_CHUNK,
            have_max: 1024,
            mode: Mode::Normal,
            deadline: None,
        }
    }

    /// An id of 64 hex starting with `d`.
    fn id(d: char, n: usize) -> String {
        format!("{d}{n:063x}")
    }

    fn set(list: &[&str]) -> HashSet<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn labels_and_the_proof() {
        let key = crate::synckey::test_key();
        let m = "01JF0000000000000000000000";
        let idx = key.vault_tag("webidx\n01JF0000000000000000000000");
        assert_eq!(key.vault_tag(&idx_label(m)), idx);
        let tree = key.vault_tag(&tree_label(m, "0123456789abcdef"));
        let literal = "tree\n01JF0000000000000000000000\n0123456789abcdef";
        assert_eq!(tree, key.vault_tag(literal));
        let edits = key.vault_tag(&edits_label(WEB, &tree));
        let literal = format!("webedits\nweb_0123456789abcdef0123\n{tree}");
        assert_eq!(edits, key.vault_tag(&literal));
        let nonce = "00112233445566778899aabbccddeeff";
        let literal = "web-enroll\n00112233445566778899aabbccddeeff\nweb_0123456789abcdef0123";
        let proof = key.vault_tag(literal);
        assert_eq!(key.vault_tag(&enroll_label(nonce, WEB)), proof);
        assert!(proof_ok(&key, nonce, WEB, &proof));
        assert!(!proof_ok(&key, nonce, WEB, &"0".repeat(32)));
        assert!(!proof_ok(&key, nonce, "web_1111111111111111111a", &proof));
        assert!(!proof_ok(&key, nonce, WEB, &proof[..31]));
        assert!(valid_web_id(WEB));
        let upper = "web_0123456789ABCDEF0123";
        for bad in ["web_0123456789abcdef012", upper, TEST_MACHINE] {
            assert!(!valid_web_id(bad), "{bad}");
        }
        // Only the front door (a local caller without a client) may ask.
        let (core, base) = test_core("web-proof");
        let p = json!({"machineId": WEB, "nonce": nonce, "proof": proof});
        let window = Caller::test(1, "c1");
        let refused = super::proof(&core, &p, &window).unwrap_err();
        assert_eq!(refused.code, "E_FORBIDDEN");
        let remote = Caller {
            local: false,
            ..Caller::test(1, "")
        };
        let refused = super::proof(&core, &p, &remote).unwrap_err();
        assert_eq!(refused.code, "E_FORBIDDEN");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_manifest_literal() {
        let row: MEntry = ("a.txt".into(), "100644".into(), A_OID.into(), 6, "k".into());
        let files = [row];
        let commit = "1".repeat(40);
        let tree = "2".repeat(40);
        let text = manifest_json("sha1", &commit, &tree, 1_047_552, &files, &|_: &str| true);
        let want = "{\"v\":1,\"kind\":\"manifest\",\"hash\":\"sha1\",\
            \"commit\":\"1111111111111111111111111111111111111111\",\
            \"tree\":\"2222222222222222222222222222222222222222\",\"chunk\":1047552,\
            \"files\":[[\"a.txt\",\"100644\",\
            \"ce013625030ba8dba906f756967f9e9ca394464a\",6,\"k\"]]}";
        assert_eq!(text, want);
        let quota = manifest_json("sha1", &commit, &tree, 1_047_552, &files, &|_: &str| false);
        assert!(quota.ends_with(",6,\"quota\"]]}"), "{quota}");
        // Flags before the budget.
        assert_eq!(natural_flag("120000", "l", 1, false, None), "link");
        assert_eq!(natural_flag("160000", "m", 0, false, None), "module");
        let flag = |path: &str, size: u64, lfs: bool, content: &str| {
            natural_flag("100644", path, size, lfs, Some(content))
        };
        assert_eq!(flag(".env", 3, false, "k"), "secret");
        assert_eq!(flag("big.txt", KEEP_MAX + 1, false, "k"), "large");
        assert_eq!(flag("x.bin", 3, false, "binary"), "binary");
        assert_eq!(flag("a.png", 3, true, "k"), "lfs");
        assert_eq!(flag("a.txt", 3, false, "k"), "k");
        assert_eq!(content_flag(b"text\n"), "k");
        assert_eq!(content_flag(b"bin\x00ary"), "binary");
        let mut late = vec![b'a'; SNIFF];
        late.push(0);
        assert_eq!(content_flag(&late), "k");
    }

    /// The vectors shared with the website (agent/test/vectors/srv-format.json, also read by
    /// agent/test/srv-copy.test.mjs): the tags, the manifest and its object, the root and its
    /// overlay, a project and an ack of the index, the C5 body and the path rules.
    #[test]
    fn the_shared_format_vectors() {
        let text = include_str!("../../../agent/test/vectors/srv-format.json");
        let all: Value = serde_json::from_str(text).unwrap();
        let fx = &all["cases"];
        let key = crate::synckey::test_key();
        assert_eq!(str_of(fx, "k"), hex(&crate::synckey::K));
        let machine = str_of(fx, "machine");
        let repo_key = str_of(fx, "repoKey");
        let web = str_of(fx, "web");
        assert_eq!(web, WEB);
        let tree = key.vault_tag(&tree_label(machine, repo_key));
        let labels = [
            ("webidx", idx_label(machine)),
            ("tree", tree_label(machine, repo_key)),
            ("webedits", edits_label(web, &tree)),
            ("webEnroll", enroll_label(str_of(fx, "nonce"), web)),
        ];
        for (name, label) in &labels {
            assert_eq!(str_of(&fx["labels"], name), label, "{name}");
            assert_eq!(str_of(&fx["tags"], name), key.vault_tag(label), "{name}");
        }
        // The manifest of HEAD and its object.
        let manifest = str_of(fx, "manifest");
        let head: Value = serde_json::from_str(manifest).unwrap();
        let at = |r: &Value, i: usize| r[i].as_str().unwrap_or_default().to_string();
        let mut rows: Vec<MEntry> = Vec::new();
        for r in list_of(&head, "files") {
            let path = at(r, 0);
            let size = str_of(&fx["files"], &path).len() as u64;
            assert_eq!(r[3].as_u64(), Some(size), "{path}");
            rows.push((path, "100644".into(), at(r, 2), size, "k".into()));
        }
        assert_eq!(rows.len(), 4);
        let root = &fx["root"];
        let (commit, tree_oid) = (str_of(root, "head"), str_of(root, "treeOid"));
        let chunk = fx["chunk"].as_u64().unwrap();
        assert_eq!(chunk, syncfmt::LIVE_CHUNK);
        let built = manifest_json("sha1", commit, tree_oid, chunk, &rows, &|_: &str| true);
        assert_eq!(built, manifest);
        let o = format!("manifest:{}", hex(&sha256(built.as_bytes())));
        assert_eq!(o, str_of(fx, "manifestO"));
        let plan = syncfmt::plan_blob(&key, &o, built.len() as u64, chunk);
        assert_eq!(plan.ids, [str_of(fx, "manifestObj")]);
        // The root (root_value and with_overlay); the name is this computer's.
        let (core, base) = test_core("web-vectors");
        let (state, fake) = (Web::default(), Fake::default());
        let cx = Ctx {
            machine,
            chunk,
            ..cx(&core, &state, &fake, &key)
        };
        let repo = &root["repo"];
        let rec = TreeRec {
            name: str_of(repo, "name").to_string(),
            top: str_of(repo, "top").to_string(),
            ws: str_of(repo, "ws").to_string(),
            ..TreeRec::default()
        };
        let tags = list_of(repo, "tags").filter_map(Value::as_str);
        let info = Info {
            hash: str_of(repo, "hash").to_string(),
            tags: tags.map(str::to_string).collect(),
            remote: String::new(),
            branch: Some(str_of(root, "branch").to_string()),
            head: Some(commit.to_string()),
        };
        let cache = TreeCache {
            tree: tree_oid.to_string(),
            files: rows,
            ..TreeCache::default()
        };
        let num = |v: &Value, k: &str| v[k].as_u64().unwrap();
        let b = &root["base"];
        let size = num(b, "size");
        assert_eq!(size, built.len() as u64);
        let based = (o.as_str(), size, num(b, "kept"), num(b, "bytes"));
        let stamp = (num(root, "n"), num(root, "at"));
        let value = root_value(&cx, repo_key, &rec, &info, &cache, based, stamp);
        let row = &root["overlay"]["files"][0];
        let put = OEntry {
            path: "a.txt".to_string(),
            op: "put".to_string(),
            mode: Some("100644".to_string()),
            oid: row[3].as_str().map(str::to_string),
            size: Some(str_of(&fx["disk"], "a.txt").len() as u64),
            flag: "k".to_string(),
        };
        let gone = OEntry {
            path: "gone.txt".to_string(),
            op: "delete".to_string(),
            ..OEntry::default()
        };
        let seal = |plain: &[u8]| -> Result<Vec<u8>, SvcError> { Ok(plain.to_vec()) };
        let overlay = overlay_rows(&[put, gone], &|_: &str| true);
        let (_, mut body, spill) = with_overlay(value, overlay, &seal).unwrap();
        assert!(spill.is_none());
        assert_eq!(body["machine"]["name"], machine_name(&core, machine));
        body["machine"]["name"] = root["machine"]["name"].clone();
        assert_eq!(body, *root);
        // The index: a project, and an ack of 6 files that lists 4 (`more`: the rest).
        let t = TreeRec {
            tag: tree.clone(),
            ver: 1,
            n: num(root, "n"),
            at: num(root, "at"),
            changed: num(root, "changed"),
            head: info.head.clone(),
            branch: info.branch.clone(),
            files: cache.files.len() as u64,
            kept: num(b, "kept"),
            bytes: num(b, "bytes"),
            state: "ok".to_string(),
            tags: info.tags.clone(),
            ..rec
        };
        let mut f = WebFile::default();
        f.trees.insert(repo_key.to_string(), t);
        let idx = &fx["webidx"];
        assert_eq!(projects_of(&f, &[]), [idx["projects"][0].clone()]);
        let ack = &fx["ack"];
        let file = |path: &str, how: &str| AckFile {
            path: path.to_string(),
            how: how.to_string(),
            ..AckFile::default()
        };
        let oid = |i: usize| ack["files"][i]["oid"].as_str().map(str::to_string);
        let saved = AckFile {
            oid: oid(0),
            ..file("a.txt", how_of("applied", "clean").0)
        };
        let copy = AckFile {
            oid: oid(1),
            copy: copy_rel("src/c.js", "/r/src/c (website 2025-12-25 1200).js"),
            ..file("src/c.js", how_of("applied", "copy").0)
        };
        let kept = file("old.txt", how_of("skipped", "kept").0);
        let missing = how_of("skipped", "expired").1.unwrap();
        let mut files = vec![saved, copy, kept, waiting("n.txt", None, missing)];
        files.extend(["x.txt", "y.txt"].map(|p| file(p, "saved")));
        let a = Ack {
            tag: str_of(&fx["tags"], "webedits").to_string(),
            seq: num(ack, "seq"),
            at: num(ack, "at"),
            done: false,
            files,
        };
        let listed = idx_body(&json!({}), &[], &[a], 4);
        assert_eq!(listed["acks"], json!([ack]));
        // The C5 body as the website writes it; each bad path in place of the first one.
        let edits = &fx["webedits"];
        let etag = str_of(&fx["tags"], "webedits");
        let objs: Vec<String> = list_of(fx, "webeditsObjs")
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let tag_of = |label: &str| key.vault_tag(label);
        let ok = parse_edit(edits, etag, &objs, web, &tag_of).unwrap();
        assert_eq!((ok.seq, ok.at), (num(edits, "seq"), num(edits, "at")));
        assert_eq!(ok.machine, web);
        assert_eq!(ok.name, str_of(fx, "browserName"));
        assert_eq!(ok.wt, &tree[..16]);
        assert_eq!(ok.branch, "main");
        assert_eq!(ok.head.as_deref(), Some(commit));
        assert_eq!(ok.hash, "sha1");
        assert_eq!(ok.tree, tree);
        assert_eq!(ok.owner, machine);
        assert_eq!(ok.ws, repo_key);
        assert_eq!(ok.tags, info.tags);
        assert_eq!(ok.files.len(), 4);
        assert_eq!(ok.files[1].orig.as_deref(), Some("src/b.js"));
        for f in &ok.files {
            let chunk = f.chunk.unwrap();
            if let (Some(oid), Some(size)) = (&f.oid, f.size) {
                let ids = syncfmt::plan_blob(&key, oid, size, chunk).ids;
                assert_eq!(f.objs.as_ref(), Some(&ids), "{}", f.path);
            }
            if let Some(b) = &f.base {
                let ids = syncfmt::plan_blob(&key, &b.oid, b.size, chunk).ids;
                assert_eq!(b.objs.as_ref(), Some(&ids), "{}", f.path);
            }
        }
        for p in list_of(fx, "badPaths").filter_map(Value::as_str) {
            assert!(!syncfmt::valid_path(p), "{p:?}");
            let mut bad = edits.clone();
            bad["files"][0]["path"] = json!(p);
            let refused = parse_edit(&bad, etag, &objs, web, &tag_of);
            assert_eq!(refused, Err("a file of it is not valid"), "{p:?}");
        }
        for p in list_of(fx, "goodPaths").filter_map(Value::as_str) {
            assert!(syncfmt::valid_path(p), "{p:?}");
        }
        assert_eq!(list_of(fx, "badPaths").count(), 14);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_overlay_spills_over_8_kib() {
        let seal = |plain: &[u8]| -> Result<Vec<u8>, SvcError> { Ok(plain.to_vec()) };
        let root = json!({"v": 1, "kind": "tree"});
        let small = vec![json!(["a.txt", "put", "100644", A_OID, 6, "k"])];
        let (sealed, body, spill) = with_overlay(root.clone(), small, &seal).unwrap();
        assert!(spill.is_none());
        assert_eq!(body["overlay"]["files"][0][0], "a.txt");
        assert!(sealed.len() <= ROOT_TARGET);
        let big: Vec<Value> = (0..200)
            .map(|i| {
                let path = format!("src/folder/file-{i:04}.txt");
                json!([path, "put", "100644", A_OID, 6, "k"])
            })
            .collect();
        let (sealed, body, spill) = with_overlay(root, big, &seal).unwrap();
        let (o, text) = spill.unwrap();
        assert!(sealed.len() <= ROOT_TARGET);
        assert_eq!(body["overlay"]["o"], o.as_str());
        assert_eq!(body["overlay"]["size"], text.len());
        let start = "{\"v\":1,\"kind\":\"overlay\",\"files\":[[\"src/folder/file-0000.txt\"";
        assert!(text.starts_with(start), "{text}");
        assert_eq!(o, format!("overlay:{}", hex(&sha256(text.as_bytes()))));
        let rows = overlay_rows(
            &[OEntry {
                path: "gone.txt".to_string(),
                op: "delete".to_string(),
                ..OEntry::default()
            }],
            &|_: &str| true,
        );
        assert_eq!(
            rows[0],
            json!(["gone.txt", "delete", null, null, null, null])
        );
    }

    #[test]
    fn what_is_kept_and_the_hysteresis() {
        let item = |o: &str, s: u64| (o.to_string(), s);
        let a = PlanTree {
            changed: 2,
            first: vec![item("a1", 100)],
            second: vec![item("a2", 100)],
            rest: vec![item("a3", 50), item("a4", 300)],
        };
        let b = PlanTree {
            changed: 1,
            first: vec![item("b1", 100)],
            second: Vec::new(),
            rest: vec![item("b3", 10)],
        };
        let trees = [b, a];
        // Overlay content and its HEAD versions first (newest project first), then the rest.
        let kept = plan_kept(&trees, &HashSet::new(), 606, true, 1000);
        assert_eq!(kept, set(&["a1", "a2", "b1", "a3"]));
        // The last set stays while it is at most 10% over the budget.
        let prev = set(&["a1", "a2", "b1", "a3", "a4"]);
        assert_eq!(plan_kept(&trees, &prev, 900, true, 1000), prev);
        // More than 10% over: planned again.
        let again = plan_kept(&trees, &prev, 800, true, 1000);
        assert_eq!(again, set(&["a1", "a2", "b1", "a3", "b3"]));
        // The vault above 85%: nothing new.
        let only = plan_kept(&trees, &set(&["a3"]), 10_000, false, 1000);
        assert_eq!(only, set(&["a3"]));
        // The budget: half the quota shared by the computers with an index.
        let usage = json!({"vault": {"used": 0, "quota": 1000}});
        assert_eq!(budget_limit(&usage, 2), 250);
        assert_eq!(budget_limit(&usage, 0), 500);
        assert_eq!(cost(0, 1000), 64);
        assert_eq!(cost(2500, 1000), 2500 + 3 * 64);
        // The input of one tree.
        let cache = TreeCache {
            files: vec![
                ("a".into(), "100644".into(), "o1".into(), 9, "k".into()),
                ("b".into(), "100644".into(), "o2".into(), 3, "k".into()),
                ("c".into(), "100644".into(), "o3".into(), 1, "binary".into()),
            ],
            overlay: vec![OEntry {
                path: "a".into(),
                op: "put".into(),
                mode: Some("100644".into()),
                oid: Some("o4".into()),
                size: Some(5),
                flag: "k".into(),
            }],
            ..TreeCache::default()
        };
        let p = plan_input(7, &cache);
        assert_eq!(p.first, vec![item("o4", 5)]);
        assert_eq!(p.second, vec![item("o1", 9)]);
        assert_eq!(p.rest, vec![item("o2", 3)]);
    }

    #[test]
    fn stable_pin_sets_and_delta_sets() {
        let now = 10 * DAY_MS;
        let must = [id('f', 1), id('f', 2)];
        let base: BTreeSet<String> = (0..4).map(|n| id('0', n)).chain([id('e', 9)]).collect();
        // First: every non-empty set is built.
        let first = plan_pins(&must, &[], &base, &[], &[], now);
        assert_eq!(first.rebuild.iter().filter(|r| **r).count(), 2);
        assert_eq!(first.shards[0].len(), 4);
        assert_eq!(first.shards[7], vec![id('e', 9)]);
        assert_eq!(first.objs, must);
        assert!(first.delta.is_empty());
        // A new id within 24 h: the sets stay, the id goes into objs.
        let at = [now - 3_600_000; SHARDS];
        let mut more = base.clone();
        more.insert(id('1', 7));
        let next = plan_pins(&must, &[], &more, &first.shards, &at, now);
        assert!(next.rebuild.iter().all(|r| !*r));
        assert_eq!(next.objs, vec![id('f', 1), id('f', 2), id('1', 7)]);
        // 24 h later it is rebuilt.
        let later = plan_pins(&must, &[], &more, &first.shards, &at, now + DAY_MS);
        assert!(later.rebuild[0]);
        assert_eq!(later.shards[0].len(), 5);
        assert_eq!(later.objs, must);
        // More than 20% no longer kept: rebuilt now.
        let old = [(0..10).map(|n| id('0', n)).collect::<Vec<String>>()];
        let kept: BTreeSet<String> = (0..7).map(|n| id('0', n)).collect();
        let stale = plan_pins(&[], &[], &kept, &old, &at, now);
        assert!(stale.rebuild[0]);
        let fine: BTreeSet<String> = (0..8).map(|n| id('0', n)).collect();
        assert!(!plan_pins(&[], &[], &fine, &old, &at, now).rebuild[0]);
        // objs hold 256; the rest go into delta sets.
        let mut wide = base.clone();
        wide.extend((100..400).map(|n| id('0', n)));
        let over = [id('a', 1)];
        let p = plan_pins(&must, &over, &wide, &first.shards, &at, now);
        assert_eq!(p.objs.len(), OBJS_MAX);
        assert_eq!(p.objs[2], id('a', 1));
        assert_eq!(p.delta.len(), 1);
        assert_eq!(p.delta[0].len(), 2 + 1 + 300 - OBJS_MAX);
        // Beyond 4 delta sets the changed sets are rebuilt now.
        let mut huge = base.clone();
        huge.extend((1000..1000 + 4 * DELTA_IDS + 500).map(|n| id('0', n)));
        let p = plan_pins(&must, &[], &huge, &first.shards, &at, now);
        assert!(p.rebuild[0]);
        assert!(p.delta.is_empty());
        assert_eq!(shard_of(&id('0', 1)), 0);
        assert_eq!(shard_of(&id('f', 1)), 7);
        assert_eq!(shard_of(&id('9', 1)), 4);
    }

    fn ack(tag: &str, done: bool, files: usize, at: u64) -> Ack {
        let how = if done { "saved" } else { "waiting" };
        let dir = "p".repeat(200);
        let file = |i: usize| AckFile {
            path: format!("{dir}/{i:05}.txt"),
            how: how.to_string(),
            ..AckFile::default()
        };
        let files = (0..files).map(file).collect();
        Ack {
            tag: tag.to_string(),
            seq: 1,
            at,
            done,
            files,
        }
    }

    #[test]
    fn the_index_fits_64_kib() {
        let seal = |plain: &[u8]| -> Result<Vec<u8>, SvcError> { Ok(plain.to_vec()) };
        let head = json!({"v": 1, "kind": "webidx"});
        let projects: Vec<Value> = (0..40)
            .map(|i| json!({"key": format!("{i:016x}"), "name": "n".repeat(1700)}))
            .collect();
        let (t1, t2) = (ack("t1", true, 70, 1), ack("t2", false, 100, 2));
        let acks = vec![t1, t2, ack("t3", true, 5, 3)];
        let (sealed, body) = fit_idx(&head, projects, acks, &seal).unwrap();
        assert!(sealed.len() <= BODY_MAX);
        let list = body["acks"].as_array().unwrap();
        assert_eq!(list.len(), 1, "done acks go first");
        assert_eq!(list[0]["tag"], "t2");
        let listed = list[0]["files"].as_array().unwrap();
        assert_eq!(listed.len(), ACK_FILES_LESS);
        assert_eq!(list[0]["more"], 100 - ACK_FILES_LESS);
        let kept = body["projects"].as_array().unwrap();
        assert!(kept.len() < 40 && !kept.is_empty());
        assert_eq!(kept[0]["key"], format!("{:016x}", 0));
        // A small index keeps everything, 64 files per ack.
        let small = vec![ack("t4", false, 70, 1)];
        let (_, body) = fit_idx(&head, Vec::new(), small, &seal).unwrap();
        let listed = body["acks"][0]["files"].as_array().unwrap();
        assert_eq!(listed.len(), ACK_FILES);
        assert_eq!(body["acks"][0]["more"], 6);
        // At most 32 acks, 30 days.
        let ms = 100 * DAY_MS;
        let mut many: Vec<Ack> = (0..40)
            .map(|i| ack(&format!("t{i}"), true, 0, ms - 40 + i))
            .collect();
        many.push(ack("old", true, 0, ms - 31 * DAY_MS));
        prune_acks(&mut many, ms);
        assert_eq!(many.len(), ACKS_MAX);
        assert_eq!(many[0].tag, "t8");
        assert!(many.iter().all(|a| a.tag != "old"));
    }

    #[test]
    fn who_applies_an_edit() {
        assert_eq!(who_applies(true, false, true, true, false), Role::Owner);
        assert_eq!(who_applies(false, false, false, false, false), Role::Leave);
        assert_eq!(who_applies(false, true, true, true, false), Role::Wait);
        assert_eq!(who_applies(false, true, false, true, false), Role::Peer);
        assert_eq!(who_applies(false, true, true, false, false), Role::Peer);
        assert_eq!(who_applies(false, true, true, true, true), Role::Peer);
        // The choice: copies; before a rotation only clean files are written; another branch:
        // copies only.
        let (normal, reset, main) = (Mode::Normal, Mode::Reset, Some("main"));
        assert_eq!(edit_choice(normal, main, "main"), syncget::COPY);
        assert_eq!(edit_choice(reset, main, "main"), syncget::COPY_CLEAN);
        assert_eq!(edit_choice(normal, Some("dev"), "main"), syncget::COPY_ALL);
        assert_eq!(edit_choice(reset, None, "main"), syncget::COPY_ALL);
        // A detached HEAD here and in the tree the website edited.
        assert_eq!(edit_choice(normal, None, ""), syncget::COPY);
    }

    #[test]
    fn seqs_acks_and_outcomes() {
        let paths = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        let prev = EditRec {
            seq: 5,
            files: vec![
                AckFile {
                    path: "a".into(),
                    how: "saved".into(),
                    ..AckFile::default()
                },
                waiting("b", None, "missing"),
            ],
            ..EditRec::default()
        };
        assert_eq!(edit_paths(4, Some(5), Some(&prev), &paths), None);
        let retry = edit_paths(5, Some(5), Some(&prev), &paths);
        assert_eq!(retry, Some(vec!["b".to_string(), "c".to_string()]));
        let newer = edit_paths(6, Some(5), Some(&prev), &paths);
        assert_eq!(newer, Some(paths.clone()));
        assert_eq!(edit_paths(1, None, None, &paths), Some(paths.clone()));
        // Another computer's final acks cover a path (same oid only).
        let idx = json!({"acks": [
            {"tag": "t", "files": [
                {"path": "a", "how": "copy", "oid": A_OID},
                {"path": "b", "how": "waiting", "why": "odd"},
                {"path": "c", "how": "kept"},
            ]},
            {"tag": "u", "files": [{"path": "d", "how": "saved"}]},
        ]});
        let covered = acked(&idx, "t");
        assert_eq!(covered.len(), 2);
        assert_eq!(covered["a"].as_deref(), Some(A_OID));
        assert_eq!(covered["c"], None);
        // The ack words.
        assert_eq!(how_of("applied", "clean"), ("saved", None));
        assert_eq!(how_of("applied", "deleted"), ("saved", None));
        assert_eq!(how_of("applied", "merge"), ("merged", None));
        assert_eq!(how_of("applied", "copy"), ("copy", None));
        assert_eq!(how_of("skipped", "have"), ("same", None));
        assert_eq!(how_of("skipped", "kept"), ("kept", None));
        assert_eq!(how_of("skipped", "expired"), ("waiting", Some("missing")));
        let sparse = "outside your sparse checkout";
        assert_eq!(how_of("skipped", sparse), ("waiting", Some("sparse")));
        assert_eq!(how_of("skipped", "odd"), ("waiting", Some("odd")));
        assert_eq!(how_of("conflicts", ""), ("waiting", Some("odd")));
        let saved = AckFile {
            how: "saved".into(),
            ..AckFile::default()
        };
        assert!(all_done(std::slice::from_ref(&saved)));
        assert!(!all_done(&[saved, waiting("x", None, "orphan")]));
        let copy = copy_rel("src/a.js", "/r/src/a (website 2024-12-25 1400).js");
        assert_eq!(copy.as_deref(), Some("src/a (website 2024-12-25 1400).js"));
        let copy = copy_rel("a.js", "/r/a (website S).js");
        assert_eq!(copy.as_deref(), Some("a (website S).js"));
    }

    #[test]
    fn a_body_sent_again_keeps_what_was_applied() {
        let entry = |path: &str, oid: &str, base: &str| -> FileEntry {
            let v = json!({"path": path, "op": "put", "mode": "100644", "oid": oid, "size": 6,
                           "base": {"oid": base, "size": 5}});
            serde_json::from_value(v).unwrap()
        };
        let (o1, o2) = ("1".repeat(40), "2".repeat(40));
        let first = EditBody {
            seq: 5,
            files: vec![entry("a", A_OID, &o1), entry("b", A_OID, &o1)],
            ..EditBody::default()
        };
        let mark = |p: &str| (p.to_string(), entry_mark(&first, p).unwrap());
        let prev = EditRec {
            seq: 5,
            files: vec![
                AckFile {
                    path: "a".into(),
                    how: "saved".into(),
                    oid: Some(A_OID.into()),
                    ..AckFile::default()
                },
                waiting("b", Some(A_OID.into()), "missing"),
            ],
            marks: BTreeMap::from([mark("a"), mark("b")]),
            ..EditRec::default()
        };
        // Sent again as it was: kept. Still waiting, new here, or on another base (changed again
        // after the computer's newer text came back): applied.
        let again = EditBody {
            seq: 6,
            files: vec![
                entry("a", A_OID, &o1),
                entry("b", A_OID, &o1),
                entry("c", A_OID, &o1),
            ],
            ..EditBody::default()
        };
        let kept = applied_before(Some(&prev), &again);
        assert_eq!(kept, vec![prev.files[0].clone()]);
        let rebased = EditBody {
            seq: 6,
            files: vec![entry("a", A_OID, &o2)],
            ..EditBody::default()
        };
        assert!(applied_before(Some(&prev), &rebased).is_empty());
        assert!(applied_before(None, &again).is_empty());
        assert_eq!(entry_mark(&again, "d"), None);
        // A key rotation: the body comes again under a new tag. What was applied with the old
        // key for that browser in that checkout stays; another browser's or checkout's does not.
        let old = EditRec {
            browser: WEB.into(),
            top: "/r/p".into(),
            ..prev.clone()
        };
        let carried = [old.clone()];
        assert!(carried_again(&carried, &again, "/r/p").is_empty());
        let resent = EditBody {
            machine: WEB.into(),
            ..again
        };
        let kept_old = carried_again(&carried, &resent, "/r/p");
        assert_eq!(kept_old, vec![prev.files[0].clone()]);
        assert!(carried_again(&carried, &resent, "/r/q").is_empty());
        // Carried at the rotation: once each, 30 days.
        let mut f = WebFile::default();
        f.edits.insert("t1".into(), old.clone());
        f.edits.insert("t2".into(), EditRec::default());
        let at = old.at;
        carry(&mut f, at);
        carry(&mut f, at);
        assert_eq!(f.carried, vec![old]);
        carry(&mut f, at + ACK_KEEP_MS);
        assert!(f.carried.is_empty());
        // A ref that is gone: its edit is forgotten (an applied one a day later), and what was
        // applied of it is carried, so a body sent again after a rotation keeps that outcome.
        let applied = EditRec {
            state: "applied".into(),
            at: 1_000,
            ..prev
        };
        let mut f = WebFile::default();
        f.edits.insert("t1".into(), applied.clone());
        f.edits.insert("t2".into(), EditRec::default());
        let none: HashSet<&str> = HashSet::new();
        assert!(forget_edits(&mut f, &none, 1_000));
        assert_eq!(f.edits.keys().collect::<Vec<_>>(), ["t1"]);
        assert!(f.carried.is_empty());
        assert!(!forget_edits(&mut f, &none, 2_000));
        assert!(forget_edits(&mut f, &none, 1_000 + EDIT_SHOW_MS));
        assert!(f.edits.is_empty());
        assert_eq!(f.carried, vec![applied]);
    }

    #[test]
    fn the_objects_of_a_batch_are_looked_for_together() {
        let (core, base) = test_core("web-have");
        let key = crate::synckey::test_key();
        let web = Web::default();
        let fake = Fake::default();
        let mut cx = cx(&core, &web, &fake, &key);
        cx.mode = Mode::Flush;
        let objects = [("o1", "one".as_bytes()), ("o2", "two".as_bytes())];
        let mut up = BTreeSet::new();
        assert!(send_all(&cx, &objects, &mut up).unwrap());
        assert_eq!(*lock(&fake.haves), 1);
        assert_eq!(up, BTreeSet::from(["o1".to_string(), "o2".to_string()]));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A `webedits` body as a browser writes it (one new file).
    fn edit_body(key: &SyncKey, tree: &str) -> (Value, Vec<String>) {
        let objs = syncfmt::plan_blob(key, A_OID, 6, syncfmt::LIVE_CHUNK).ids;
        let body = json!({
            "v": 1, "kind": "webedits", "seq": 9, "at": 5,
            "stream": {"machine": WEB, "name": "Firefox", "wt": &tree[..16], "branch": "main"},
            "repo": {"hash": "sha1"},
            "target": {"tree": tree, "machine": TEST_MACHINE, "ws": "w1", "tags": [], "n": 3},
            "files": [{"path": "a.txt", "op": "put", "mode": "100644", "oid": A_OID, "size": 6,
                       "chunk": syncfmt::LIVE_CHUNK, "objs": objs}],
        });
        (body, objs)
    }

    #[test]
    fn edits_are_checked() {
        let key = crate::synckey::test_key();
        let tag_of = |label: &str| key.vault_tag(label);
        let tree = key.vault_tag(&tree_label(TEST_MACHINE, "0123456789abcdef"));
        let tag = key.vault_tag(&edits_label(WEB, &tree));
        let (body, objs) = edit_body(&key, &tree);
        let ok = parse_edit(&body, &tag, &objs, WEB, &tag_of).unwrap();
        assert_eq!((ok.seq, ok.branch.as_str(), ok.files.len()), (9, "main", 1));
        assert_eq!(ok.wt, &tree[..16]);
        // Another tag, another writer, other objects, too many files.
        assert!(parse_edit(&body, &tree, &objs, WEB, &tag_of).is_err());
        assert!(parse_edit(&body, &tag, &objs, "web_ffffffffffffffffffff", &tag_of).is_err());
        assert!(parse_edit(&body, &tag, &[], WEB, &tag_of).is_err());
        let mut wide = body.clone();
        let file = wide["files"][0].clone();
        let many: Vec<Value> = (0..=EDIT_FILES_MAX)
            .map(|i| {
                let mut f = file.clone();
                f["path"] = json!(format!("f{i}.txt"));
                f
            })
            .collect();
        wide["files"] = json!(many);
        assert!(parse_edit(&wide, &tag, &objs, WEB, &tag_of).is_err());
        let mut bad = body;
        bad["files"][0]["path"] = json!("../x");
        assert!(parse_edit(&bad, &tag, &objs, WEB, &tag_of).is_err());
    }

    /// A `webedits` body that deletes `path` (no objects).
    fn delete_body(tree: &str, path: &str) -> Value {
        json!({
            "v": 1, "kind": "webedits", "seq": 9, "at": 5,
            "stream": {"machine": WEB, "name": "Firefox", "wt": &tree[..16], "branch": "main"},
            "repo": {"hash": "sha1"},
            "target": {"tree": tree, "machine": TEST_MACHINE, "ws": "w1", "tags": [], "n": 3},
            "files": [{"path": path, "op": "delete"}],
        })
    }

    #[test]
    fn edits_of_devices_never_seen_and_bodies_that_cannot_be_read() {
        let (core, base) = test_core("web-stray");
        let key = crate::synckey::test_key();
        let web = Web::default();
        let fake = Fake {
            dev: "s_new".to_string(),
            ..Fake::default()
        };
        {
            let mut st = lock(&web.st);
            st.loaded = true;
            st.file.on = true;
        }
        let tree = key.vault_tag(&tree_label(TEST_MACHINE, "0123456789abcdef"));
        let other = key.vault_tag(&tree_label(TEST_MACHINE, "fedcba9876543210"));
        let good = key.vault_tag(&edits_label(WEB, &tree));
        let odd = key.vault_tag(&edits_label(WEB, &other));
        let wrong = key.vault_tag(&edits_label(WEB, &"c".repeat(32)));
        // An edit, one with a path that is not valid, one under a tag its ids do not give.
        let bodies = [
            (&good, delete_body(&tree, "a.txt")),
            (&odd, delete_body(&other, "git~1")),
            (&wrong, delete_body(&tree, "b.txt")),
        ];
        for (tag, v) in &bodies {
            lock(&fake.refs).insert(tag.to_string(), (1, json_bytes(v)));
        }
        let entry = |tag: &str, dev: &str| syncnet::VaultEntry {
            tag: tag.to_string(),
            ver: 1,
            dev: dev.to_string(),
            ..syncnet::VaultEntry::default()
        };
        let pc = syncnet::VaultMachine {
            machine_id: "01JF0000000000000000000000".to_string(),
            dev: "s_pc".to_string(),
            ..syncnet::VaultMachine::default()
        };
        let refs = [&good, &odd, &wrong].map(|t| entry(t, "s_new"));
        let listing = VaultListing {
            web: true,
            refs: refs.to_vec(),
            machines: vec![pc],
            ..VaultListing::default()
        };
        // What was applied of the body before the one that cannot be read stays with it.
        let applied = AckFile {
            path: "a.txt".to_string(),
            how: "copy".to_string(),
            ..AckFile::default()
        };
        let before = EditRec {
            seq: 4,
            state: "applied".to_string(),
            files: vec![applied.clone()],
            marks: BTreeMap::from([("a.txt".to_string(), "put".to_string())]),
            free: true,
            ..EditRec::default()
        };
        lock(&web.st).file.edits.insert(odd.clone(), before);
        let cx = cx(&core, &web, &fake, &key);
        edits_pass(&cx, &listing, false, false).unwrap();
        let st = lock(&web.st);
        // Its tag is the one its ids give: an edit of that browser (no checkout here: orphan).
        let e = &st.file.edits[&good];
        assert_eq!((e.state.as_str(), e.browser.as_str()), ("orphan", WEB));
        assert_eq!(e.name, "Firefox");
        assert_eq!(st.strays[&good], (1, true));
        // Under another tag: not an edit, not read again at that version.
        assert!(!st.file.edits.contains_key(&wrong));
        assert_eq!(st.strays[&wrong], (1, false));
        // A body that cannot be read: kept, and every path it names is acked as waiting.
        let rec = &st.file.edits[&odd];
        assert_eq!((rec.state.as_str(), rec.seq), ("unreadable", 9));
        assert!(!rec.free);
        assert_eq!(rec.files, [applied]);
        assert_eq!(rec.marks.len(), 1);
        let ack = st.file.acks.iter().find(|a| a.tag == odd).unwrap();
        assert_eq!((ack.seq, ack.done), (9, false));
        assert_eq!(ack.files, [waiting("git~1", None, "unreadable")]);
        assert!(st.idx_due.is_some());
        let next = edit_refs(&st, &listing, &HashMap::new(), EDITS_PER_PASS);
        assert_eq!(next, std::slice::from_ref(&good));
        drop(st);
        // At most 4 new ones a pass, the verdicts kept per version, never a computer's refs.
        let each = |i: usize| entry(&format!("t{i}"), "s_new");
        let mut more: Vec<syncnet::VaultEntry> = (0..7).map(each).collect();
        more.push(entry("pc", "s_pc"));
        more.push(entry("known", "s_known"));
        let listing = VaultListing {
            refs: more,
            ..listing
        };
        let mut st = State::default();
        st.strays.insert("t0".to_string(), (1, false));
        st.strays.insert("t1".to_string(), (1, true));
        st.strays.insert("t2".to_string(), (0, false));
        let mut devs = HashMap::new();
        devs.insert("s_known".to_string(), (WEB.to_string(), String::new()));
        let picked = edit_refs(&st, &listing, &devs, EDITS_PER_PASS);
        assert_eq!(picked, ["t1", "t2", "t3", "t4", "t5", "known"]);
        assert_eq!(edit_refs(&st, &listing, &devs, 2), ["t1", "t2"]);
        // The ref read longest ago goes last: the same unfinished ones never take every pass.
        st.looked.insert("t1".to_string(), (1, Instant::now()));
        assert_eq!(edit_refs(&st, &listing, &devs, 2), ["t2", "t3"]);
        // Read at another version (a newer body came since): as if never read.
        st.looked.insert("t1".to_string(), (0, Instant::now()));
        assert_eq!(edit_refs(&st, &listing, &devs, 2), ["t1", "t2"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn finished_edits_are_deleted_after_the_ack() {
        let (core, base) = test_core("web-free");
        let key = crate::synckey::test_key();
        let edit_tag = key.vault_tag(&edits_label(WEB, &"a".repeat(32)));
        for full in [false, true] {
            let web = Web::default();
            let fake = Fake {
                full,
                ..Fake::default()
            };
            lock(&fake.refs).insert(edit_tag.clone(), (3, json_bytes(&json!({"seq": 7}))));
            {
                let mut st = lock(&web.st);
                st.loaded = true;
                st.file.on = true;
                let rec = EditRec {
                    ver: 3,
                    seq: 7,
                    state: "applied".into(),
                    free: true,
                    ..EditRec::default()
                };
                st.file.edits.insert(edit_tag.clone(), rec);
            }
            let cx = cx(&core, &web, &fake, &key);
            let listing = fake.listing().unwrap();
            let result = idx_pass(&cx, &listing);
            assert_eq!(result.is_err(), full, "{result:?}");
            assert_eq!(*lock(&fake.deleted), [(edit_tag.clone(), 3)], "full={full}");
            assert!(!lock(&web.st).file.edits[&edit_tag].free);
            if !full {
                let idx_tag = key.vault_tag(&idx_label(TEST_MACHINE));
                let (ver, body) = lock(&fake.refs)[&idx_tag].clone();
                assert_eq!(ver, 1);
                let v: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["kind"], "webidx");
                assert_eq!(v["on"], true);
                assert_eq!(lock(&web.st).file.idx.ver, 1);
            }
        }
        // E_STALE: the same seq is deleted at its new version, a newer one stays.
        let fake = Fake::default();
        lock(&fake.refs).insert(edit_tag.clone(), (4, json_bytes(&json!({"seq": 7}))));
        free_edit(&fake, &edit_tag, 3, 7).unwrap();
        assert_eq!(*lock(&fake.deleted), [(edit_tag.clone(), 4)]);
        lock(&fake.refs).insert(edit_tag.clone(), (6, json_bytes(&json!({"seq": 8}))));
        free_edit(&fake, &edit_tag, 5, 7).unwrap();
        assert!(lock(&fake.refs).contains_key(&edit_tag));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn turning_off_puts_the_index_and_spares_tags_in_use() {
        let (core, base) = test_core("web-off");
        let key = crate::synckey::test_key();
        let web = Web::default();
        let fake = Fake::default();
        let idx_tag = key.vault_tag(&idx_label(TEST_MACHINE));
        let tree = key.vault_tag(&tree_label(TEST_MACHINE, "0123456789abcdef"));
        let other = key.vault_tag(&tree_label(TEST_MACHINE, "fedcba9876543210"));
        lock(&fake.refs).insert(idx_tag.clone(), (1, b"{}".to_vec()));
        lock(&fake.refs).insert(tree.clone(), (2, b"{}".to_vec()));
        {
            let mut st = lock(&web.st);
            st.loaded = true;
            st.file.off_at = Some(now_ms());
            st.file.idx = IdxRec {
                tag: idx_tag.clone(),
                ver: 1,
                on: true,
                ..IdxRec::default()
            };
            let rec = TreeRec {
                tag: tree.clone(),
                ver: 2,
                ..TreeRec::default()
            };
            st.file.trees.insert("k".to_string(), rec);
        }
        let cx = cx(&core, &web, &fake, &key);
        let listing = fake.listing().unwrap();
        // An index that was put before is put again with `on:false`, once.
        off_pass(&cx, &mut Work::default(), &listing).unwrap();
        let (ver, body) = lock(&fake.refs)[&idx_tag].clone();
        assert_eq!(ver, 2);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["on"], false);
        assert!(lock(&web.st).file.off_done);
        assert_eq!(lock(&web.st).file.gone.len(), 1);
        // The tree's tag was put again before its delete ran: only the unused tag goes.
        {
            let mut st = lock(&web.st);
            let rec = TreeRec {
                tag: tree.clone(),
                ver: 3,
                ..TreeRec::default()
            };
            st.file.trees.insert("k".to_string(), rec);
            add_gone(&mut st.file, other.clone(), 1);
        }
        lock(&fake.refs).insert(tree.clone(), (3, b"{}".to_vec()));
        lock(&fake.refs).insert(other.clone(), (1, b"{}".to_vec()));
        drop_gone(&cx, DROPS_PER_PASS).unwrap();
        assert!(lock(&fake.refs).contains_key(&tree));
        assert_eq!(*lock(&fake.deleted), [(other, 1)]);
        assert!(lock(&web.st).file.gone.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn runs_and_batches() {
        let now = Instant::now();
        let mut run = Run::default();
        assert!(!run.due(now, false));
        assert!(run.due(now, true));
        run.touch(now);
        assert!(run.dirty());
        assert!(!run.due(now, false));
        assert!(run.due(now + QUIET, false));
        run.settled(now + Duration::from_secs(1), now + QUIET);
        assert!(!run.dirty());
        run.fast = Some(now + QUIET);
        assert!(!run.due(now + QUIET + FAST, false), "60 s between puts");
        assert!(run.due(now + QUIET + SPACING, false));
        let items: Vec<(String, u64)> = [5, 5, 5, 20].map(|s| ("o".to_string(), s)).to_vec();
        let b = batches(&items, 10);
        assert_eq!(b.iter().map(|x| x.len()).collect::<Vec<_>>(), [2, 1, 1]);
    }
}
