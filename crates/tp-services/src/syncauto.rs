//! Auto-sync (Continue on this Mac): linked working copies of one repository on two computers. The
//! active side uploads (debounced) what changes; the other side gets the peer's uploads when every
//! file can be taken without a choice. Never writes over a local change, a conflict or an unsaved
//! editor: those pause the link and say why.
//!
//! The links live in `<data>/sync/links.json`; the thread `sync-auto` works on them every 15 s
//! (every 5 minutes once a link was idle for 10 minutes; the links' looks are staggered), and
//! sooner after file activity in a linked folder (3 s of quiet, at most 20 s of postponement), a
//! finished fetch, `sync.hold`, `sync.link` and `sync.auto`. The lock `Core::auto` is a leaf: it
//! is never held while running git, using the network or emitting.
//!
//! The unsaved editor buffers of a linked folder go along (`buffers` records): the peer restores
//! them as another computer's buffers, never into a file and never over its own editors'.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::buffer::{self, ForeignBuffer};
use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::git;
use crate::gitparse::Entry;
use crate::params::{opt_bool, opt_str, req_str};
use crate::svccore::{Caller, Core, Workspace};
use crate::syncget::{self, ApplyReq};
use crate::syncgit::{self, HashMode, RepoRef};
use crate::synckey::SyncKey;
use crate::syncstore::{self, StreamState, UploadMark};
use crate::syncup::{self, BufferUp, Cand, Op, UploadCtx, UploadReq};
use crate::util::{atomic_write, display, hex, load_json, lock, now_ms, path_starts_with, sha256};
use crate::workspace::valid_ws;

const LINKS_FILE: &str = "links.json";
/// Links per computer.
const MAX_LINKS: usize = 128;
/// Paths per `sync.hold`.
const MAX_HOLD_PATHS: usize = 1000;
const MAX_PATH_LEN: usize = 4096;
/// A peer's display name, in characters.
const NAME_MAX: usize = 64;
/// Every link is looked at this often …
const TICK: Duration = Duration::from_secs(15);
/// … and this often once nothing happened on it for `IDLE_AFTER` (activity and fetches still
/// bring a look at once).
const IDLE_TICK: Duration = Duration::from_secs(300);
const IDLE_AFTER: Duration = Duration::from_secs(600);
/// Unsaved buffers uploaded per link: each at most 1 MiB, 8 MiB together (newest first).
const BUFFER_UP_MAX: u64 = 1024 * 1024;
const BUFFERS_UP_TOTAL: u64 = 8 * 1024 * 1024;
/// The worker checks for due work this often.
const SLICE: Duration = Duration::from_secs(1);
/// Changes are uploaded once the folder has been quiet (and the changes stable) this long …
const QUIET: Duration = Duration::from_secs(3);
/// … or once activity has postponed them this long.
const POSTPONE_MAX: Duration = Duration::from_secs(20);
/// `sync.auto {now}` waits this long for a busy repository.
const NOW_WAIT: Duration = Duration::from_secs(60);
const BUSY_RETRY: Duration = Duration::from_millis(500);
/// Offline, rate limited or full: the next try after 60 s, then every 5 minutes.
const BACKOFF_FIRST: Duration = Duration::from_secs(60);
const BACKOFF_NEXT: Duration = Duration::from_secs(300);
/// The oids this computer uploaded, per path (the newest ones).
const MINE_KEEP: usize = 8;
const MINE_PATHS_MAX: usize = 5000;
const GONE: &str = "the folder is gone";
const OTHER_REPO: &str = "the folder holds another repository now";
const NO_TAGS: &str = "Upload needs a first commit or a remote";
const NOT_LINKED: &str = "this folder is not linked to another computer";
const TOO_MANY: &str = "too many linked folders (at most 128): stop syncing one first";
const OTHER_PEER: &str = "this repository is linked to another computer";

/// One linked repository of a workspace (`links.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LinkRec {
    pub ws: String,
    /// The repository's top folder.
    pub top: String,
    pub repo_key: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub branch: Option<String>,
    pub peer_machine: String,
    #[serde(default)]
    pub peer_name: String,
    #[serde(default)]
    pub peer_ws: Option<String>,
    #[serde(default)]
    pub since: u64,
    #[serde(default)]
    pub last_up: Option<u64>,
    #[serde(default)]
    pub last_get: Option<u64>,
    /// The peer's stream version (id, at) last taken or found to hold nothing new.
    #[serde(default)]
    pub last_stream: Option<(String, u64)>,
}

impl LinkRec {
    fn key(&self) -> String {
        link_key(&self.ws, &self.repo_key)
    }
}

fn link_key(ws: &str, repo_key: &str) -> String {
    format!("{ws}\n{repo_key}")
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LinksFile {
    #[serde(default)]
    v: u32,
    #[serde(default)]
    links: Vec<LinkRec>,
}

/// What a link is doing (`Link.state`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Uploading,
    Getting,
    Conflict,
    Held,
    Branch,
    Offline,
    NoServer,
    Error,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Uploading => "uploading",
            State::Getting => "getting",
            State::Conflict => "conflict",
            State::Held => "held",
            State::Branch => "branch",
            State::Offline => "offline",
            State::NoServer => "noserver",
            State::Error => "error",
        }
    }

    /// Set by the Get step: only the Get step (or nothing new from the peer) clears it.
    fn get_pause(self) -> bool {
        matches!(self, State::Conflict | State::Held | State::Branch)
    }

    /// The server or the folder: any successful step clears it.
    fn net_pause(self) -> bool {
        matches!(self, State::Offline | State::NoServer | State::Error)
    }
}

/// What a link stopped at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Pause {
    state: State,
    /// The error code behind it ("" when none).
    code: &'static str,
    detail: Option<String>,
    paths: Vec<String>,
}

impl Pause {
    fn new(state: State, detail: Option<String>, paths: Vec<String>) -> Pause {
        Pause {
            state,
            code: "",
            detail,
            paths,
        }
    }

    fn error(detail: &str) -> Pause {
        Pause::new(State::Error, Some(detail.to_string()), Vec::new())
    }

    fn of(e: &SvcError) -> Pause {
        let state = match e.code {
            "E_SYNC_NOSERVER" => State::NoServer,
            "E_SYNC_OFFLINE" | "E_RATE" => State::Offline,
            _ => State::Error,
        };
        Pause {
            state,
            code: e.code,
            detail: Some(e.message.clone()),
            paths: Vec::new(),
        }
    }
}

/// Why a step did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    /// Another Upload or Get holds the repository: next time.
    Busy,
    /// Nothing to change (a comparison still running).
    Same,
    Pause(Pause),
}

impl Stop {
    fn of(e: &SvcError) -> Stop {
        if e.code == "E_BUSY" {
            return Stop::Busy;
        }
        Stop::Pause(Pause::of(e))
    }
}

/// What the Upload step did: the number of files uploaded, `None` when nothing was sent.
type UpResult = Result<Option<usize>, Stop>;
type GetResult = Result<GetDone, Stop>;

/// What the Get step did.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GetDone {
    /// Not looked at (no stream, or the same version as last time).
    NotRun,
    /// Nothing to take and nothing in the way.
    Clear,
    /// Files (or commits) were taken; `pause` when some could not be.
    Took { files: usize, pause: Option<Pause> },
}

/// The steps due for a link now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Due {
    up: bool,
    get: bool,
}

/// What the Upload step should do with the current fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpPlan {
    /// Already uploaded as it is.
    Nothing,
    /// Changed, not stable or not quiet yet.
    Wait,
    Send,
}

/// A path and its object id (`None`: deleted).
type Oid = (String, Option<String>);
/// This worktree's uploads (`uploads.json`).
type Marks = BTreeMap<String, UploadMark>;

/// A link's state in memory (lost on restart).
#[derive(Debug, Default)]
struct Runtime {
    state: State,
    code: &'static str,
    detail: Option<String>,
    conflicts: Vec<String>,
    held: Vec<String>,
    from: Option<String>,
    /// File activity: the newest, and the first of the current burst.
    activity: Option<Instant>,
    burst: Option<Instant>,
    /// The candidates' fingerprint last seen (and since when), and the one last uploaded.
    seen: Option<(String, Instant)>,
    sent: Option<String>,
    /// What the Get step wrote (rel → oid): not uploaded back.
    echo: HashMap<String, Option<String>>,
    /// What the last upload sent (rel → oid); a path the Get step wrote since is dropped.
    uploaded: HashMap<String, Option<String>>,
    /// The HEAD the Get step moved the branch to (its commits are not uploaded back).
    echo_head: Option<String>,
    /// The HEAD whose commits were last uploaded: the peer keeps a stream's commits across later
    /// file uploads, so the bundle goes again only when HEAD moved (relay load).
    bundled: Option<String>,
    /// Oids this computer uploaded per path: the peer's copy of one of them is no news.
    mine: HashMap<String, Vec<Option<String>>>,
    /// A Get is due (a fetch ended, holds changed, the link was made).
    get_due: bool,
    /// No step before this (offline, rate limited, full).
    backoff: Option<Instant>,
    strikes: u32,
    /// The state as last announced, and a step announced as running.
    told: Option<String>,
    running: bool,
    /// The next tick look, and when something last happened on the link (activity, an upload,
    /// a Get that took something).
    next_look: Option<Instant>,
    worked: Option<Instant>,
    /// The fingerprint of the unsaved buffers last uploaded, and the peer's buffers version
    /// (stream id, at) last restored.
    bufs_sent: Option<String>,
    bufs_got: Option<(String, u64)>,
    /// The peer HEAD a quiet fetch already ran for.
    fetched_for: Option<String>,
}

impl Runtime {
    /// A tick look is due: every 15 s, every 5 minutes once the link was idle for 10 minutes.
    /// The first look comes one tick after the start plus `stagger`, so the links spread out.
    fn tick_due(&mut self, now: Instant, stagger: Duration) -> bool {
        let Some(next) = self.next_look else {
            self.next_look = Some(now + TICK + stagger);
            return false;
        };
        if now < next {
            return false;
        }
        let since = self.worked.map(|w| now.saturating_duration_since(w));
        let active = since.is_some_and(|d| d < IDLE_AFTER);
        let every = if active { TICK } else { IDLE_TICK };
        self.next_look = Some(now + every);
        true
    }

    /// Something happened on the link: it is looked at every 15 s again.
    fn touched(&mut self, now: Instant) {
        self.worked = Some(now);
        let soon = now + TICK;
        if self.next_look.is_none_or(|n| n > soon) {
            self.next_look = Some(soon);
        }
    }

    fn due(&self, now: Instant, tick: bool) -> Due {
        if self.backoff.is_some_and(|b| now < b) {
            return Due::default();
        }
        let quiet = self
            .activity
            .is_none_or(|a| now.saturating_duration_since(a) >= QUIET);
        let overdue = self
            .burst
            .is_some_and(|b| now.saturating_duration_since(b) >= POSTPONE_MAX);
        let pending = match &self.seen {
            Some((fp, at)) => {
                let sent = self.sent.as_deref() == Some(fp.as_str());
                !sent && now.saturating_duration_since(*at) >= QUIET
            }
            None => false,
        };
        let waiting = pending || self.activity.is_some();
        Due {
            up: tick || (waiting && (quiet || overdue)),
            get: tick || self.get_due,
        }
    }

    /// Upload now? Changes are sent once they are stable (the same fingerprint for 3 s) and the
    /// folder is quiet, or after 20 s of activity in any case.
    fn plan_upload(&mut self, fp: &str, now: Instant, force: bool) -> UpPlan {
        if self.sent.as_deref() == Some(fp) {
            self.activity = None;
            self.burst = None;
            return UpPlan::Nothing;
        }
        let overdue = self
            .burst
            .is_some_and(|b| now.saturating_duration_since(b) >= POSTPONE_MAX);
        if force || overdue {
            return UpPlan::Send;
        }
        let since = match &self.seen {
            Some((seen, at)) if seen == fp => *at,
            _ => {
                self.seen = Some((fp.to_string(), now));
                return UpPlan::Wait;
            }
        };
        let quiet = self
            .activity
            .is_none_or(|a| now.saturating_duration_since(a) >= QUIET);
        if !quiet {
            return UpPlan::Wait;
        }
        if now.saturating_duration_since(since) >= QUIET {
            return UpPlan::Send;
        }
        // Quiet but not stable yet: the pending fingerprint brings the next look (`due`).
        self.activity = None;
        UpPlan::Wait
    }

    fn mark_sent(&mut self, fp: &str) {
        self.sent = Some(fp.to_string());
        self.activity = None;
        self.burst = None;
    }

    /// An upload did not go through: the next look comes with the next tick or new activity.
    fn up_failed(&mut self) {
        self.seen = None;
        self.activity = None;
        self.burst = None;
    }

    /// Drops the echo entries whose file changed since. True when no candidate is news: each is
    /// what the Get step wrote or what the last upload sent, and every path of that upload is
    /// still a candidate (a smaller set is uploaded).
    fn nothing_new(&mut self, current: &[Oid]) -> bool {
        self.echo.retain(|rel, oid| {
            let same = |(r, o): &Oid| r == rel && o == oid;
            current.iter().any(same)
        });
        let old = |(r, o): &Oid| self.echo.get(r) == Some(o) || self.uploaded.get(r) == Some(o);
        let kept = |k: &String| current.iter().any(|(r, _)| r == k);
        !current.is_empty() && self.uploaded.keys().all(kept) && current.iter().all(old)
    }

    fn remember_mine(&mut self, rel: String, oid: Option<String>) {
        if self.mine.len() > MINE_PATHS_MAX {
            self.mine.clear();
        }
        let list = self.mine.entry(rel).or_default();
        list.retain(|o| *o != oid);
        list.push(oid);
        if list.len() > MINE_KEEP {
            list.remove(0);
        }
    }

    fn is_mine(&self, rel: &str, oid: Option<&str>) -> bool {
        let list = self.mine.get(rel);
        list.is_some_and(|l| l.iter().any(|o| o.as_deref() == oid))
    }

    fn set(&mut self, p: &Pause) {
        self.state = p.state;
        self.code = p.code;
        self.detail = p.detail.clone();
        self.conflicts = Vec::new();
        self.held = Vec::new();
        match p.state {
            State::Conflict => self.conflicts = p.paths.clone(),
            State::Held => self.held = p.paths.clone(),
            _ => {}
        }
    }

    /// The announced shape of the state (an event when it changes).
    fn signature(&self) -> String {
        let detail = self.detail.as_deref().unwrap_or_default();
        let paths = [self.conflicts.join("\n"), self.held.join("\n")].join("\0");
        format!("{}\0{detail}\0{paths}", self.state.as_str())
    }
}

/// Unsaved editor paths: (engine link, client, ws) → absolute paths as the window sent them
/// (compared through [`norm_path`]).
type HoldKey = (u64, String, String);
type Holds = HashMap<HoldKey, BTreeSet<String>>;

/// The links, the holds and the worker's state (`Core::auto`).
#[derive(Debug, Default)]
pub(crate) struct AutoState {
    loaded: bool,
    started: bool,
    links: Vec<LinkRec>,
    holds: Holds,
    runtime: HashMap<String, Runtime>,
    wake: bool,
}

// ---- storage ---------------------------------------------------------------------------------

fn links_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(LINKS_FILE)
}

/// The state, with `links.json` loaded on first use.
fn state(core: &Core) -> MutexGuard<'_, AutoState> {
    let mut st = lock(&core.auto);
    if !st.loaded {
        st.loaded = true;
        st.links = load_links(core);
    }
    st
}

fn load_links(core: &Core) -> Vec<LinkRec> {
    let path = links_path(core);
    let value = match load_json(&path) {
        Ok(Some(v)) => v,
        Ok(None) => return Vec::new(),
        Err(line) => {
            core.log(&line);
            return Vec::new();
        }
    };
    let Ok(file) = serde_json::from_value::<LinksFile>(value) else {
        core.log(&crate::util::quarantine(&path));
        return Vec::new();
    };
    let mut links: Vec<LinkRec> = Vec::new();
    for rec in file.links {
        let fresh = !links.iter().any(|l| l.key() == rec.key());
        if valid_rec(&rec) && fresh && links.len() < MAX_LINKS {
            links.push(rec);
        }
    }
    links
}

fn valid_rec(rec: &LinkRec) -> bool {
    // A repository key has the shape of a workspace id (16 lower-case hex digits).
    let ids_ok = valid_ws(&rec.ws) && valid_ws(&rec.repo_key);
    ids_ok && crate::syncfmt::valid_machine(&rec.peer_machine) && !rec.top.is_empty()
}

/// Writes `links.json` (with the state lock held: the writes stay in order).
fn save(core: &Core, links: &[LinkRec]) {
    let file = LinksFile {
        v: 1,
        links: links.to_vec(),
    };
    let bytes = match serde_json::to_vec_pretty(&file) {
        Ok(bytes) => bytes,
        Err(e) => {
            core.log(&format!("sync-auto: could not save the links: {e}"));
            return;
        }
    };
    if let Err(e) = atomic_write(&links_path(core), &bytes) {
        core.log(&format!("sync-auto: could not save the links: {e}"));
    }
}

/// Adds `rec`, or updates the peer of the link with the same key. Returns its index.
fn upsert(links: &mut Vec<LinkRec>, rec: LinkRec) -> Result<usize, SvcError> {
    let key = rec.key();
    if let Some(i) = links.iter().position(|l| l.key() == key) {
        if let Some(old) = links.get_mut(i) {
            old.top = rec.top;
            old.tags = rec.tags;
            old.branch = rec.branch;
            old.peer_machine = rec.peer_machine;
            old.peer_name = rec.peer_name;
            old.peer_ws = rec.peer_ws;
        }
        return Ok(i);
    }
    if links.len() >= MAX_LINKS {
        return Err(SvcError::new("E_LIMIT", TOO_MANY));
    }
    links.push(rec);
    Ok(links.len() - 1)
}

/// The path as holds and stream files are compared: no trailing separator, native separators and
/// case-insensitive where the file system is.
fn norm_path(p: &str) -> String {
    let mut s = p.trim_end_matches(['/', '\\']).to_string();
    if cfg!(windows) {
        s = s.replace('/', "\\");
    }
    if cfg!(any(windows, target_os = "macos")) {
        s = s.to_lowercase();
    }
    s
}

// ---- shapes ----------------------------------------------------------------------------------

/// `Link`.
fn link_value(l: &LinkRec, rt: Option<&Runtime>) -> Value {
    let mut peer = json!({"machineId": l.peer_machine, "name": l.peer_name});
    if let Some(ws) = &l.peer_ws {
        set_field(&mut peer, "ws", Value::from(ws.as_str()));
    }
    let state = rt.map_or(State::Idle, |r| r.state);
    let mut v = json!({
        "ws": l.ws, "root": l.top, "tags": l.tags, "branch": l.branch, "peer": peer, "on": true,
        "since": l.since, "state": state.as_str(),
    });
    if let Some(t) = l.last_up {
        set_field(&mut v, "lastUp", Value::from(t));
    }
    if let Some(t) = l.last_get {
        set_field(&mut v, "lastGet", Value::from(t));
    }
    if let Some(r) = rt {
        add_details(&mut v, r);
    }
    v
}

/// `detail`, `conflicts`, `held` and `from` when present.
fn add_details(v: &mut Value, r: &Runtime) {
    if let Some(d) = &r.detail {
        set_field(v, "detail", Value::from(d.as_str()));
    }
    if !r.conflicts.is_empty() {
        set_field(v, "conflicts", json!(r.conflicts));
    }
    if !r.held.is_empty() {
        set_field(v, "held", json!(r.held));
    }
    if let Some(f) = &r.from {
        set_field(v, "from", Value::from(f.as_str()));
    }
}

/// The `sync.auto` event of a link.
fn event(rec: &LinkRec, r: &Runtime, files: Option<usize>, from: Option<&str>) -> Value {
    let mut v = json!({"ws": rec.ws, "root": rec.top, "state": r.state.as_str(), "at": now_ms()});
    if let Some(d) = &r.detail {
        set_field(&mut v, "detail", Value::from(d.as_str()));
    }
    if !r.conflicts.is_empty() {
        set_field(&mut v, "conflicts", json!(r.conflicts));
    }
    if !r.held.is_empty() {
        set_field(&mut v, "held", json!(r.held));
    }
    if let Some(n) = files {
        set_field(&mut v, "files", Value::from(n));
    }
    if let Some(f) = from {
        set_field(&mut v, "from", Value::from(f));
    }
    v
}

// ---- handlers --------------------------------------------------------------------------------

/// The `peer` parameter of `sync.link`.
struct Peer {
    machine: String,
    name: String,
    ws: Option<String>,
}

fn read_peer(p: &Value) -> Result<Peer, SvcError> {
    let Some(peer) = p.get("peer").filter(|v| v.is_object()) else {
        return Err(SvcError::bad_param("peer"));
    };
    let machine = peer.get("machineId").and_then(Value::as_str);
    let Some(machine) = machine.filter(|m| crate::syncfmt::valid_machine(m)) else {
        return Err(SvcError::bad_param("peer.machineId"));
    };
    let raw = peer.get("name").and_then(Value::as_str).unwrap_or_default();
    let name = crate::syncfmt::clean_text(raw.trim(), NAME_MAX);
    let ws = match peer.get("ws") {
        None | Some(Value::Null) => None,
        Some(Value::String(ws)) if ws.is_empty() => None,
        Some(Value::String(ws)) if valid_ws(ws) => Some(ws.clone()),
        Some(_) => return Err(SvcError::bad_param("peer.ws")),
    };
    Ok(Peer {
        machine: machine.to_string(),
        name: name.trim().to_string(),
        ws,
    })
}

/// `sync.link {ws, root?, peer:{machineId, name, ws?}, on}` → `Link | null`.
pub(crate) fn link(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    if !opt_bool(p, "on", true) {
        return unlink(core, p);
    }
    let w = core.workspace(p)?;
    let root = opt_str(p, "root")?.filter(|r| !r.is_empty());
    let peer = read_peer(p)?;
    let made = make_link(core, &w, root, peer, false)?;
    Ok(made.value)
}

/// What [`make_link`] did.
struct Made {
    value: Value,
    key: String,
    /// False when the repository was linked to that computer already.
    new: bool,
}

/// Links the repository at `root` of folder `w` (its first one without `root`) with the peer.
/// `keep_other`: a link of that repository to another computer stays (`E_EXISTS`).
fn make_link(
    core: &Arc<Core>,
    w: &Workspace,
    root: Option<&str>,
    peer: Peer,
    keep_other: bool,
) -> Result<Made, SvcError> {
    git::require_git()?;
    let loc = syncgit::pick_repo(w, root)?;
    let key = syncstore::key(core)?;
    let found = syncgit::scan(&loc.top, &loc.sub)?;
    let repo = syncgit::repo_from(&w.machine_id, &loc, &found.info, Some(&*key))?;
    if repo.tags.is_empty() {
        return Err(SvcError::new("E_BADPARAM", NO_TAGS));
    }
    syncgit::remember(core, &repo, &w.ws);
    let rec = LinkRec {
        ws: w.ws.clone(),
        top: display(&repo.top),
        repo_key: repo.repo_key.clone(),
        tags: repo.tags.clone(),
        branch: repo.branch.clone(),
        peer_machine: peer.machine,
        peer_name: peer.name,
        peer_ws: peer.ws,
        since: now_ms(),
        last_up: None,
        last_get: None,
        last_stream: None,
    };
    let rec_key = rec.key();
    let (value, new) = {
        let mut st = state(core);
        let s = &mut *st;
        let old = s.links.iter().find(|l| l.key() == rec_key);
        let old_peer = old.map(|l| l.peer_machine.clone());
        if keep_other && old_peer.as_ref().is_some_and(|m| *m != rec.peer_machine) {
            return Err(SvcError::new("E_EXISTS", OTHER_PEER));
        }
        let new = old_peer.as_ref() != Some(&rec.peer_machine);
        let i = upsert(&mut s.links, rec)?;
        save(core, &s.links);
        let rt = s.runtime.entry(rec_key.clone()).or_default();
        rt.get_due = true;
        rt.touched(Instant::now());
        s.wake = true;
        let saved = s.links.get(i);
        (saved.map(|l| link_value(l, Some(&*rt))), new)
    };
    core.auto_wake.notify_all();
    core.log(&format!("sync-auto: linked {}", display(&repo.top)));
    Ok(Made {
        value: value.unwrap_or(Value::Null),
        key: rec_key,
        new,
    })
}

/// The mirror's link (`sync.mirror`): the repository at `root` of folder `w` with the computer
/// `peer` = (machineId, name), whose copy is in its folder `peer_ws`. A link of that repository
/// to another computer stays (`E_EXISTS`). Returns the link's key, and whether it is new (false:
/// it was linked to that computer already).
pub(crate) fn link_for_mirror(
    core: &Arc<Core>,
    w: &Workspace,
    root: &str,
    peer: (&str, &str),
    peer_ws: Option<&str>,
) -> Result<(String, bool), SvcError> {
    let peer = Peer {
        machine: peer.0.to_string(),
        name: crate::syncfmt::clean_text(peer.1.trim(), NAME_MAX),
        ws: peer_ws.filter(|ws| valid_ws(ws)).map(str::to_string),
    };
    // A pass comes every 10 minutes: a link that is already as the catalogue has it stays as it
    // is (no status scan, no write, and its looks keep slowing down while it is idle).
    let loc = syncgit::pick_repo(w, Some(root))?;
    let key = link_key(&w.ws, &syncgit::repo_key(&loc.common));
    {
        let st = state(core);
        if let Some(l) = st.links.iter().find(|l| l.key() == key) {
            if l.peer_machine != peer.machine {
                return Err(SvcError::new("E_EXISTS", OTHER_PEER));
            }
            if l.peer_name == peer.name && l.peer_ws == peer.ws {
                return Ok((key, false));
            }
        }
    }
    let made = make_link(core, w, Some(root), peer, true)?;
    Ok((made.key, made.new))
}

/// Removes the links with these keys (the mirror of a computer was turned off).
pub(crate) fn unlink_keys(core: &Core, keys: &[String]) {
    drop_links(core, |l| keys.contains(&l.key()));
}

/// Removes the links `gone` picks and announces them.
fn drop_links(core: &Core, gone: impl FnMut(&LinkRec) -> bool) {
    let removed: Vec<LinkRec> = {
        let mut st = state(core);
        let s = &mut *st;
        let (out, keep): (Vec<LinkRec>, Vec<LinkRec>) = s.links.drain(..).partition(gone);
        s.links = keep;
        for l in &out {
            s.runtime.remove(&l.key());
        }
        if !out.is_empty() {
            save(core, &s.links);
        }
        out
    };
    for l in &removed {
        let v = json!({"ws": l.ws, "root": l.top, "state": "off", "at": now_ms()});
        core.emit_ws(&l.ws, "sync.auto", v);
        core.log(&format!("sync-auto: stopped syncing {}", l.top));
    }
}

/// `sync.link {on:false}`: the link of `root`'s repository is removed, or every link of the
/// folder without `root`. When the folder or its repository is gone, the links whose top is
/// `root` go.
fn unlink(core: &Arc<Core>, p: &Value) -> SvcResult {
    let ws = req_str(p, "ws")?;
    if !valid_ws(ws) {
        return Err(SvcError::bad_param("ws"));
    }
    let root = opt_str(p, "root")?.filter(|r| !r.is_empty());
    // Without root: every link of the folder.
    let w = core.workspace_by_id(ws).ok().filter(|_| root.is_some());
    let picked = w.and_then(|w| syncgit::pick_repo(&w, root).ok());
    let repo_key = picked.map(|loc| syncgit::repo_key(&loc.common));
    let gone = |l: &LinkRec| {
        if l.ws != ws {
            return false;
        }
        match (&repo_key, root) {
            (Some(k), _) => l.repo_key == *k,
            (None, Some(r)) => crate::util::same_path(Path::new(r), Path::new(&l.top)),
            (None, None) => true,
        }
    };
    drop_links(core, gone);
    Ok(Value::Null)
}

/// `sync.links {ws?}` → `{links:[Link]}`.
pub(crate) fn links(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let ws = opt_str(p, "ws")?.filter(|w| !w.is_empty());
    if ws.is_some_and(|w| !valid_ws(w)) {
        return Err(SvcError::bad_param("ws"));
    }
    let st = state(core);
    let mut list = Vec::new();
    for l in &st.links {
        if ws.is_none_or(|w| l.ws == w) {
            list.push(link_value(l, st.runtime.get(&l.key())));
        }
    }
    Ok(json!({ "links": list }))
}

/// `sync.auto {ws, root?, now:"upload"|"get"}` → `Link`: runs that step now (waits at most 60 s
/// for a busy repository).
pub(crate) fn auto_now(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let due = match req_str(p, "now")? {
        "upload" => Due {
            up: true,
            get: false,
        },
        "get" => Due {
            up: false,
            get: true,
        },
        _ => return Err(SvcError::bad_param("now")),
    };
    git::require_git()?;
    let root = opt_str(p, "root")?.filter(|r| !r.is_empty());
    let loc = syncgit::pick_repo(&w, root)?;
    let key = link_key(&w.ws, &syncgit::repo_key(&loc.common));
    let found = state(core).links.iter().find(|l| l.key() == key).cloned();
    let Some(rec) = found else {
        return Err(SvcError::new("E_NOTFOUND", NOT_LINKED));
    };
    if due.get {
        // The peer's newest upload first (a fetch, unless one ran in the last 15 s).
        syncstore::refresh(core);
    }
    let deadline = Instant::now() + NOW_WAIT;
    while run_link(core, &rec, due, true) && Instant::now() < deadline {
        std::thread::sleep(BUSY_RETRY);
    }
    let st = state(core);
    let now = st.links.iter().find(|l| l.key() == key);
    let value = now.map(|l| link_value(l, st.runtime.get(&key)));
    Ok(value.unwrap_or(Value::Null))
}

/// `sync.hold {ws, paths}` → `true`: the caller's unsaved editor paths of the folder (its list
/// replaces the previous one; `[]` clears it).
pub(crate) fn hold(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let ws = req_str(p, "ws")?;
    if !valid_ws(ws) {
        return Err(SvcError::bad_param("ws"));
    }
    let paths = hold_paths(p)?;
    let key = (caller.link, caller.client.clone(), ws.to_string());
    let shrank = set_hold(&mut lock(&core.auto).holds, key, paths);
    if shrank {
        after_holds(core);
    }
    Ok(Value::Bool(true))
}

fn hold_paths(p: &Value) -> Result<BTreeSet<String>, SvcError> {
    let Some(list) = p.get("paths").and_then(Value::as_array) else {
        return Err(SvcError::bad_param("paths"));
    };
    if list.len() > MAX_HOLD_PATHS {
        return Err(SvcError::bad_param("paths"));
    }
    let mut out = BTreeSet::new();
    for item in list {
        match item.as_str() {
            Some(s) if !s.is_empty() && s.len() <= MAX_PATH_LEN => {
                out.insert(s.to_string());
            }
            _ => return Err(SvcError::bad_param("paths")),
        }
    }
    Ok(out)
}

/// Replaces one client's holds. True when a path was released (a held Get may go on).
fn set_hold(holds: &mut Holds, key: HoldKey, paths: BTreeSet<String>) -> bool {
    let old = if paths.is_empty() {
        holds.remove(&key)
    } else {
        holds.insert(key, paths.clone())
    };
    old.is_some_and(|old| old.iter().any(|p| !paths.contains(p)))
}

/// Every held path, of every client (normalised).
fn held_paths(holds: &Holds) -> BTreeSet<String> {
    holds
        .values()
        .flatten()
        .map(|p| norm_path(p.as_str()))
        .collect()
}

/// The held paths inside the repository at `top`, as the windows sent them.
fn held_in(holds: &Holds, top: &Path) -> Vec<String> {
    let top = norm_path(&display(top));
    let inside = |p: &str| {
        let p = norm_path(p);
        let rest = p.strip_prefix(top.as_str());
        rest.is_some_and(|r| r.starts_with(['/', '\\']))
    };
    let mut out: Vec<String> = holds
        .values()
        .flatten()
        .filter(|p| inside(p.as_str()))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// A held Get is due again.
fn after_holds(core: &Core) {
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        for rt in s.runtime.values_mut() {
            if rt.state == State::Held {
                rt.get_due = true;
            }
        }
        s.wake = true;
    }
    core.auto_wake.notify_all();
}

/// A client closed (`Some(id)`) or the whole engine link did (`None`): its holds go.
pub(crate) fn forget_holds(core: &Core, link: u64, client: Option<&str>) {
    let removed = {
        let mut st = lock(&core.auto);
        let before = st.holds.len();
        let keep = |k: &HoldKey, _: &mut BTreeSet<String>| {
            k.0 != link || client.is_some_and(|id| id != k.1.as_str())
        };
        st.holds.retain(keep);
        st.holds.len() != before
    };
    if removed {
        after_holds(core);
    }
}

// ---- hooks -----------------------------------------------------------------------------------

/// File activity in a workspace (git.rs): the links of its folder upload once it is quiet.
pub(crate) fn on_activity(core: &Core, w: &Workspace) {
    // The server copy of the workspace's checkouts gets dirty too (PROTOCOL.md §10.15.2).
    crate::syncweb::on_activity(core, w);
    let mut st = lock(&core.auto);
    let s = &mut *st;
    if s.links.is_empty() {
        return;
    }
    let now = Instant::now();
    for l in s.links.iter().filter(|l| touches(l, w)) {
        let rt = s.runtime.entry(l.key()).or_default();
        rt.activity = Some(now);
        if rt.burst.is_none() {
            rt.burst = Some(now);
        }
        rt.touched(now);
    }
}

/// The link's repository is the workspace's folder, inside it or around it.
fn touches(l: &LinkRec, w: &Workspace) -> bool {
    if l.ws == w.ws {
        return true;
    }
    let top = Path::new(&l.top);
    let related = |r: &PathBuf| path_starts_with(r, top) || path_starts_with(top, r);
    w.roots.iter().any(related)
}

/// Every link as `links.json` holds it (the server copy lists a checkout's peers and decides who
/// applies a website edit with them).
pub(crate) fn links_snapshot(core: &Core) -> Vec<LinkRec> {
    state(core).links.clone()
}

/// A fetch ended (syncstore): every link looks for its peer's uploads.
pub(crate) fn after_fetch(core: &Core) {
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        if s.links.is_empty() {
            return;
        }
        for l in &s.links {
            s.runtime.entry(l.key()).or_default().get_due = true;
        }
        s.wake = true;
    }
    core.auto_wake.notify_all();
}

/// The tags of every link: the timer fetches them even without a window open on the folder (the
/// push fetches find them in `repos.json`: every look at a link remembers its repository).
pub(crate) fn linked_tags(core: &Core) -> Vec<String> {
    let st = state(core);
    let mut tags: Vec<String> = st.links.iter().flat_map(|l| l.tags.clone()).collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Starts the worker thread `sync-auto` once.
pub(crate) fn start(core: &Arc<Core>) {
    {
        let mut st = state(core);
        if st.started {
            return;
        }
        st.started = true;
    }
    let weak = Arc::downgrade(core);
    let spawned = std::thread::Builder::new()
        .name("sync-auto".to_string())
        .spawn(move || worker(&weak));
    if let Err(e) = spawned {
        lock(&core.auto).started = false;
        core.log(&format!("sync-auto: could not start: {e}"));
    }
}

// ---- the worker ------------------------------------------------------------------------------

fn worker(weak: &Weak<Core>) {
    // The first looks come one tick after the start (no keychain prompt at start).
    loop {
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        wait_slice(&core);
        if core.is_stopping() {
            return;
        }
        pass(&core);
    }
}

/// Where in the tick a link's looks fall (from its key: stable, spread over 15 s).
fn stagger(key: &str) -> Duration {
    let digest = sha256(key.as_bytes());
    let mut n: u64 = 0;
    for b in digest.iter().take(8) {
        n = (n << 8) | u64::from(*b);
    }
    Duration::from_millis(n % (TICK.as_secs() * 1000))
}

/// Sleeps up to a second, or until woken.
fn wait_slice(core: &Core) {
    let mut st = lock(&core.auto);
    if !st.wake {
        let waited = core.auto_wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    st.wake = false;
}

/// One look at every link whose steps are due.
fn pass(core: &Arc<Core>) {
    let now = Instant::now();
    let todo: Vec<(LinkRec, Due)> = {
        let mut st = state(core);
        let s = &mut *st;
        let mut out = Vec::new();
        for l in &s.links {
            let key = l.key();
            let spread = stagger(&key);
            let rt = s.runtime.entry(key).or_default();
            let tick = rt.tick_due(now, spread);
            let due = rt.due(now, tick);
            if due.get {
                rt.get_due = false;
            }
            if due.up || due.get {
                out.push((l.clone(), due));
            }
        }
        out
    };
    for (rec, due) in todo {
        if core.is_stopping() {
            return;
        }
        run_link(core, &rec, due, false);
    }
}

/// The link's folder, repository, key and status.
struct Opened {
    w: Arc<Workspace>,
    repo: RepoRef,
    entries: Vec<Entry>,
    key: Arc<SyncKey>,
}

fn open_link(core: &Arc<Core>, rec: &LinkRec) -> Result<Opened, Stop> {
    let gone = || Stop::Pause(Pause::error(GONE));
    if !Path::new(&rec.top).is_dir() {
        return Err(gone());
    }
    let w = core.workspace_by_id(&rec.ws).map_err(|_| gone())?;
    let loc = syncgit::pick_repo(&w, Some(rec.top.as_str())).map_err(|e| Stop::of(&e))?;
    if syncgit::repo_key(&loc.common) != rec.repo_key {
        return Err(Stop::Pause(Pause::error(OTHER_REPO)));
    }
    let key = syncstore::key(core).map_err(|e| Stop::of(&e))?;
    let found = syncgit::scan(&loc.top, &loc.sub).map_err(|e| Stop::of(&e))?;
    let made = syncgit::repo_from(&w.machine_id, &loc, &found.info, Some(&*key));
    let repo = made.map_err(|e| Stop::of(&e))?;
    if repo.tags.is_empty() {
        return Err(Stop::Pause(Pause::error(NO_TAGS)));
    }
    syncgit::remember(core, &repo, &rec.ws);
    refresh_rec(core, rec, &repo);
    Ok(Opened {
        w,
        repo,
        entries: found.entries,
        key,
    })
}

/// Keeps the link's tags (a rotated key) and branch current.
fn refresh_rec(core: &Core, rec: &LinkRec, repo: &RepoRef) {
    if rec.tags == repo.tags && rec.branch == repo.branch {
        return;
    }
    let key = rec.key();
    let mut st = state(core);
    let s = &mut *st;
    if let Some(l) = s.links.iter_mut().find(|l| l.key() == key) {
        l.tags = repo.tags.clone();
        l.branch = repo.branch.clone();
        save(core, &s.links);
    }
}

/// Runs the due steps of a link and announces the result. True when the repository was busy.
fn run_link(core: &Arc<Core>, rec: &LinkRec, due: Due, force: bool) -> bool {
    let (up, get) = match open_link(core, rec) {
        Ok(o) => {
            let mut up = Ok(None);
            if due.up {
                up = upload_step(core, rec, &o, force);
                if !matches!(up, Err(Stop::Pause(_))) {
                    buffers_up(core, rec, &o);
                }
            }
            let mut get = Ok(GetDone::NotRun);
            if due.get {
                get = get_step(core, rec, &o, force);
            }
            (up, get)
        }
        Err(stop) => {
            let mut up = Ok(None);
            if due.up {
                up = Err(stop.clone());
            }
            (up, Err(stop))
        }
    };
    let busy = matches!(up, Err(Stop::Busy)) || matches!(get, Err(Stop::Busy));
    finish(core, rec, &up, &get);
    busy
}

// ---- the Upload step -------------------------------------------------------------------------

/// Sorted (path, op, orig, size, mtime) of the candidates, with HEAD and the branch.
fn fingerprint(repo: &RepoRef, cands: &[Cand]) -> String {
    let head = repo.head.as_deref().unwrap_or("-");
    let branch = repo.branch.as_deref().unwrap_or("-");
    let mut rows: Vec<String> = Vec::with_capacity(cands.len());
    for c in cands {
        let (size, mtime) = match std::fs::symlink_metadata(repo.abs(&c.rel)) {
            Ok(m) => (m.len(), crate::util::mtime_ms(&m)),
            Err(_) => (0, 0),
        };
        let orig = c.orig.as_deref().unwrap_or_default();
        let op = c.op.as_str();
        rows.push(format!("{}\0{op}\0{orig}\0{size}\0{mtime}", c.rel));
    }
    rows.sort();
    let text = format!("{head}\n{branch}\n{}", rows.join("\n"));
    hex(&sha256(text.as_bytes()))
}

/// (rel, current oid) of every candidate (`None` for a delete).
fn current_oids(repo: &RepoRef, cands: &[Cand]) -> Result<Vec<Oid>, SvcError> {
    let content = cands.iter().filter(|c| c.op != Op::Delete);
    let rels: Vec<String> = content.map(|c| c.rel.clone()).collect();
    let oids = syncgit::local_oids(repo, &rels)?;
    let mut out = Vec::with_capacity(cands.len());
    for c in cands {
        let oid = match c.op {
            Op::Delete => None,
            _ => oids.get(&c.rel).cloned().flatten(),
        };
        out.push((c.rel.clone(), oid));
    }
    Ok(out)
}

/// The commits "Upload with commits" would send (0 when it cannot).
fn commits_to_send(repo: &RepoRef) -> u64 {
    let info = syncup::commits_info(repo);
    if info.get("ok").and_then(Value::as_bool) != Some(true) {
        return 0;
    }
    info.get("count").and_then(Value::as_u64).unwrap_or(0)
}

/// Uploads the folder's changes (all files, and the commits) once they are stable. The number of
/// files uploaded, or `None` when nothing was sent.
fn upload_step(core: &Arc<Core>, rec: &LinkRec, o: &Opened, force: bool) -> UpResult {
    let none = HashSet::new();
    let found = syncup::candidates(&o.repo, &o.entries, None, &none);
    let cands = found.map_err(|e| Stop::of(&e))?;
    let fp = fingerprint(&o.repo, &cands.list);
    let key = rec.key();
    let plan = {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(key.clone()).or_default();
        rt.plan_upload(&fp, Instant::now(), force)
    };
    if plan != UpPlan::Send {
        return Ok(None);
    }
    let current = current_oids(&o.repo, &cands.list).map_err(|e| Stop::of(&e))?;
    let commits = commits_to_send(&o.repo);
    let (skip, bundle) = {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(key.clone()).or_default();
        // What the Get step wrote (files, commits) is not sent back.
        let echo = rt.nothing_new(&current);
        let head_echo = rt.echo_head.is_some() && rt.echo_head == o.repo.head;
        let bundle = commits > 0 && !head_echo && rt.bundled != o.repo.head;
        let clean = current.is_empty() && (rt.sent.is_none() || head_echo);
        let skip = (echo || clean) && !bundle;
        if skip {
            rt.mark_sent(&fp);
        }
        (skip, bundle)
    };
    if skip {
        return Ok(None);
    }
    let limits = crate::sync::require_server(core).map_err(|e| Stop::of(&e))?;
    let repo = &o.repo;
    let guard = crate::sync::lock_repo(&repo.repo_key, "upload", &repo.top);
    let guard = guard.map_err(|e| Stop::of(&e))?;
    running(core, rec, State::Uploading);
    syncgit::clean_tmp(&repo.common);
    let req = UploadReq {
        only: None,
        single: None,
        all: true,
        commits: bundle,
        force: HashSet::new(),
        prev: HashMap::new(),
        listed: None,
        store_blobs: false,
    };
    let result = syncgit::scan(&repo.top, &repo.sub).and_then(|now| {
        // A commit or a branch switch since the first look: look again (the bundle and the
        // records name the HEAD of that look).
        let branch = if now.info.detached {
            None
        } else {
            now.info.head.as_deref()
        };
        if now.info.oid != repo.head || branch != repo.branch.as_deref() {
            return Err(SvcError::new("E_BUSY", "the repository changed: next time"));
        }
        let cx = UploadCtx {
            key: &o.key,
            repo,
            entries: &now.entries,
            limits: &limits,
        };
        syncup::upload(core, &cx, &req)
    });
    drop(guard);
    let v = result.map_err(|e| Stop::of(&e))?;
    let uploaded = v.get("uploaded").and_then(Value::as_array);
    let n = uploaded.map_or(0, Vec::len);
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let rt = s.runtime.entry(key.clone()).or_default();
        rt.mark_sent(&fp);
        rt.echo.clear();
        rt.echo_head = None;
        if bundle {
            rt.bundled = o.repo.head.clone();
        }
        rt.uploaded = current.iter().cloned().collect();
        for (rel, oid) in current {
            rt.remember_mine(rel, oid);
        }
        if let Some(l) = s.links.iter_mut().find(|l| l.key() == key) {
            l.last_up = Some(now_ms());
        }
        save(core, &s.links);
    }
    syncstore::emit_changed(core, &rec.ws, "upload");
    core.log(&format!("sync-auto: uploaded {n} files of {}", rec.top));
    Ok(Some(n))
}

// ---- unsaved buffers -------------------------------------------------------------------------

/// `path` relative to `top`, '/'-joined (`None` when it is not inside).
fn rel_in(top: &Path, path: &str) -> Option<String> {
    let path = Path::new(path);
    if !path_starts_with(path, top) {
        return None;
    }
    let skip = top.components().count();
    let parts: Vec<String> = path
        .components()
        .skip(skip)
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// This computer's unsaved buffers in the repository that may go, newest first: (rel, path as
/// stored, savedAt). No secrets; at most 1 MiB each and 8 MiB together.
fn own_buffers(core: &Core, o: &Opened) -> Vec<(String, String, u64)> {
    let mut out = Vec::new();
    let mut total: u64 = 0;
    for (path, at, size) in buffer::own_list(core, &o.w) {
        let Some(rel) = rel_in(&o.repo.top, &path) else {
            continue;
        };
        let big = size > BUFFER_UP_MAX || total + size > BUFFERS_UP_TOTAL;
        let odd = syncup::bad_name(&rel) || syncup::is_secret(&rel);
        if big || odd || !crate::syncfmt::valid_path(&rel) {
            continue;
        }
        total += size;
        out.push((rel, path, at));
    }
    out
}

/// Uploads the folder's unsaved buffers when they changed since the last upload (one `buffers`
/// record; an empty one once they are all gone). A failure is tried again on the next look.
fn buffers_up(core: &Arc<Core>, rec: &LinkRec, o: &Opened) {
    if crate::syncnet::net_state(core).state != "ok" {
        return;
    }
    let mine = own_buffers(core, o);
    let row = |(rel, _, at): &(String, String, u64)| format!("{rel}\0{at}");
    let rows: Vec<String> = mine.iter().map(row).collect();
    let fp = hex(&sha256(rows.join("\n").as_bytes()));
    let key = rec.key();
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(key.clone()).or_default();
        // Nothing uploaded since the start and nothing unsaved: there is nothing to clear.
        let fresh = rt.bufs_sent.is_none() && mine.is_empty();
        if fresh || rt.bufs_sent.as_deref() == Some(fp.as_str()) {
            rt.bufs_sent = Some(fp);
            return;
        }
    }
    let list = buffer_uploads(core, o, &mine);
    let limits = match crate::sync::require_server(core) {
        Ok(limits) => limits,
        Err(e) => {
            core.log(&format!(
                "sync-auto: unsaved buffers not uploaded: {}",
                e.message
            ));
            return;
        }
    };
    match syncup::upload_buffers(core, &o.key, &o.repo, &limits, list) {
        Ok(_) => {
            let mut st = lock(&core.auto);
            st.runtime.entry(key).or_default().bufs_sent = Some(fp);
        }
        Err(e) => core.log(&format!(
            "sync-auto: unsaved buffers not uploaded: {}",
            e.message
        )),
    }
}

/// The upload entries of the unsaved buffers: the content, its oid, and the version it was
/// edited from while the working file is still that one.
fn buffer_uploads(core: &Core, o: &Opened, mine: &[(String, String, u64)]) -> Vec<BufferUp> {
    let repo = &o.repo;
    let mut out = Vec::new();
    for (rel, path, _) in mine {
        let Some((content, base_hash, origin)) = buffer::read_one(core, &o.w, path) else {
            continue;
        };
        let bytes = content.into_bytes();
        let Ok(oid) = syncgit::hash_bytes(&repo.top, &bytes, HashMode::Exact) else {
            continue;
        };
        let base = edited_from(repo, rel, base_hash.as_deref());
        out.push(BufferUp {
            rel: rel.clone(),
            bytes,
            oid,
            base,
            origin,
        });
    }
    out
}

/// The version an unsaved buffer was edited from: the working file's oid and size, when the
/// file is still the one the editor loaded (its sha256 is the buffer's `baseHash`).
fn edited_from(repo: &RepoRef, rel: &str, base_hash: Option<&str>) -> Option<(String, u64)> {
    let want = base_hash?;
    let disk = std::fs::read(repo.abs(rel)).ok()?;
    if hex(&sha256(&disk)) != want {
        return None;
    }
    let rels = [rel.to_string()];
    let oids = syncgit::local_oids(repo, &rels).ok()?;
    let oid = oids.get(rel).cloned().flatten()?;
    Some((oid, disk.len() as u64))
}

/// The peer's unsaved buffers (its newest `buffers` record) as another computer's buffers here,
/// once per version: never into a file and never over a buffer of this computer's editors. The
/// ones the peer no longer has go.
fn restore_buffers(core: &Core, rec: &LinkRec, o: &Opened, theirs: &[StreamState]) {
    let with_buffers = theirs.iter().filter(|s| s.buffers.is_some());
    let Some(stream) = with_buffers.max_by_key(|s| s.buffers.as_ref().map(|b| b.at)) else {
        return;
    };
    let Some(bufs) = &stream.buffers else {
        return;
    };
    let version = (stream.id.clone(), bufs.at);
    let key = rec.key();
    let got = {
        let st = lock(&core.auto);
        st.runtime.get(&key).and_then(|r| r.bufs_got.clone())
    };
    if got.as_ref() == Some(&version) {
        return;
    }
    let repo = &o.repo;
    let machine = rec.peer_machine.as_str();
    let device = if rec.peer_name.is_empty() {
        stream.name.as_str()
    } else {
        rec.peer_name.as_str()
    };
    let mut done = true;
    for f in bufs.files.values() {
        let text = match peer_text(core, o, f) {
            Ok(Some(text)) => text,
            Ok(None) => continue,
            Err(e) => {
                let why = e.message;
                core.log(&format!(
                    "sync-auto: a buffer from {device} was not restored: {why}"
                ));
                done = false;
                continue;
            }
        };
        let path = display(&repo.abs(&f.path));
        let b = ForeignBuffer {
            path: &path,
            base_hash: base_here(repo, f),
            content: &text,
            origin: bufs.origins.get(&f.path).map_or("", String::as_str),
            device,
            machine,
        };
        if let Err(e) = buffer::put_foreign(core, &o.w, &b) {
            let why = e.message;
            core.log(&format!(
                "sync-auto: a buffer from {device} was not restored: {why}"
            ));
        }
    }
    for path in buffer::foreign_paths(core, &o.w, machine) {
        let gone = rel_in(&repo.top, &path).is_some_and(|rel| !bufs.files.contains_key(&rel));
        if gone {
            buffer::drop_foreign(core, &o.w, machine, &path);
        }
    }
    if done {
        lock(&core.auto).runtime.entry(key).or_default().bufs_got = Some(version);
    }
}

/// The text of one of the peer's unsaved buffers with the line ends of the file here (`None`:
/// not text, or its objects are gone).
fn peer_text(
    core: &Core,
    o: &Opened,
    f: &crate::syncfmt::FileEntry,
) -> Result<Option<String>, SvcError> {
    let (Some(oid), Some(objs)) = (&f.oid, &f.objs) else {
        return Ok(None);
    };
    let (size, chunk) = (f.size.unwrap_or(0), f.chunk.unwrap_or(1));
    let Some(bytes) = syncget::download(core, &o.key, oid, size, chunk, objs)? else {
        return Ok(None);
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let here = std::fs::read(o.repo.abs(&f.path)).ok();
    let crlf = here.map(|b| b.windows(2).any(|w| w == b"\r\n"));
    Ok(Some(with_line_ends(&text, crlf)))
}

/// `text` with CRLF (`Some(true)`) or LF (`Some(false)`) line ends; `None` keeps them.
fn with_line_ends(text: &str, crlf: Option<bool>) -> String {
    match crlf {
        None => text.to_string(),
        Some(false) => text.replace("\r\n", "\n"),
        Some(true) => text.replace("\r\n", "\n").replace('\n', "\r\n"),
    }
}

/// The hash of the file here when it is the version the peer's buffer was edited from.
fn base_here(repo: &RepoRef, f: &crate::syncfmt::FileEntry) -> Option<String> {
    let base = f.base.as_ref()?;
    let rels = [f.path.clone()];
    let oids = syncgit::local_oids(repo, &rels).ok()?;
    let here = oids.get(&f.path).cloned().flatten()?;
    if here != base.oid {
        return None;
    }
    let disk = std::fs::read(repo.abs(&f.path)).ok()?;
    Some(hex(&sha256(&disk)))
}

// ---- the Get step ----------------------------------------------------------------------------

/// One file of the peer's stream as `sync.status` classified it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StreamFile {
    rel: String,
    /// Absolute (as the windows show it).
    path: String,
    state: String,
    /// Theirs.
    oid: Option<String>,
    /// The working file here.
    local: Option<String>,
    /// A rename's old name: top-relative in `sync.status`, absolute once [`absolute_origs`] ran
    /// (Get removes that file too, so an unsaved editor of it holds the Get as well).
    orig: Option<String>,
}

/// The peer's newest stream: its branch, its files and the state of its commits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StreamFiles {
    branch: String,
    files: Vec<StreamFile>,
    /// `Stream.commits.state` ("ff", "have", "branch", …).
    commits: Option<String>,
}

/// What to do with the peer's stream.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// Nothing to take.
    Skip,
    /// The peer works on another branch.
    Branch(String),
    /// Files that need a choice (absolute paths).
    Conflict(Vec<String>),
    /// Only comparisons still running: look again later.
    Check,
    /// Files with unsaved editors here.
    Held(Vec<String>),
    Apply {
        rels: Vec<String>,
        expect: Vec<(String, Option<String>)>,
        commits: bool,
    },
}

fn file_of(f: &Value) -> StreamFile {
    let text = |k: &str| f.get(k).and_then(Value::as_str).map(str::to_string);
    StreamFile {
        rel: text("rel").unwrap_or_default(),
        path: text("path").unwrap_or_default(),
        state: text("state").unwrap_or_default(),
        oid: text("oid"),
        local: text("local"),
        orig: text("orig"),
    }
}

/// The old names of renames as absolute paths (as the windows send their unsaved paths).
fn absolute_origs(files: &mut StreamFiles, repo: &RepoRef) {
    for f in &mut files.files {
        f.orig = f.orig.take().map(|o| display(&repo.abs(&o)));
    }
}

/// A `Stream` value of `sync.status` → [`StreamFiles`].
fn stream_files(v: &Value) -> StreamFiles {
    let text = |x: Option<&Value>| x.and_then(Value::as_str).map(str::to_string);
    let list = v.get("files").and_then(Value::as_array);
    let files = list.map(|l| l.iter().map(file_of).collect());
    let commits = v.get("commits").and_then(|c| c.get("state"));
    StreamFiles {
        branch: text(v.get("branch")).unwrap_or_default(),
        files: files.unwrap_or_default(),
        commits: text(commits),
    }
}

/// The peer's copy of something this computer uploaded is no news (an echo of an older version
/// would otherwise look like a change on both sides).
fn drop_stale(files: &mut StreamFiles, rt: Option<&Runtime>, marks: &Marks) {
    for f in &mut files.files {
        if !matches!(f.state.as_str(), "clean" | "merge" | "conflict") {
            continue;
        }
        let theirs = f.oid.as_deref();
        let sent = rt.is_some_and(|r| r.is_mine(&f.rel, theirs));
        let marked = marks
            .get(&f.rel)
            .is_some_and(|m| m.oid.as_deref() == theirs);
        if sent || marked {
            f.state = "have".to_string();
        }
    }
}

/// Stream file states that need a choice (`check`: a comparison still running).
const BLOCKED: [&str; 4] = ["conflict", "markers", "expired", "check"];

/// The Get decision (pure). Files that are `have`, `outside` or unknown are left alone; any file
/// that needs a choice pauses the link, so does a held one or another branch.
fn decide(stream: &StreamFiles, holds: &BTreeSet<String>, branch: Option<&str>) -> Decision {
    let take = |f: &&StreamFile| matches!(f.state.as_str(), "clean" | "merge");
    let blocked = |f: &&StreamFile| BLOCKED.contains(&f.state.as_str());
    let commits = stream.commits.as_deref() == Some("ff");
    let all = stream.files.iter();
    let work: Vec<&StreamFile> = all.filter(|f| take(f) || blocked(f)).collect();
    if work.is_empty() && !commits {
        return Decision::Skip;
    }
    if branch != Some(stream.branch.as_str()) {
        return Decision::Branch(stream.branch.clone());
    }
    let stuck: Vec<&StreamFile> = work.iter().copied().filter(blocked).collect();
    if !stuck.is_empty() {
        let need: Vec<String> = stuck
            .iter()
            .filter(|f| f.state != "check")
            .map(|f| f.path.clone())
            .collect();
        if need.is_empty() {
            return Decision::Check;
        }
        return Decision::Conflict(need);
    }
    // A rename also removes its old name: an unsaved editor of either holds the Get.
    let mut held: Vec<String> = Vec::new();
    for f in &work {
        if holds.contains(&norm_path(&f.path)) {
            held.push(f.path.clone());
        }
        if let Some(orig) = f.orig.as_ref().filter(|o| holds.contains(&norm_path(o))) {
            held.push(orig.clone());
        }
    }
    if !held.is_empty() {
        return Decision::Held(held);
    }
    let pair = |f: &&StreamFile| (f.rel.clone(), f.local.clone());
    Decision::Apply {
        rels: work.iter().map(|f| f.rel.clone()).collect(),
        expect: work.iter().map(pair).collect(),
        commits,
    }
}

/// The absolute paths of a result list (`applied`, `conflicts`, `skipped`).
fn result_paths(v: &Value, list: &str, reason: Option<&str>) -> Vec<String> {
    let Some(items) = v.get(list).and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for i in items {
        let why = i.get("reason").and_then(Value::as_str);
        if reason.is_some_and(|r| why != Some(r)) {
            continue;
        }
        if let Some(p) = i.get("path").and_then(Value::as_str) {
            out.push(p.to_string());
        }
    }
    out
}

/// What the Get step takes from one version of the peer's stream.
struct Plan {
    stream: StreamState,
    files: StreamFiles,
    version: (String, u64),
    rels: Vec<String>,
    expect: Vec<Oid>,
    commits: bool,
}

/// Takes the peer's newest upload when nothing is in the way.
fn get_step(core: &Arc<Core>, rec: &LinkRec, o: &Opened, force: bool) -> Result<GetDone, Stop> {
    get_from(core, rec, o, force, true)
}

/// [`get_step`]; `may_fetch`: when the upload is based on commits this computer lacks, a quiet
/// fetch (and fast-forward) runs first and the stream is looked at again.
fn get_from(
    core: &Arc<Core>,
    rec: &LinkRec,
    o: &Opened,
    force: bool,
    may_fetch: bool,
) -> Result<GetDone, Stop> {
    let repo = &o.repo;
    let streams = syncstore::streams_for(core, &repo.tags, &repo.hash);
    let peer = rec.peer_machine.as_str();
    let theirs: Vec<StreamState> = streams.into_iter().filter(|s| s.machine == peer).collect();
    restore_buffers(core, rec, o, &theirs);
    let Some(stream) = theirs.into_iter().max_by_key(|s| s.at) else {
        return Ok(GetDone::NotRun);
    };
    let version = (stream.id.clone(), stream.at);
    let key = rec.key();
    let paused = {
        let st = lock(&core.auto);
        st.runtime.get(&key).is_some_and(|r| r.state.get_pause())
    };
    if !force && !paused && rec.last_stream.as_ref() == Some(&version) {
        return Ok(GetDone::NotRun);
    }
    let one = std::slice::from_ref(&stream);
    let values = syncget::streams_value(core, &rec.ws, repo, one);
    let values = values.map_err(|e| Stop::of(&e))?;
    let Some(value) = values.first() else {
        return Ok(GetDone::NotRun);
    };
    let mut files = stream_files(value);
    let fetch = may_fetch && needs_fetch(repo, &stream, value, &files.branch);
    if fetch && quiet_fetch(core, rec, o, &stream) {
        let again = open_link(core, rec)?;
        return get_from(core, rec, &again, true, false);
    }
    absolute_origs(&mut files, repo);
    let marks = syncstore::uploads_for(core, &repo.wt);
    let (holds, in_repo) = {
        let st = lock(&core.auto);
        drop_stale(&mut files, st.runtime.get(&key), &marks);
        (held_paths(&st.holds), held_in(&st.holds, &repo.top))
    };
    let pause = |state: State, detail: Option<String>, paths: Vec<String>| {
        Err(Stop::Pause(Pause::new(state, detail, paths)))
    };
    match decide(&files, &holds, repo.branch.as_deref()) {
        Decision::Skip => {
            note_stream(core, &key, Some(&version), false);
            Ok(GetDone::Clear)
        }
        Decision::Check => Err(Stop::Same),
        Decision::Branch(b) => pause(State::Branch, Some(b), Vec::new()),
        Decision::Conflict(paths) => pause(State::Conflict, None, paths),
        Decision::Held(paths) => pause(State::Held, None, paths),
        Decision::Apply {
            rels,
            expect,
            commits,
        } => {
            // A fast-forward also rewrites files the stream does not list: the commits wait
            // while an editor of this repository has unsaved changes.
            if commits && !in_repo.is_empty() {
                return pause(State::Held, None, in_repo);
            }
            let plan = Plan {
                stream,
                files,
                version,
                rels,
                expect,
                commits,
            };
            take(core, rec, o, plan)
        }
    }
}

/// The peer's upload is based on commits this computer does not have (same branch): its HEAD
/// was pushed and is not here, or a file's original version or the commits' base is missing.
fn needs_fetch(repo: &RepoRef, stream: &StreamState, value: &Value, branch: &str) -> bool {
    if repo.branch.as_deref() != Some(branch) {
        return false;
    }
    let commits = value.get("commits").and_then(|c| c.get("state"));
    let base_commits = commits.and_then(Value::as_str) == Some("needs-base");
    let no_base = |f: &Value| f.get("reason").and_then(Value::as_str) == Some(syncget::NO_BASE);
    let list = value.get("files").and_then(Value::as_array);
    let base_files = list.is_some_and(|l| l.iter().any(no_base));
    let head = stream.head.as_deref().filter(|_| stream.pushed);
    let missing = head.is_some_and(|h| {
        let spec = format!("{h}^{{commit}}");
        let found = syncgit::rev_parse(&repo.top, &spec).ok().flatten();
        found.is_none()
    });
    base_commits || base_files || missing
}

/// A quiet `git fetch` and a fast-forward of the branch (only the fetch while an editor of the
/// repository has unsaved changes), once per version of the peer's stream. True when it ran.
fn quiet_fetch(core: &Arc<Core>, rec: &LinkRec, o: &Opened, stream: &StreamState) -> bool {
    let version = format!("{}\n{}", stream.id, stream.at);
    let repo = &o.repo;
    let held = {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let rt = s.runtime.entry(rec.key()).or_default();
        if rt.fetched_for.as_deref() == Some(version.as_str()) {
            return false;
        }
        rt.fetched_for = Some(version);
        !held_in(&s.holds, &repo.top).is_empty()
    };
    let Ok(guard) = crate::sync::lock_repo(&repo.repo_key, "get", &repo.top) else {
        return false;
    };
    let auth = |url: &str| crate::github::token_auth(core, url);
    let p = json!({"root": display(&repo.top)});
    let pulled = !held && crate::gitnet::pull_in(&o.w, &p, &auth).is_ok();
    let fetched = pulled || crate::gitnet::fetch_in(&o.w, &p, &auth).is_ok();
    drop(guard);
    if fetched {
        git::on_activity_now(core, &o.w);
        let how = if pulled {
            "fetched and fast-forwarded"
        } else {
            "fetched"
        };
        core.log(&format!(
            "sync-auto: {how} {} for {}",
            rec.top, rec.peer_name
        ));
    }
    fetched
}

/// `sync.apply` of the chosen files (and commits), then the echo and the version are noted.
fn take(core: &Arc<Core>, rec: &LinkRec, o: &Opened, plan: Plan) -> Result<GetDone, Stop> {
    let repo = &o.repo;
    let targets: Vec<String> = plan
        .files
        .files
        .iter()
        .filter(|f| plan.rels.contains(&f.rel))
        .map(|f| f.path.clone())
        .collect();
    let guard = crate::sync::lock_repo(&repo.repo_key, "get", &repo.top);
    let guard = guard.map_err(|e| Stop::of(&e))?;
    running(core, rec, State::Getting);
    syncgit::clean_tmp(&repo.common);
    let req = ApplyReq {
        paths: Some(plan.rels),
        commits: plan.commits,
        choices: HashMap::new(),
        expect: plan.expect.into_iter().collect(),
        ..Default::default()
    };
    let result = syncget::apply(core, &o.w, repo, &o.key, &plan.stream, &req);
    drop(guard);
    git::on_activity_now(core, &o.w);
    syncstore::emit_changed(core, &rec.ws, "apply");
    let v = match result {
        Ok(v) => v,
        // One file only: unsaved in an editor, or changed meanwhile (look again).
        Err(e) if e.code == "E_CONFLICT" && e.message.contains("unsaved") => {
            return Err(Stop::Pause(Pause::new(State::Held, None, targets)));
        }
        Err(e) if e.code == "E_CONFLICT" => return Err(Stop::Same),
        Err(e) => return Err(Stop::of(&e)),
    };
    let applied = result_paths(&v, "applied", None);
    let conflicts = result_paths(&v, "conflicts", None);
    let unsaved = result_paths(&v, "skipped", Some("unsaved"));
    let changed = result_paths(&v, "skipped", Some("changed since you looked"));
    let how = v.get("commits").and_then(|c| c.get("how"));
    let how = how.and_then(Value::as_str).unwrap_or("have");
    let tip = v.get("commits").and_then(|c| c.get("tip"));
    let tip = tip.and_then(Value::as_str).map(str::to_string);
    let moved = how != "have";
    let done: HashSet<String> = applied.iter().map(|p| norm_path(p.as_str())).collect();
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(rec.key()).or_default();
        for f in &plan.files.files {
            if done.contains(&norm_path(&f.path)) {
                rt.echo.insert(f.rel.clone(), f.oid.clone());
                rt.uploaded.remove(&f.rel);
            }
        }
        if how == "ff" {
            rt.echo_head = tip;
        }
    }
    // A version with files left over is looked at again next time.
    let clean = conflicts.is_empty() && unsaved.is_empty() && changed.is_empty();
    let version = clean.then_some(&plan.version);
    note_stream(core, &rec.key(), version, !applied.is_empty() || moved);
    let n = applied.len();
    if n > 0 || moved {
        let peer = &rec.peer_name;
        core.log(&format!("sync-auto: got {n} files from {peer}"));
    }
    let pause = if !conflicts.is_empty() {
        Some(Pause::new(State::Conflict, None, conflicts))
    } else if !unsaved.is_empty() {
        Some(Pause::new(State::Held, None, unsaved))
    } else {
        None
    };
    Ok(GetDone::Took { files: n, pause })
}

/// Records the peer's stream version as taken (`None`: to be looked at again) and the time of a
/// Get.
fn note_stream(core: &Core, key: &str, version: Option<&(String, u64)>, got: bool) {
    let mut st = state(core);
    let s = &mut *st;
    let Some(l) = s.links.iter_mut().find(|l| l.key() == key) else {
        return;
    };
    let same = l.last_stream.as_ref() == version;
    l.last_stream = version.cloned();
    if got {
        l.last_get = Some(now_ms());
    }
    if !same || got {
        save(core, &s.links);
    }
}

// ---- announcing ------------------------------------------------------------------------------

/// A step starts: `sync.auto {state:"uploading"|"getting"}` (the link's state stays).
fn running(core: &Core, rec: &LinkRec, step: State) {
    let v = {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(rec.key()).or_default();
        rt.running = true;
        let mut v = event(rec, rt, None, None);
        set_field(&mut v, "state", Value::from(step.as_str()));
        v
    };
    core.emit_ws(&rec.ws, "sync.auto", v);
}

/// The new state of a link after its steps: a pause (the Get step's first), else idle when the
/// Get step found nothing in the way, else idle instead of a server state once a step worked.
/// Events: one per finished step, else one when the state changed.
fn finish(core: &Core, rec: &LinkRec, up: &UpResult, get: &GetResult) {
    let now = Instant::now();
    let up_files = match up {
        Ok(Some(n)) => Some(*n),
        _ => None,
    };
    let (get_files, get_pause, clear) = match get {
        Ok(GetDone::Clear) => (None, None, true),
        Ok(GetDone::Took { files, pause }) => (Some(*files), pause.clone(), pause.is_none()),
        Err(Stop::Pause(p)) => (None, Some(p.clone()), false),
        _ => (None, None, false),
    };
    let up_pause = match up {
        Err(Stop::Pause(p)) => Some(p.clone()),
        _ => None,
    };
    let worked = up_files.is_some() || matches!(get, Ok(GetDone::Clear | GetDone::Took { .. }));
    let mut events: Vec<Value> = Vec::new();
    let mut paused: Option<State> = None;
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(rec.key()).or_default();
        let before = rt.signature();
        let was = rt.state;
        if let Some(p) = get_pause.as_ref().or(up_pause.as_ref()) {
            rt.set(p);
        } else if clear || (worked && was.net_pause()) {
            rt.set(&Pause::default());
        }
        if get_files.is_some_and(|n| n > 0) {
            rt.from = Some(rec.peer_name.clone());
        }
        if matches!(up, Err(Stop::Pause(_) | Stop::Busy)) {
            rt.up_failed();
        }
        let away = matches!(rt.state, State::Offline | State::NoServer);
        let slow = away || rt.code == "E_SYNC_FULL";
        if slow && (get_pause.is_some() || up_pause.is_some()) {
            rt.strikes = rt.strikes.saturating_add(1);
            let wait = if rt.strikes == 1 {
                BACKOFF_FIRST
            } else {
                BACKOFF_NEXT
            };
            rt.backoff = Some(now + wait);
        } else if worked {
            rt.strikes = 0;
            rt.backoff = None;
        }
        if worked {
            rt.touched(now);
        }
        let after = rt.signature();
        if let Some(n) = up_files {
            events.push(event(rec, rt, Some(n), None));
        }
        if let Some(n) = get_files {
            events.push(event(rec, rt, Some(n), Some(rec.peer_name.as_str())));
        }
        let told = rt.told.as_deref() == Some(after.as_str());
        if events.is_empty() && (before != after || !told || rt.running) {
            events.push(event(rec, rt, None, None));
        }
        rt.told = Some(after);
        rt.running = false;
        if rt.state != was && rt.state != State::Idle {
            paused = Some(rt.state);
        }
    }
    if let Some(s) = paused {
        core.log(&format!("sync-auto: paused ({}) {}", s.as_str(), rec.top));
    }
    for v in events {
        core.emit_ws(&rec.ws, "sync.auto", v);
    }
}

// ---- handoff (2.4): publish links, link views, flush ------------------------------------------

/// The publish link of a checkout (C3).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn ensure_publish(
    _core: &Arc<Core>,
    _ck: &crate::syncwt::CheckoutEntry,
) -> Result<(), SvcError> {
    Ok(())
}

/// Removes the publish link of worktree `wt` (C3).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn drop_publish(_core: &Arc<Core>, _wt: &str) {}

/// A link as the handoff status shows it (C3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct LinkView {
    pub ws: String,
    pub wt: String,
    pub kind: String,
    pub peer_machine: String,
    pub peer_top: Option<String>,
    pub peer_wt: Option<String>,
    pub state: String,
    pub last_up: Option<u64>,
    pub caught_up: bool,
    pub seeded: bool,
    pub pending: bool,
    pub secret: Vec<String>,
}

/// Every link, as [`LinkView`]s.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn link_views(_core: &Core) -> Vec<LinkView> {
    Vec::new()
}

/// What a mirror link knows beyond [`link_for_mirror`]'s arguments (C6.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) struct LinkExtra {
    pub peer_wt: Option<String>,
    pub peer_top: Option<String>,
    pub origin: Option<(String, String)>,
    pub tags: Option<Vec<String>>,
}

/// [`link_for_mirror`] plus `extra` (C6.5). The stub makes the 2.3 link and ignores `extra`.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn link_for_mirror_ex(
    core: &Arc<Core>,
    w: &Workspace,
    root: &str,
    peer: (&str, &str),
    peer_ws: Option<&str>,
    _extra: LinkExtra,
) -> Result<(String, bool), SvcError> {
    link_for_mirror(core, w, root, peer, peer_ws)
}

/// The flush's upload step (C4.4): (done, left).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn flush(_core: &Arc<Core>, _budget: Duration) -> (u32, u32) {
    (0, 0)
}

/// Holds (`on`) or releases the uploads of the checkout at `top` (C11).
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn hold_upload(_core: &Core, _top: &Path, _reason: &str, _on: bool) {}

/// Whether folder `ws` has everything its peer announced (C11.7); `None`: not known.
#[allow(dead_code)] // h0 stub, removed at integration
pub(crate) fn caught_up(_core: &Core, _ws: &str) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use crate::syncgit::test_repo;

    const PEER: &str = "01PEERMACHINE0000000000000";
    const KEY: &str = "0123456789abcdef";

    fn file(rel: &str, state: &str) -> StreamFile {
        StreamFile {
            rel: rel.to_string(),
            path: format!("/r/{rel}"),
            state: state.to_string(),
            oid: Some(format!("{rel}-theirs")),
            local: Some(format!("{rel}-mine")),
            orig: None,
        }
    }

    fn stream(branch: &str, list: &[(&str, &str)]) -> StreamFiles {
        StreamFiles {
            branch: branch.to_string(),
            files: list.iter().map(|(rel, state)| file(rel, state)).collect(),
            commits: None,
        }
    }

    fn rec(ws: &str) -> LinkRec {
        LinkRec {
            ws: ws.to_string(),
            top: "/r".to_string(),
            repo_key: KEY.to_string(),
            tags: vec!["t".to_string()],
            branch: Some("main".to_string()),
            peer_machine: PEER.to_string(),
            peer_name: "WINDOWS-PC".to_string(),
            peer_ws: None,
            since: 1,
            last_up: None,
            last_get: None,
            last_stream: None,
        }
    }

    fn oids(list: &[(&str, &str)]) -> Vec<Oid> {
        let one = |(rel, oid): &(&str, &str)| (rel.to_string(), Some(oid.to_string()));
        list.iter().map(one).collect()
    }

    fn all_held(core: &Core) -> BTreeSet<String> {
        held_paths(&lock(&core.auto).holds)
    }

    #[test]
    fn links_round_trip_and_limit() {
        // The limit and the update of an existing link (pure).
        let mut list: Vec<LinkRec> = Vec::new();
        for i in 0..MAX_LINKS {
            let made = upsert(&mut list, rec(&format!("{i:016x}")));
            assert_eq!(made.unwrap(), i);
        }
        let more = upsert(&mut list, rec("ffffffffffffffff"));
        assert_eq!(more.unwrap_err().code, "E_LIMIT");
        let mut again = rec(&format!("{:016x}", 3));
        again.peer_name = "MACBOOK".to_string();
        assert_eq!(upsert(&mut list, again).unwrap(), 3);
        assert_eq!(list.len(), MAX_LINKS);
        assert_eq!(list[3].peer_name, "MACBOOK");
        // A real link: made, listed, saved, loaded again, removed.
        let Some(dir) = test_repo("syncauto-link", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("syncauto-link-core");
        syncstore::test_set_key(&core);
        let info = crate::workspace::open_folder(&core, &dir).unwrap();
        let ws = info["ws"].as_str().unwrap().to_string();
        let me = Caller::test(1, "c1");
        let bad = json!({"ws": ws, "peer": {"machineId": "x"}, "on": true});
        assert_eq!(link(&core, &bad, &me).unwrap_err().code, "E_BADPARAM");
        let peer = json!({"machineId": PEER, "name": " WINDOWS-PC\u{7} ", "ws": ws});
        let p = json!({"ws": ws, "peer": peer, "on": true});
        let made = link(&core, &p, &me).unwrap();
        assert_eq!(made["peer"]["name"], "WINDOWS-PC");
        assert_eq!(made["peer"]["ws"], ws.as_str());
        assert_eq!(made["state"], "idle");
        assert_eq!(made["on"], true);
        let mut want: Vec<String> = Vec::new();
        for t in made["tags"].as_array().unwrap() {
            want.push(t.as_str().unwrap().to_string());
        }
        want.sort();
        assert_eq!(linked_tags(&core), want);
        let listed = links(&core, &json!({}), &me).unwrap();
        assert_eq!(listed["links"].as_array().unwrap().len(), 1);
        let saved = lock(&core.auto).links.clone();
        {
            let mut st = lock(&core.auto);
            st.loaded = false;
            st.links.clear();
        }
        let listed = links(&core, &json!({"ws": ws}), &me).unwrap();
        assert_eq!(listed["links"][0]["root"], made["root"]);
        assert_eq!(lock(&core.auto).links, saved);
        let other = json!({"ws": "0000000000000000"});
        let none = links(&core, &other, &me).unwrap();
        assert!(none["links"].as_array().unwrap().is_empty());
        let off = json!({"ws": ws, "on": false});
        assert_eq!(link(&core, &off, &me).unwrap(), Value::Null);
        assert!(lock(&core.auto).links.is_empty());
        let now = json!({"ws": ws, "now": "upload"});
        assert_eq!(auto_now(&core, &now, &me).unwrap_err().code, "E_NOTFOUND");
        let wrong = json!({"ws": ws, "now": "later"});
        assert_eq!(auto_now(&core, &wrong, &me).unwrap_err().code, "E_BADPARAM");
        crate::watch::stop(&core.workspace_by_id(&ws).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn holds_follow_clients() {
        let (core, base) = test_core("syncauto-holds");
        let ws = KEY;
        let a = Caller::test(1, "c1");
        let b = Caller::test(1, "c2");
        let c = Caller::test(2, "c1");
        for (who, path) in [(&a, "/r/a.txt"), (&b, "/r/b.txt"), (&c, "/r/c.txt")] {
            let p = json!({"ws": ws, "paths": [path]});
            assert_eq!(hold(&core, &p, who).unwrap(), Value::Bool(true));
        }
        assert_eq!(all_held(&core).len(), 3);
        assert!(all_held(&core).contains(&norm_path("/r/a.txt")));
        forget_holds(&core, 1, Some("c1"));
        assert_eq!(all_held(&core).len(), 2);
        assert!(!all_held(&core).contains(&norm_path("/r/a.txt")));
        forget_holds(&core, 1, None);
        let left = BTreeSet::from([norm_path("/r/c.txt")]);
        assert_eq!(all_held(&core), left);
        let clear = json!({"ws": ws, "paths": []});
        hold(&core, &clear, &c).unwrap();
        assert!(all_held(&core).is_empty());
        let bad = json!({"ws": ws, "paths": [1]});
        assert_eq!(hold(&core, &bad, &c).unwrap_err().code, "E_BADPARAM");
        let bad = json!({"ws": "x", "paths": []});
        assert_eq!(hold(&core, &bad, &c).unwrap_err().code, "E_BADPARAM");
        // A smaller list releases paths; a larger one does not.
        let mut holds = Holds::new();
        let key: HoldKey = (1, "c1".to_string(), ws.to_string());
        let two = BTreeSet::from(["a".to_string(), "b".to_string()]);
        assert!(!set_hold(&mut holds, key.clone(), two));
        let one = BTreeSet::from(["a".to_string()]);
        assert!(set_hold(&mut holds, key.clone(), one));
        assert!(set_hold(&mut holds, key, BTreeSet::new()));
        assert!(holds.is_empty());
        // The held paths of one repository, as the windows sent them.
        let sent = BTreeSet::from(["/r/A.txt".to_string(), "/other/b.txt".to_string()]);
        set_hold(&mut holds, (2, "c9".to_string(), ws.to_string()), sent);
        assert_eq!(
            held_in(&holds, Path::new("/r")),
            vec!["/r/A.txt".to_string()]
        );
        assert!(held_in(&holds, Path::new("/r/A")).is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn stable_fingerprint_debounces() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut rt = Runtime::default();
        // First seen, then not stable for 3 s yet.
        assert_eq!(rt.plan_upload("a", at(0), false), UpPlan::Wait);
        assert_eq!(rt.plan_upload("a", at(1), false), UpPlan::Wait);
        assert_eq!(rt.plan_upload("a", at(3), false), UpPlan::Send);
        rt.mark_sent("a");
        assert_eq!(rt.plan_upload("a", at(10), false), UpPlan::Nothing);
        // Activity keeps the upload waiting until the folder is quiet …
        rt.activity = Some(at(20));
        rt.burst = Some(at(20));
        assert_eq!(rt.plan_upload("b", at(20), false), UpPlan::Wait);
        rt.activity = Some(at(22));
        assert_eq!(rt.plan_upload("b", at(23), false), UpPlan::Wait);
        assert_eq!(rt.plan_upload("b", at(25), false), UpPlan::Send);
        // … but never more than 20 s.
        rt.mark_sent("b");
        rt.activity = Some(at(30));
        rt.burst = Some(at(30));
        assert_eq!(rt.plan_upload("c", at(31), false), UpPlan::Wait);
        rt.activity = Some(at(50));
        assert_eq!(rt.plan_upload("d", at(50), false), UpPlan::Send);
        // Forced (`sync.auto {now:"upload"}`), unless nothing changed.
        rt.mark_sent("d");
        assert_eq!(rt.plan_upload("e", at(60), true), UpPlan::Send);
        assert_eq!(rt.plan_upload("d", at(60), true), UpPlan::Nothing);
        // A failed upload waits for the next tick.
        rt.seen = Some(("e".to_string(), at(60)));
        rt.up_failed();
        assert!(rt.seen.is_none());
        // What is due: a tick, a pending fingerprint, quiet activity, a fetch.
        let fresh = Runtime::default();
        assert_eq!(fresh.due(at(0), false), Due::default());
        let both = Due {
            up: true,
            get: true,
        };
        assert_eq!(fresh.due(at(0), true), both);
        let pending = Runtime {
            seen: Some(("x".to_string(), at(0))),
            ..Runtime::default()
        };
        assert!(!pending.due(at(1), false).up);
        assert!(pending.due(at(3), false).up);
        let busy = Runtime {
            activity: Some(at(9)),
            burst: Some(at(0)),
            ..Runtime::default()
        };
        // Not quiet and not overdue, then overdue.
        assert!(!busy.due(at(10), false).up);
        assert!(busy.due(at(20), false).up);
        let fetched = Runtime {
            get_due: true,
            backoff: Some(at(100)),
            ..Runtime::default()
        };
        assert_eq!(fetched.due(at(10), true), Due::default());
        assert!(fetched.due(at(101), false).get);
    }

    #[test]
    fn echo_is_not_uploaded() {
        let o = |s: &str| Some(s.to_string());
        let mut rt = Runtime::default();
        rt.echo.insert("a.txt".to_string(), o("o1"));
        rt.echo.insert("gone.txt".to_string(), None);
        assert!(rt.nothing_new(&oids(&[("a.txt", "o1")])));
        // Not a candidate any more.
        assert!(!rt.echo.contains_key("gone.txt"));
        let with_b = oids(&[("a.txt", "o1"), ("b.txt", "o2")]);
        assert!(!rt.nothing_new(&with_b));
        assert!(rt.echo.contains_key("a.txt"));
        assert!(!rt.nothing_new(&oids(&[("a.txt", "o9")])));
        assert!(rt.echo.is_empty(), "the file changed: no echo any more");
        assert!(!rt.nothing_new(&[]));
        // What the last upload sent is no news either, unless one of its paths is gone.
        rt.echo.insert("a.txt".to_string(), o("o1"));
        rt.uploaded.insert("b.txt".to_string(), o("o2"));
        assert!(rt.nothing_new(&with_b));
        assert!(
            !rt.nothing_new(&oids(&[("a.txt", "o1")])),
            "b.txt is not a change any more"
        );
        assert!(!rt.nothing_new(&oids(&[("a.txt", "o1"), ("b.txt", "o3")])));
        // The peer's copy of what this computer uploaded is no news.
        for n in 0..10 {
            rt.remember_mine("x.txt".to_string(), o(&format!("v{n}")));
        }
        assert!(rt.is_mine("x.txt", Some("v9")));
        assert!(rt.is_mine("x.txt", Some("v2")));
        assert!(!rt.is_mine("x.txt", Some("v1")), "only the newest 8");
        let mut files = stream("main", &[("x.txt", "merge"), ("y.txt", "clean")]);
        if let Some(f) = files.files.get_mut(0) {
            f.oid = o("v9");
        }
        let mark = UploadMark {
            oid: o("y.txt-theirs"),
            ..UploadMark::default()
        };
        let marks = Marks::from([("y.txt".to_string(), mark)]);
        drop_stale(&mut files, Some(&rt), &marks);
        assert!(files.files.iter().all(|f| f.state == "have"));
        let none = BTreeSet::new();
        assert_eq!(decide(&files, &none, Some("main")), Decision::Skip);
    }

    #[test]
    fn conflicts_pause_and_held_paths_pause() {
        let none = BTreeSet::new();
        let main = Some("main");
        let clean = stream("main", &[("a.txt", "clean"), ("b.txt", "have")]);
        let want = Decision::Apply {
            rels: vec!["a.txt".to_string()],
            expect: vec![("a.txt".to_string(), Some("a.txt-mine".to_string()))],
            commits: false,
        };
        assert_eq!(decide(&clean, &none, main), want);
        let list = [
            ("a.txt", "clean"),
            ("b.txt", "conflict"),
            ("c.txt", "check"),
        ];
        let mixed = stream("main", &list);
        let paths = vec!["/r/b.txt".to_string()];
        assert_eq!(decide(&mixed, &none, main), Decision::Conflict(paths));
        let checking = stream("main", &[("a.txt", "merge"), ("c.txt", "check")]);
        assert_eq!(decide(&checking, &none, main), Decision::Check);
        let expired = stream("main", &[("e.txt", "expired")]);
        let paths = vec!["/r/e.txt".to_string()];
        assert_eq!(decide(&expired, &none, main), Decision::Conflict(paths));
        let outside = stream("main", &[("o.txt", "outside"), ("h.txt", "have")]);
        assert_eq!(decide(&outside, &none, main), Decision::Skip);
        let holds = BTreeSet::from([norm_path("/r/a.txt")]);
        let paths = vec!["/r/a.txt".to_string()];
        assert_eq!(decide(&clean, &holds, main), Decision::Held(paths));
        let other = BTreeSet::from([norm_path("/r/z.txt")]);
        let d = decide(&clean, &other, main);
        assert!(matches!(d, Decision::Apply { .. }));
        // A rename whose old name is unsaved in an editor: Get would remove it.
        let mut renamed = stream("main", &[("new.txt", "clean")]);
        if let Some(f) = renamed.files.get_mut(0) {
            f.orig = Some("/r/old.txt".to_string());
        }
        let holds = BTreeSet::from([norm_path("/r/old.txt")]);
        let paths = vec!["/r/old.txt".to_string()];
        assert_eq!(decide(&renamed, &holds, main), Decision::Held(paths));
        let mut commits_only = stream("main", &[]);
        commits_only.commits = Some("ff".to_string());
        let want = Decision::Apply {
            rels: Vec::new(),
            expect: Vec::new(),
            commits: true,
        };
        assert_eq!(decide(&commits_only, &none, main), want);
        commits_only.commits = Some("branch".to_string());
        assert_eq!(decide(&commits_only, &none, main), Decision::Skip);
        // The paths of an apply result.
        let skipped = json!([
            {"path": "/r/b.txt", "reason": "unsaved"},
            {"path": "/r/c.txt", "reason": "x"},
        ]);
        let v = json!({"applied": [{"path": "/r/a.txt", "how": "theirs"}], "skipped": skipped});
        assert_eq!(result_paths(&v, "applied", None), vec!["/r/a.txt"]);
        let unsaved = result_paths(&v, "skipped", Some("unsaved"));
        assert_eq!(unsaved, vec!["/r/b.txt"]);
        assert!(result_paths(&v, "conflicts", None).is_empty());
    }

    #[test]
    fn branch_mismatch_pauses() {
        let none = BTreeSet::new();
        let theirs = stream("feature-x", &[("a.txt", "clean")]);
        let want = Decision::Branch("feature-x".to_string());
        assert_eq!(decide(&theirs, &none, Some("main")), want);
        // Detached here.
        assert_eq!(decide(&theirs, &none, None), want);
        let nothing = stream("feature-x", &[("a.txt", "have")]);
        assert_eq!(decide(&nothing, &none, Some("main")), Decision::Skip);
        // The state shapes: a branch pause names the branch, a held one its paths.
        let mut rt = Runtime::default();
        let p = Pause::new(State::Branch, Some("feature-x".to_string()), Vec::new());
        rt.set(&p);
        let r = rec(KEY);
        let v = event(&r, &rt, None, None);
        assert_eq!(v["state"], "branch");
        assert_eq!(v["detail"], "feature-x");
        let held = vec!["/r/a.txt".to_string()];
        rt.set(&Pause::new(State::Held, None, held));
        let v = link_value(&r, Some(&rt));
        assert_eq!(v["state"], "held");
        assert_eq!(v["held"], json!(["/r/a.txt"]));
        assert!(v.get("detail").is_none());
        let off = SvcError::new("E_SYNC_OFFLINE", "cannot be reached");
        assert_eq!(Pause::of(&off).state, State::Offline);
        assert_eq!(Stop::of(&SvcError::new("E_BUSY", "busy")), Stop::Busy);
        assert!(State::Conflict.get_pause());
        assert!(State::NoServer.net_pause());
    }

    #[test]
    fn idle_links_slow_down_and_spread() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut rt = Runtime::default();
        let spread = Duration::from_secs(2);
        // The first look: one tick and the link's share after the start.
        assert!(!rt.tick_due(t0, spread));
        assert!(!rt.tick_due(at(16), spread));
        assert!(rt.tick_due(at(17), spread));
        // Nothing happened: the next look is 5 minutes later.
        assert!(!rt.tick_due(at(300), spread));
        assert!(rt.tick_due(at(317), spread));
        // Something happened: every 15 s again, until it was quiet for 10 minutes.
        rt.touched(at(400));
        assert!(!rt.tick_due(at(414), spread));
        assert!(rt.tick_due(at(415), spread));
        assert!(rt.tick_due(at(430), spread));
        assert!(rt.tick_due(at(1001), spread));
        assert!(!rt.tick_due(at(1100), spread));
        assert!(rt.tick_due(at(1301), spread));
        // Each link has its own share of the tick, the same every time.
        let a = stagger("0123456789abcdef\n1");
        assert_eq!(a, stagger("0123456789abcdef\n1"));
        assert!(a < TICK);
        let share = |i: u32| stagger(&format!("k{i}")).as_millis();
        let shares: BTreeSet<u128> = (0..8).map(share).collect();
        assert!(shares.len() > 1);
    }

    #[test]
    fn buffer_paths_and_line_ends() {
        let top = std::env::temp_dir().join("tp-r");
        let rel = rel_in(&top, &display(&top.join("src").join("a.txt")));
        assert_eq!(rel.as_deref(), Some("src/a.txt"));
        assert_eq!(rel_in(&top, &display(&top)), None);
        let outside = std::env::temp_dir().join("tp-other").join("a.txt");
        assert_eq!(rel_in(&top, &display(&outside)), None);
        assert_eq!(with_line_ends("a\r\nb\n", Some(true)), "a\r\nb\r\n");
        assert_eq!(with_line_ends("a\r\nb\n", Some(false)), "a\nb\n");
        assert_eq!(with_line_ends("a\r\nb\n", None), "a\r\nb\n");
    }

    #[test]
    fn missing_commits_bring_a_quiet_fetch() {
        let Some(dir) = test_repo("auto-needs-fetch", &["a.txt"]) else {
            return;
        };
        let repo = crate::syncgit::test_ref(&dir);
        let main = repo.branch.clone().unwrap_or_default();
        let mut theirs = StreamState {
            branch: main.clone(),
            head: repo.head.clone(),
            pushed: true,
            ..StreamState::default()
        };
        let plain = json!({"files": [{"reason": null}], "commits": {"state": "fast-forward"}});
        // The peer's pushed HEAD is here: nothing to fetch.
        assert!(!needs_fetch(&repo, &theirs, &plain, &main));
        // A pushed HEAD that is not here, on this branch.
        theirs.head = Some("b".repeat(40));
        assert!(needs_fetch(&repo, &theirs, &plain, &main));
        assert!(!needs_fetch(&repo, &theirs, &plain, "other"));
        theirs.pushed = false;
        assert!(!needs_fetch(&repo, &theirs, &plain, &main));
        // Get needs the original version of a file, or the commits' base.
        let base = json!({"commits": {"state": "needs-base"}});
        assert!(needs_fetch(&repo, &theirs, &base, &main));
        let no_base = json!({"files": [{"reason": syncget::NO_BASE}]});
        assert!(needs_fetch(&repo, &theirs, &no_base, &main));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
