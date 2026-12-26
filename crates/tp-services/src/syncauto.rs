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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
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
use crate::syncpace::{self, Class};
use crate::syncstore::{self, LinkMaps, StreamState, UploadMark};
use crate::syncup::{self, BufferUp, Cand, Listed, Op, UploadCtx, UploadReq};
use crate::util::{atomic_write, display, hex, load_json, lock, now_ms, path_starts_with, sha256};
use crate::workspace::valid_ws;

const LINKS_FILE: &str = "links.json";
/// Links per computer (publish links included).
const MAX_LINKS: usize = 256;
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
const TOO_MANY: &str = "too many linked folders (at most 256): stop syncing one first";
const OTHER_PEER: &str = "this repository is linked to another computer";
const NOTHING_TO_FOLLOW: &str = "the other computer is not on another branch: nothing to follow";
/// The kinds of link (2.4, C3): a pair link uploads and gets with one computer; a publish link
/// only uploads (for whichever computer continues the work).
const KIND_PAIR: &str = "pair";
const KIND_PUBLISH: &str = "publish";
/// The branch of a detached peer: never followed (C5.8).
const DETACHED: &str = "(detached)";
/// `Pause.code` of a branch pause whose commits went to a `<b>-from-<peer>` branch (C5.8).
const FROM_BRANCH: &str = "frombranch";
/// After a start or a wake, a pair link's upload waits this long at most for its first Get.
const GET_FIRST_MAX: Duration = Duration::from_secs(600);
/// The persisted maps are saved this long after they changed (C5.5).
const MAPS_SAVE: Duration = Duration::from_secs(2);
/// `got` entries live this long, at most this many per link (C5.1b).
const GOT_KEEP_MS: u64 = 30 * 24 * 3600 * 1000;
const GOT_MAX: usize = 5000;
/// Paths of an upload answer's `secret` list, at most.
const SECRET_MAX: usize = 20;
/// A flush uploads at most this many links (C4.4).
const FLUSH_LINKS: usize = 8;
/// A quiet fetch that failed is tried again for the same upload after this long.
const FETCH_RETRY: Duration = Duration::from_secs(600);
/// `tp-seed` looks again this often while another checkout seeds.
const SEED_RETRY: Duration = Duration::from_secs(5);
/// Upload holds (`hold_upload`), at most.
const UP_HOLDS_MAX: usize = 64;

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
    /// "pair" (also when empty: 2.3) or "publish" (2.4, C3).
    #[serde(default)]
    pub kind: String,
    /// The peer's worktree and top whose stream this link takes (C6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_wt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_top: Option<String>,
    /// The worktree (machine, wt) this copy was made from: its tags stay as linked (C6.6).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<(String, String)>,
    /// This checkout's worktree id and its records' path hash (noted at every look).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub wt: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hash: String,
}

impl LinkRec {
    fn key(&self) -> String {
        link_key(&self.ws, &self.repo_key)
    }

    fn is_publish(&self) -> bool {
        self.kind == KIND_PUBLISH
    }

    /// The same checkout: the same repository and worktree id (the same top while either has
    /// no worktree id yet).
    fn same_checkout(&self, repo_key: &str, wt: &str, top: &str) -> bool {
        if self.repo_key != repo_key {
            return false;
        }
        if !self.wt.is_empty() && !wt.is_empty() {
            return self.wt == wt;
        }
        crate::util::same_path(Path::new(&self.top), Path::new(top))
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
    /// The peer HEAD a quiet fetch already ran for, and when it last failed.
    fetched_for: Option<String>,
    fetch_failed: Option<Instant>,
    /// What the Get step received per path (rel → oid; 2.4, C5.1b) and when: uploads send it as
    /// `prev` and never clear it.
    got: HashMap<String, Option<String>>,
    got_at: HashMap<String, u64>,
    /// What the last set listed (C5.2), and the paths it held back as secrets.
    listed: BTreeMap<String, Listed>,
    secret: Vec<String>,
    /// The persisted maps were loaded (`uploads.json`), and since when they changed unsaved.
    maps_loaded: bool,
    maps_dirty: Option<Instant>,
    /// After a start or a wake: the upload waits for a Get after a fetch queued past this mark
    /// (since when, the mark; C5.5).
    get_first: Option<(Instant, u64)>,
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
        if self.sent.as_deref() != Some(fp) {
            self.sent = Some(fp.to_string());
            self.maps_changed();
        }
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

    /// A file the Get step wrote: it is no news to upload (`echo`), and its oid goes along as
    /// `prev` (`got`) until it expires.
    fn note_got(&mut self, rel: &str, oid: Option<String>, at: u64) {
        if self.got.len() >= GOT_MAX && !self.got.contains_key(rel) {
            let oldest = self.got_at.iter().min_by_key(|(_, t)| **t);
            match oldest.map(|(r, _)| r.clone()) {
                Some(r) => {
                    self.got.remove(&r);
                    self.got_at.remove(&r);
                }
                None => self.got.clear(),
            }
        }
        self.echo.insert(rel.to_string(), oid.clone());
        self.got.insert(rel.to_string(), oid);
        self.got_at.insert(rel.to_string(), at);
        self.uploaded.remove(rel);
        self.maps_changed();
    }

    /// `got` entries older than 30 days go; so do the paths clean at HEAD now (not in
    /// `dirty`) once an upload sent this computer's commits.
    fn expire_got(&mut self, now: u64, dirty: Option<&[Oid]>) {
        let at = &self.got_at;
        let fresh = |rel: &String| {
            let t = at.get(rel).copied().unwrap_or(0);
            now.saturating_sub(t) < GOT_KEEP_MS
        };
        let kept = |rel: &String| dirty.is_none_or(|d| d.iter().any(|(r, _)| r == rel));
        self.got.retain(|rel, _| fresh(rel) && kept(rel));
        let got = &self.got;
        self.got_at.retain(|rel, _| got.contains_key(rel));
    }

    /// `UploadReq.prev`: the oid last received per path (deletes have none).
    fn prev(&self) -> HashMap<String, String> {
        let some = |(rel, oid): (&String, &Option<String>)| Some((rel.clone(), oid.clone()?));
        self.got.iter().filter_map(some).collect()
    }

    /// An upload went through: its fingerprint and paths are remembered and the echo goes
    /// (`got` stays; `head`: the commits went too). The answer's `listed` and `secret` are
    /// kept.
    fn uploaded_now(&mut self, fp: &str, current: &[Oid], head: Option<&str>, answer: &Value) {
        self.mark_sent(fp);
        self.echo.clear();
        self.echo_head = None;
        let now = now_ms();
        match head {
            Some(head) => {
                self.bundled = Some(head.to_string());
                self.expire_got(now, Some(current));
            }
            None => self.expire_got(now, None),
        }
        self.uploaded = current.iter().cloned().collect();
        for (rel, oid) in current {
            self.remember_mine(rel.clone(), oid.clone());
        }
        let listed = answer.get("listed").cloned();
        if let Some(listed) = listed.and_then(|v| serde_json::from_value(v).ok()) {
            self.listed = listed;
        }
        if let Some(list) = answer.get("secret").and_then(Value::as_array) {
            let names = list.iter().filter_map(Value::as_str).take(SECRET_MAX);
            self.secret = names.map(str::to_string).collect();
        }
        self.maps_changed();
    }

    fn maps_changed(&mut self) {
        if self.maps_dirty.is_none() {
            self.maps_dirty = Some(Instant::now());
        }
    }

    /// The maps `uploads.json` keeps (C5.5).
    fn maps(&self) -> LinkMaps {
        LinkMaps {
            echo: self.echo.clone().into_iter().collect(),
            got: self.got.clone().into_iter().collect(),
            got_at: self.got_at.clone().into_iter().collect(),
            mine: self.mine.clone().into_iter().collect(),
            uploaded: self.uploaded.clone().into_iter().collect(),
            listed: self.listed.clone(),
            echo_head: self.echo_head.clone(),
            sent: self.sent.clone(),
            bundled: self.bundled.clone(),
        }
    }

    fn load_maps(&mut self, m: LinkMaps) {
        self.maps_loaded = true;
        self.echo = m.echo.into_iter().collect();
        self.got = m.got.into_iter().collect();
        self.got_at = m.got_at.into_iter().collect();
        self.mine = m.mine.into_iter().collect();
        self.uploaded = m.uploaded.into_iter().collect();
        self.listed = m.listed;
        self.echo_head = m.echo_head;
        self.sent = m.sent;
        self.bundled = m.bundled;
    }

    /// The upload waits for the first Get after a start or a wake (C5.5), 10 minutes at most.
    fn waits_for_get(&mut self, now: Instant) -> bool {
        let Some((since, _)) = self.get_first else {
            return false;
        };
        if now.saturating_duration_since(since) < GET_FIRST_MAX {
            return true;
        }
        self.get_first = None;
        false
    }

    /// The Get step looked at the newest peer stream after the fetch ticket `done` ended.
    fn get_ran(&mut self, done: u64) {
        if self.get_first.is_some_and(|(_, mark)| done > mark) {
            self.get_first = None;
        }
    }

    /// Changes not uploaded yet: activity, or a change seen and not sent.
    fn pending(&self) -> bool {
        let unsent = |(fp, _): &(String, Instant)| self.sent.as_deref() != Some(fp.as_str());
        self.activity.is_some() || self.seen.as_ref().is_some_and(unsent)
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
    /// Upload holds (`hold_upload`): normalised path → reason (2.4, C11).
    up_holds: BTreeMap<String, String>,
    /// Bulk work for `tp-seed` (C4.1): the unseeded links in line, the one running, and whether
    /// the thread runs (else unseeded links upload as any other).
    seeds: VecDeque<String>,
    seeding: Option<SeedRun>,
    seeder: bool,
}

/// The seed upload running on `tp-seed`.
#[derive(Debug)]
struct SeedRun {
    key: String,
    cancel: Arc<AtomicBool>,
    /// Preempted by edits of the same checkout (their upload comes next).
    edited: bool,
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
    let kind_ok = matches!(rec.kind.as_str(), "" | KIND_PAIR | KIND_PUBLISH);
    // Only a publish link has no peer (2.3 drops it at load).
    let peer_ok = if rec.is_publish() {
        rec.peer_machine.is_empty()
    } else {
        crate::syncfmt::valid_machine(&rec.peer_machine)
    };
    ids_ok && kind_ok && peer_ok && !rec.top.is_empty()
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

/// Puts the pair link `rec` into `links` (C3): the link with its key, else the link of its
/// checkout in another folder, is updated (one link per checkout: one stream writer); a publish
/// link becomes the pair link and keeps its times and runtime, whatever its folder.
/// `keep_other`: a link to another computer stays (`E_EXISTS`). (index, new: the checkout was
/// not linked to that computer before).
fn place_pair(
    links: &mut Vec<LinkRec>,
    runtime: &mut HashMap<String, Runtime>,
    mut rec: LinkRec,
    keep_other: bool,
) -> Result<(usize, bool), SvcError> {
    let key = rec.key();
    let by_key = links.iter().position(|l| l.key() == key);
    let of_checkout = |l: &LinkRec| l.same_checkout(&rec.repo_key, &rec.wt, &rec.top);
    let found = by_key.or_else(|| links.iter().position(of_checkout));
    let Some(i) = found else {
        if links.len() >= MAX_LINKS {
            return Err(SvcError::new("E_LIMIT", TOO_MANY));
        }
        links.push(rec);
        return Ok((links.len() - 1, true));
    };
    if links.get(i).is_some_and(LinkRec::is_publish) {
        let old = links.remove(i);
        rec.since = old.since;
        rec.last_up = old.last_up;
        rec.last_get = old.last_get;
        if let Some(rt) = runtime.remove(&old.key()) {
            runtime.insert(key, rt);
        }
        links.insert(i, rec);
        return Ok((i, true));
    }
    let old = links.get(i);
    let new = old.is_none_or(|l| l.peer_machine != rec.peer_machine);
    if keep_other && new {
        return Err(SvcError::new("E_EXISTS", OTHER_PEER));
    }
    if let Some(old) = links.get_mut(i) {
        old.top = rec.top;
        old.tags = rec.tags;
        old.branch = rec.branch;
        old.peer_machine = rec.peer_machine;
        old.peer_name = rec.peer_name;
        old.peer_ws = rec.peer_ws;
        old.kind = KIND_PAIR.to_string();
        old.peer_wt = rec.peer_wt;
        old.peer_top = rec.peer_top;
        old.origin = rec.origin;
        if !rec.wt.is_empty() {
            old.wt = rec.wt;
        }
        if !rec.hash.is_empty() {
            old.hash = rec.hash;
        }
    }
    Ok((i, new))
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
    let made = make_link(core, &w, root, peer, false, LinkExtra::default())?;
    Ok(made.value)
}

/// What [`make_link`] did.
struct Made {
    value: Value,
    key: String,
    /// False when the repository was linked to that computer already.
    new: bool,
}

/// Links the repository at `root` of folder `w` (its first one without `root`) with the peer
/// (C3: the link of that checkout in another folder is updated, its publish link replaced).
/// `keep_other`: a link of that checkout to another computer stays (`E_EXISTS`).
fn make_link(
    core: &Arc<Core>,
    w: &Workspace,
    root: Option<&str>,
    peer: Peer,
    keep_other: bool,
    extra: LinkExtra,
) -> Result<Made, SvcError> {
    git::require_git()?;
    let loc = syncgit::pick_repo(w, root)?;
    let key = syncstore::key(core)?;
    let found = syncgit::scan(&loc.top, &loc.sub)?;
    let repo = syncgit::repo_from(&w.machine_id, &loc, &found.info, Some(&*key))?;
    // A worktree copy keeps the tags it is linked with (C6.6).
    let tags = match extra.tags {
        Some(tags) if extra.origin.is_some() && !tags.is_empty() => tags,
        _ => repo.tags.clone(),
    };
    if tags.is_empty() {
        return Err(SvcError::new("E_BADPARAM", NO_TAGS));
    }
    syncgit::remember(core, &repo, &w.ws);
    let rec = LinkRec {
        ws: w.ws.clone(),
        top: display(&repo.top),
        repo_key: repo.repo_key.clone(),
        tags,
        branch: repo.branch.clone(),
        peer_machine: peer.machine,
        peer_name: peer.name,
        peer_ws: peer.ws,
        since: now_ms(),
        last_up: None,
        last_get: None,
        last_stream: None,
        kind: KIND_PAIR.to_string(),
        peer_wt: extra.peer_wt,
        peer_top: extra.peer_top,
        origin: extra.origin,
        wt: repo.wt.clone(),
        hash: repo.hash.clone(),
    };
    let mark = syncstore::fetch_mark(core);
    let (value, rec_key, new) = {
        let mut st = state(core);
        let s = &mut *st;
        let (i, new) = place_pair(&mut s.links, &mut s.runtime, rec, keep_other)?;
        save(core, &s.links);
        let saved = s.links.get(i).cloned();
        let rec_key = saved.as_ref().map_or_else(String::new, LinkRec::key);
        let rt = s.runtime.entry(rec_key.clone()).or_default();
        rt.get_due = true;
        rt.touched(Instant::now());
        if new && rt.get_first.is_none() {
            // A new peer: what it has comes first (C5.5).
            rt.get_first = Some((Instant::now(), mark));
        }
        s.wake = true;
        (saved.map(|l| link_value(&l, Some(&*rt))), rec_key, new)
    };
    if new {
        fetch_for_get(core);
    }
    core.auto_wake.notify_all();
    core.log(&format!("sync-auto: linked {}", display(&repo.top)));
    Ok(Made {
        value: value.unwrap_or(Value::Null),
        key: rec_key,
        new,
    })
}

/// The link is as the catalogue has it already.
fn as_listed(l: &LinkRec, peer: &Peer, extra: &LinkExtra) -> bool {
    let tags = extra.origin.is_none() || extra.tags.as_ref().is_none_or(|t| *t == l.tags);
    let same_peer = l.peer_name == peer.name && l.peer_ws == peer.ws;
    let same_wt = l.peer_wt == extra.peer_wt && l.peer_top == extra.peer_top;
    same_peer && same_wt && l.origin == extra.origin && tags
}

/// Removes the links with these keys (the mirror of a computer was turned off).
pub(crate) fn unlink_keys(core: &Core, keys: &[String]) {
    drop_links(core, |l| keys.contains(&l.key()));
}

/// The versions this computer uploaded on the link of folder `ws`'s repository `repo_key`
/// (`ApplyReq.mine`, C5.6); empty without a link.
pub(crate) fn mine_of(
    core: &Core,
    ws: &str,
    repo_key: &str,
) -> HashMap<String, Vec<Option<String>>> {
    let st = lock(&core.auto);
    let rt = st.runtime.get(&link_key(ws, repo_key));
    rt.map(|r| r.mine.clone()).unwrap_or_default()
}

/// What the Get step received from computer `machine` on the link of folder `ws`'s repository
/// `repo_key` (rel → oid, `None`: a delete; `got` and the echo): ff-prep takes that version as
/// the uploader's own (`ApplyReq.received`, C5.6). Empty without a link to `machine`.
pub(crate) fn received_of(
    core: &Core,
    ws: &str,
    repo_key: &str,
    machine: &str,
) -> HashMap<String, Option<String>> {
    let st = state(core);
    let key = link_key(ws, repo_key);
    let peer = st
        .links
        .iter()
        .any(|l| l.key() == key && l.peer_machine == machine);
    let Some(rt) = st.runtime.get(&key).filter(|_| peer) else {
        return HashMap::new();
    };
    let mut out = rt.echo.clone();
    out.extend(rt.got.iter().map(|(rel, oid)| (rel.clone(), oid.clone())));
    out
}

/// The keys of the links to worktree `peer_wt` of computer `machine` (its copies here, C6.6).
pub(crate) fn link_keys_of(core: &Core, machine: &str, peer_wt: &str) -> Vec<String> {
    let st = state(core);
    let to = |l: &&LinkRec| l.peer_machine == machine && l.peer_wt.as_deref() == Some(peer_wt);
    st.links.iter().filter(to).map(LinkRec::key).collect()
}

/// Tests: link `key` as a Get leaves it once it took the peer's stream `version`.
#[cfg(test)]
pub(crate) fn test_took(core: &Core, key: &str, version: (String, u64)) {
    note_stream(core, key, Some(&version), true);
    if let Some(rt) = lock(&core.auto).runtime.get_mut(key) {
        rt.get_first = None;
    }
}

/// Tests: (link `key` took no stream yet, its first Get is still to come).
#[cfg(test)]
pub(crate) fn test_fresh(core: &Core, key: &str) -> Option<(bool, bool)> {
    let st = state(core);
    let link = st.links.iter().find(|l| l.key() == key)?;
    let first = st.runtime.get(key).is_some_and(|r| r.get_first.is_some());
    Some((link.last_stream.is_none(), first))
}

/// Removes the links of checkout `wt` here, publish and pair: its worktree left `git worktree
/// list` (C6.1), so a link of it could only show "the folder is gone" and keep its place.
pub(crate) fn drop_checkout_links(core: &Core, wt: &str) {
    if wt.is_empty() {
        return;
    }
    drop_links(core, |l| l.wt == wt);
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
    for l in st.links.iter().filter(|l| !l.is_publish()) {
        if ws.is_none_or(|w| l.ws == w) {
            list.push(link_value(l, st.runtime.get(&l.key())));
        }
    }
    Ok(json!({ "links": list }))
}

/// `sync.auto {ws, root?, now:"upload"|"get"}` → `Link`: runs that step now (waits at most 60 s
/// for a busy repository). `{follow:true}` first switches to the branch the peer is on (C5.8).
pub(crate) fn auto_now(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let follow = opt_bool(p, "follow", false);
    let due = if follow {
        Due {
            up: false,
            get: true,
        }
    } else {
        match req_str(p, "now")? {
            "upload" => Due {
                up: true,
                get: false,
            },
            "get" => Due {
                up: false,
                get: true,
            },
            _ => return Err(SvcError::bad_param("now")),
        }
    };
    git::require_git()?;
    let root = opt_str(p, "root")?.filter(|r| !r.is_empty());
    let loc = syncgit::pick_repo(&w, root)?;
    let repo_key = syncgit::repo_key(&loc.common);
    let key = link_key(&w.ws, &repo_key);
    let top = display(&loc.top);
    let found = {
        let st = state(core);
        let ours = |l: &&LinkRec| {
            let same = l.key() == key || l.same_checkout(&repo_key, "", &top);
            same && !l.is_publish()
        };
        st.links.iter().find(ours).cloned()
    };
    let Some(rec) = found else {
        return Err(SvcError::new("E_NOTFOUND", NOT_LINKED));
    };
    let key = rec.key();
    if follow {
        follow_now(core, &rec)?;
    }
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
    let st = state(core);
    let pairs = st.links.iter().filter(|l| !l.is_publish());
    pairs.cloned().collect()
}

/// A fetch ended (syncstore): every link looks for its peer's uploads.
pub(crate) fn after_fetch(core: &Core) {
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        if s.links.is_empty() {
            return;
        }
        for l in s.links.iter().filter(|l| !l.is_publish()) {
            s.runtime.entry(l.key()).or_default().get_due = true;
        }
        s.wake = true;
    }
    core.auto_wake.notify_all();
}

/// The tags of every pair link: the timer fetches them even without a window open on the folder
/// (the push fetches find them in `repos.json`: every look at a link remembers its repository).
pub(crate) fn linked_tags(core: &Core) -> Vec<String> {
    let st = state(core);
    let pairs = st.links.iter().filter(|l| !l.is_publish());
    let mut tags: Vec<String> = pairs.flat_map(|l| l.tags.clone()).collect();
    tags.sort();
    tags.dedup();
    tags
}

/// Starts the worker thread `sync-auto` (and `tp-seed`) once.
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
        return;
    }
    let weak = Arc::downgrade(core);
    let seeder = std::thread::Builder::new()
        .name("tp-seed".to_string())
        .spawn(move || seed_worker(&weak));
    match seeder {
        Ok(_) => lock(&core.auto).seeder = true,
        Err(e) => core.log(&format!("sync-auto: could not start the seeding: {e}")),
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
    stagger_in(key, TICK)
}

/// [`stagger`] over `span`.
fn stagger_in(key: &str, span: Duration) -> Duration {
    let digest = sha256(key.as_bytes());
    let mut n: u64 = 0;
    for b in digest.iter().take(8) {
        n = (n << 8) | u64::from(*b);
    }
    let span = u64::try_from(span.as_millis()).unwrap_or(u64::MAX).max(1);
    Duration::from_millis(n % span)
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

/// One look at every link whose steps are due. An unseeded link uploads on `tp-seed` (C4.1), a
/// held one does not upload (C11), a publish link never Gets (C3), and a pair link uploads after
/// its first Get (C5.5).
fn pass(core: &Arc<Core>) {
    let now = Instant::now();
    let watched = watched_ws(core);
    let fetched = syncstore::fetches_done(core);
    let todo: Vec<(LinkRec, Due)> = {
        let mut st = state(core);
        let s = &mut *st;
        let mut out = Vec::new();
        for l in &s.links {
            let key = l.key();
            // A publish link no watcher tells of changes looks every 5 minutes from the start.
            let spread = if l.is_publish() && !watched.contains(&l.ws) {
                stagger_in(&key, IDLE_TICK)
            } else {
                stagger(&key)
            };
            let held = upload_held(&s.up_holds, &l.top);
            let rt = s.runtime.entry(key.clone()).or_default();
            if rt.get_first.is_some_and(|(_, mark)| fetched > mark) {
                rt.get_due = true;
            }
            let tick = rt.tick_due(now, spread);
            let mut due = allowed(rt.due(now, tick), l, held);
            if !l.is_publish() && rt.waits_for_get(now) {
                due.up = false;
            }
            let seeding = s.seeding.as_mut().filter(|r| r.key == key);
            let unseeded = l.last_up.is_none() && rt.sent.is_none();
            let active = rt.activity.is_some();
            match route(s.seeder, due.up && unseeded, active, seeding.is_some()) {
                Route::Here => {}
                Route::Queue => {
                    due.up = false;
                    if !s.seeds.contains(&key) {
                        s.seeds.push_back(key.clone());
                    }
                }
                Route::Preempt => {
                    if let Some(run) = seeding {
                        run.cancel.store(true, Ordering::SeqCst);
                        run.edited = true;
                    }
                    continue;
                }
                Route::Wait => continue,
            }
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
    save_maps(core, false);
}

/// The folders whose file watcher runs (their links hear of changes at once).
fn watched_ws(core: &Core) -> HashSet<String> {
    let loaded = core.loaded();
    let watched = loaded.iter().filter(|w| crate::watch::mode(w) != "none");
    watched.map(|w| w.ws.clone()).collect()
}

/// The steps a link may run: a publish link never Gets (C3), a held one does not upload (C11).
fn allowed(due: Due, rec: &LinkRec, held: bool) -> Due {
    Due {
        up: due.up && !held,
        get: due.get && !rec.is_publish(),
    }
}

/// Where a due upload runs (C4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    /// In this pass.
    Here,
    /// In line for `tp-seed`: an unseeded link without activity.
    Queue,
    /// The link's seed runs: edits here preempt it (their upload comes next) …
    Preempt,
    /// … else the link waits for it.
    Wait,
}

fn route(seeder: bool, unseeded: bool, active: bool, seeding: bool) -> Route {
    match (seeding, active) {
        (true, true) => Route::Preempt,
        (true, false) => Route::Wait,
        (false, _) if seeder && unseeded && !active => Route::Queue,
        (false, _) => Route::Here,
    }
}

/// Saves the persisted maps that changed 2 s ago or more (`all`: every changed one; C5.5).
fn save_maps(core: &Core, all: bool) {
    let now = Instant::now();
    let list: Vec<(String, LinkMaps)> = {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let mut out = Vec::new();
        for l in s.links.iter().filter(|l| !l.wt.is_empty()) {
            let Some(rt) = s.runtime.get_mut(&l.key()) else {
                continue;
            };
            let old = |t: &Instant| now.saturating_duration_since(*t) >= MAPS_SAVE;
            if rt.maps_dirty.as_ref().is_some_and(|t| all || old(t)) {
                rt.maps_dirty = None;
                out.push((l.wt.clone(), rt.maps()));
            }
        }
        out
    };
    syncstore::save_link_maps(core, list);
}

/// Loads the link's persisted maps on its first look (C5.5); a pair link's upload then waits for
/// its first Get, after a fetch.
fn ensure_maps(core: &Arc<Core>, rec: &LinkRec, wt: &str) {
    let key = rec.key();
    let loaded = {
        let st = lock(&core.auto);
        st.runtime.get(&key).is_some_and(|r| r.maps_loaded)
    };
    if loaded {
        return;
    }
    let maps = syncstore::link_maps(core, wt);
    let mark = syncstore::fetch_mark(core);
    let pair = !rec.is_publish();
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(key).or_default();
        if rt.maps_loaded {
            return;
        }
        rt.load_maps(maps);
        if pair && rt.get_first.is_none() {
            rt.get_first = Some((Instant::now(), mark));
            rt.get_due = true;
        }
    }
    if pair {
        fetch_for_get(core);
    }
}

/// A fetch for the Get that a link's upload waits for (C5.5); the relay's return brings one
/// otherwise.
fn fetch_for_get(core: &Arc<Core>) {
    if crate::syncnet::net_state(core).state == "ok" {
        syncstore::request_fetch(core, "link");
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
    let mut repo = made.map_err(|e| Stop::of(&e))?;
    // `repos.json` keeps the repository's own tags: a worktree's tag there would replace them.
    let seen = repo.clone();
    if rec.origin.is_some() && !rec.tags.is_empty() {
        // A worktree copy: its stream keeps the tags it was linked with (C6.6).
        repo.tags = rec.tags.clone();
    }
    if repo.tags.is_empty() {
        return Err(Stop::Pause(Pause::error(NO_TAGS)));
    }
    syncgit::remember(core, &seen, &rec.ws);
    refresh_rec(core, rec, &repo);
    ensure_maps(core, rec, &repo.wt);
    Ok(Opened {
        w,
        repo,
        entries: found.entries,
        key,
    })
}

/// Keeps the link's tags (a rotated key), branch, worktree id and path hash current.
fn refresh_rec(core: &Core, rec: &LinkRec, repo: &RepoRef) {
    let same = rec.tags == repo.tags && rec.branch == repo.branch;
    if same && rec.wt == repo.wt && rec.hash == repo.hash {
        return;
    }
    let key = rec.key();
    let mut st = state(core);
    let s = &mut *st;
    if let Some(l) = s.links.iter_mut().find(|l| l.key() == key) {
        l.tags = repo.tags.clone();
        l.branch = repo.branch.clone();
        l.wt = repo.wt.clone();
        l.hash = repo.hash.clone();
        save(core, &s.links);
    }
}

/// Runs the due steps of a link and announces the result. True when the repository was busy.
fn run_link(core: &Arc<Core>, rec: &LinkRec, due: Due, force: bool) -> bool {
    run_steps(core, rec, due, force).0
}

/// [`run_link`]: (the repository was busy, the upload step went through). A publish link runs
/// only the upload step (C3); a held one uploads nothing (C11).
fn run_steps(core: &Arc<Core>, rec: &LinkRec, due: Due, force: bool) -> (bool, bool) {
    let due = allowed(due, rec, false);
    let (up, get) = match open_link(core, rec) {
        Ok(o) => {
            let mut up = Ok(None);
            if due.up {
                up = upload_step(core, rec, &o, force);
                let held = upload_held(&lock(&core.auto).up_holds, &rec.top);
                if !held && !matches!(up, Err(Stop::Pause(_))) {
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
    let up_ok = due.up && up.is_ok();
    finish(core, rec, &up, &get);
    (busy, up_ok)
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
/// files uploaded, or `None` when nothing was sent. Nothing goes while the uploads are held
/// (C11), or before the first Get after a start or a wake (C5.5; unless forced, and a seed
/// waits too); the files of a Get conflict stay out until it is resolved.
fn upload_step(core: &Arc<Core>, rec: &LinkRec, o: &Opened, force: bool) -> UpResult {
    let key = rec.key();
    let gated = !force || syncpace::current().class == Class::Bulk;
    let conflicts = {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let held = upload_held(&s.up_holds, &rec.top);
        let rt = s.runtime.entry(key.clone()).or_default();
        let first = gated && !rec.is_publish() && rt.waits_for_get(Instant::now());
        if held || first {
            return Ok(None);
        }
        conflict_rels(&o.repo.top, &rt.conflicts)
    };
    let none = HashSet::new();
    let found = syncup::candidates(&o.repo, &o.entries, None, &none);
    let mut cands = found.map_err(|e| Stop::of(&e))?;
    let only = keep_out(&mut cands.list, &conflicts);
    let fp = fingerprint(&o.repo, &cands.list);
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
    let (skip, bundle, prev, listed) = {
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
        // A conflicted path is no restore either (C5.4).
        let mut listed = rt.listed.clone();
        listed.retain(|rel, _| !conflicts.contains(rel));
        (skip, bundle, rt.prev(), listed)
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
        only,
        single: None,
        all: true,
        commits: bundle,
        force: HashSet::new(),
        prev,
        listed: Some(listed),
        // A peer may send these oids back as `prev`: they go into the object store (C5.2).
        store_blobs: !rec.is_publish(),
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
        let head = o.repo.head.as_deref().filter(|_| bundle);
        rt.uploaded_now(&fp, &current, head, &v);
        if let Some(l) = s.links.iter_mut().find(|l| l.key() == key) {
            l.last_up = Some(now_ms());
        }
        save(core, &s.links);
    }
    // Today's handoff budget counts the bytes Upload sent (C13; "files" always fits).
    let bytes = v.get("bytes").and_then(Value::as_u64).unwrap_or(0);
    crate::syncpub::budget_ok(core, "files", bytes);
    syncstore::emit_changed(core, &rec.ws, "upload");
    core.log(&format!("sync-auto: uploaded {n} files of {}", rec.top));
    Ok(Some(n))
}

/// The top-relative paths of a Get conflict's files (absolute, as the windows show them).
fn conflict_rels(top: &Path, paths: &[String]) -> HashSet<String> {
    paths.iter().filter_map(|p| rel_in(top, p)).collect()
}

/// Leaves the conflicted paths out of the candidates (C5.5). The paths left, as
/// `UploadReq.only`, when one went.
fn keep_out(cands: &mut Vec<Cand>, out: &HashSet<String>) -> Option<HashSet<String>> {
    if out.is_empty() {
        return None;
    }
    let before = cands.len();
    let kept = |c: &Cand| {
        let orig = c.orig.as_ref().is_none_or(|o| !out.contains(o));
        orig && !out.contains(&c.rel)
    };
    cands.retain(kept);
    (cands.len() != before).then(|| cands.iter().map(|c| c.rel.clone()).collect())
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
    /// The upload waits for commits ([`waits_for_commits`]): its version is looked at again.
    pending: bool,
}

/// Takes the peer's newest upload when nothing is in the way. Once it looked at the stream after
/// a fetch, a waiting upload may go (C5.5).
fn get_step(core: &Arc<Core>, rec: &LinkRec, o: &Opened, force: bool) -> Result<GetDone, Stop> {
    let done = syncstore::fetches_done(core);
    let result = get_from(core, rec, o, force, true);
    let looked = match &result {
        Ok(_) => true,
        Err(Stop::Pause(p)) => p.state.get_pause(),
        Err(_) => false,
    };
    if looked {
        let mut st = lock(&core.auto);
        if let Some(rt) = st.runtime.get_mut(&rec.key()) {
            rt.get_ran(done);
        }
    }
    result
}

/// The peer's streams a link takes (C6.5): only its worktree's when the link names one.
fn peer_streams(streams: Vec<StreamState>, machine: &str, wt: Option<&str>) -> Vec<StreamState> {
    let theirs = |s: &StreamState| s.machine == machine && wt.is_none_or(|w| s.wt == w);
    streams.into_iter().filter(theirs).collect()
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
    let theirs = peer_streams(streams, &rec.peer_machine, rec.peer_wt.as_deref());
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
    let mut ff = if fetch {
        quiet_fetch(core, rec, o, &stream)
    } else {
        None
    };
    if matches!(ff, Some(Ff::Moved | Ff::Nothing)) {
        let again = open_link(core, rec)?;
        return get_from(core, rec, &again, true, false);
    }
    if ff.is_none() && may_fetch {
        ff = Some(catch_up(core, rec, o, &stream));
        if ff == Some(Ff::Moved) {
            let again = open_link(core, rec)?;
            return get_from(core, rec, &again, true, false);
        }
    }
    let pause = |state: State, detail: Option<String>, paths: Vec<String>| {
        Err(Stop::Pause(Pause::new(state, detail, paths)))
    };
    // A fast-forward to the peer's HEAD that waits for an unsaved editor of a file it changes, or
    // for a file here in its way, pauses the link with those files (R4A1).
    match ff {
        Some(Ff::Held(paths)) => return pause(State::Held, None, paths),
        Some(Ff::InWay(paths)) => return pause(State::Conflict, None, paths),
        _ => {}
    }
    let pending = waits_for_commits(core, &key, repo, &stream, fetch);
    absolute_origs(&mut files, repo);
    let marks = syncstore::uploads_for(core, &repo.wt);
    let (holds, in_repo) = {
        let st = lock(&core.auto);
        drop_stale(&mut files, st.runtime.get(&key), &marks);
        (held_paths(&st.holds), held_in(&st.holds, &repo.top))
    };
    match decide(&files, &holds, repo.branch.as_deref()) {
        Decision::Skip => {
            note_stream(core, &key, (!pending).then_some(&version), false);
            Ok(GetDone::Clear)
        }
        Decision::Check => Err(Stop::Same),
        // The peer's branch is followed when nothing here is in the way (C5.8); a detached peer
        // never is.
        Decision::Branch(b) if may_fetch && b != DETACHED => follow(core, rec, o, &stream, &b),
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
                pending,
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

/// What the fast-forward to the peer's HEAD did ([`ff_now`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ff {
    /// HEAD moved.
    Moved,
    /// It waits for the unsaved editors of these files (absolute paths), which it changes.
    Held(Vec<String>),
    /// These files here are in its way (absolute paths, C5.6).
    InWay(Vec<String>),
    /// There is none, or another step holds the repository.
    Nothing,
}

/// A quiet `git fetch` and a fast-forward of the branch, once per version of the peer's stream.
/// `None` when no fetch ran (or it failed), else what the fast-forward did: it waits while an
/// editor has unsaved changes to a file it changes, or while a file here is in its way (C5.6:
/// `ff_prep` stages what is the same and lists the rest).
fn quiet_fetch(core: &Arc<Core>, rec: &LinkRec, o: &Opened, stream: &StreamState) -> Option<Ff> {
    let version = format!("{}\n{}", stream.id, stream.at);
    let repo = &o.repo;
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(rec.key()).or_default();
        // A failed fetch goes again after a while (the other computer may stay off).
        let failed = rt.fetch_failed.map(|t| t.elapsed());
        let retry = failed.is_some_and(|d| d >= FETCH_RETRY);
        if rt.fetched_for.as_deref() == Some(version.as_str()) && !retry {
            return None;
        }
        rt.fetched_for = Some(version);
        rt.fetch_failed = None;
    }
    let auth = |url: &str| crate::github::token_auth(core, url);
    let p = json!({"root": display(&repo.top)});
    // An https remote is fetched through the download proxy (C4.1), at its pace: outside the
    // repository lock, as a fetch moves no branch and writes no file.
    let proxy = syncpace::proxy_port(core);
    if crate::gitnet::fetch_capped(&o.w, &p, &auth, proxy).is_err() {
        let mut st = lock(&core.auto);
        if let Some(rt) = st.runtime.get_mut(&rec.key()) {
            rt.fetch_failed = Some(Instant::now());
        }
        return None;
    }
    track_origin(core, &o.repo, stream);
    let ff = ff_now(core, rec, o, stream);
    git::on_activity_now(core, &o.w);
    let how = if ff == Ff::Moved {
        "fetched and fast-forwarded"
    } else {
        "fetched"
    };
    core.log(&format!(
        "sync-auto: {how} {} for {}",
        rec.top, rec.peer_name
    ));
    Some(ff)
}

/// The peer's HEAD got here another way (a fetch by hand, an earlier fetch whose fast-forward
/// waited for a file in its way): the branch catches up to it on any pass, without a download
/// (R3A2). What the fast-forward did ([`Ff::Nothing`] when none is to come).
fn catch_up(core: &Arc<Core>, rec: &LinkRec, o: &Opened, stream: &StreamState) -> Ff {
    if !head_ahead(&o.repo, stream) {
        return Ff::Nothing;
    }
    let ff = ff_now(core, rec, o, stream);
    if ff == Ff::Moved {
        git::on_activity_now(core, &o.w);
        let (top, peer) = (&rec.top, &rec.peer_name);
        core.log(&format!(
            "sync-auto: {top} fast-forwarded to the HEAD of {peer}"
        ));
    }
    ff
}

/// The peer's HEAD is here, on the branch here, and ahead of HEAD: a fast-forward is to come.
fn head_ahead(repo: &RepoRef, stream: &StreamState) -> bool {
    let Ok(Some(h)) = peer_head_here(repo, stream) else {
        return false;
    };
    let Some(now) = repo.head.as_deref().filter(|now| *now != h) else {
        return false;
    };
    syncgit::is_ancestor(&repo.top, now, &h).unwrap_or(false)
}

/// The peer's upload waits for commits (R3A3): HEAD is behind the peer's HEAD here, or the fetch
/// it needs failed. Its version is not recorded as taken, so the next pass looks again.
fn waits_for_commits(
    core: &Core,
    key: &str,
    repo: &RepoRef,
    stream: &StreamState,
    fetch: bool,
) -> bool {
    let failed = || {
        let st = lock(&core.auto);
        st.runtime
            .get(key)
            .is_some_and(|r| r.fetch_failed.is_some())
    };
    (fetch && failed()) || head_ahead(repo, stream)
}

/// The peer's HEAD commit when it is here and the peer is on the branch here.
fn peer_head_here(repo: &RepoRef, stream: &StreamState) -> Result<Option<String>, SvcError> {
    if repo.branch.as_deref() != Some(stream.branch.as_str()) {
        return Ok(None);
    }
    let Some(h) = stream.head.as_deref().filter(|h| syncgit::valid_oid(h)) else {
        return Ok(None);
    };
    syncgit::rev_parse(&repo.top, &format!("{h}^{{commit}}"))
}

/// A branch without an upstream tracks `origin/<b>` after a quiet fetch when that is the peer's
/// HEAD or behind it (best effort, R3A2): its own uploads then carry their commits too.
fn track_origin(core: &Core, repo: &RepoRef, stream: &StreamState) {
    let top = &repo.top;
    let Some(b) = repo.branch.as_deref() else {
        return;
    };
    if !matches!(syncgit::rev_parse(top, "@{u}"), Ok(None)) {
        return;
    }
    let remote = format!("refs/remotes/origin/{b}");
    let Ok(Some(o)) = syncgit::rev_parse(top, &remote) else {
        return;
    };
    let Ok(Some(h)) = peer_head_here(repo, stream) else {
        return;
    };
    if o != h && !syncgit::is_ancestor(top, &o, &h).unwrap_or(false) {
        return;
    }
    let upstream = format!("--set-upstream-to=origin/{b}");
    let args = ["branch", "-q", upstream.as_str(), b];
    if syncgit::sgit(top, &args, None, syncgit::LONG).is_ok_and(|out| out.code == 0) {
        core.log(&format!(
            "sync-auto: {b} of {} tracks origin/{b}",
            display(top)
        ));
    }
}

/// The fast-forward to the peer's HEAD (else the upstream just fetched), here and under the
/// repository lock: never while an editor has unsaved changes to a file it changes, nor while a
/// file here is in its way (C5.6: `ff_prep` stages what is the same and lists the rest).
fn ff_now(core: &Arc<Core>, rec: &LinkRec, o: &Opened, stream: &StreamState) -> Ff {
    let repo = &o.repo;
    let Ok(Some((from, target))) = ff_target(repo, stream) else {
        return Ff::Nothing;
    };
    let held = held_for_ff(core, repo, &from, &target);
    if !held.is_empty() {
        return Ff::Held(held);
    }
    let Ok(guard) = crate::sync::lock_repo(&repo.repo_key, "get", &repo.top) else {
        return Ff::Nothing;
    };
    let ready = ff_ready(core, rec, o, stream);
    let mut pulled = match &ready {
        Ok(Some((to, _))) if may_pull(&ready) => ff_upstream(&repo.top, to),
        _ => false,
    };
    // A prep whose fast-forward did not happen (the merge failed or did nothing) is put back.
    let prepped = match &ready {
        Ok(Some((_, prep))) => prep.batch.clone(),
        _ => None,
    };
    if let Some(id) = prepped {
        match crate::applylog::roll_back_unmoved(repo, &id) {
            Ok(true) => {
                pulled = false;
                core.log(&format!("sync-auto: ff-prep {id} put back"));
            }
            Ok(false) => {}
            Err(e) => {
                let line = format!("sync-auto: ff-prep {id} not put back: {}", e.message);
                core.log(&line);
            }
        }
    }
    drop(guard);
    if pulled {
        return Ff::Moved;
    }
    let conflicts: &[String] = match &ready {
        Ok(Some((_, prep))) => &prep.conflicts,
        _ => &[],
    };
    let in_way: Vec<String> = conflicts.iter().map(|r| display(&repo.abs(r))).collect();
    if in_way.is_empty() {
        return Ff::Nothing;
    }
    let (n, top) = (in_way.len(), &rec.top);
    core.log(&format!(
        "sync-auto: {n} files here are in the way of the fast-forward of {top}"
    ));
    Ff::InWay(in_way)
}

/// The held paths of the files the fast-forward from `from` to `to` changes: `merge --ff-only`
/// rewrites only those (R4A1). Every held path of the repository when git cannot tell.
fn held_for_ff(core: &Core, repo: &RepoRef, from: &str, to: &str) -> Vec<String> {
    let held = held_in(&lock(&core.auto).holds, &repo.top);
    if held.is_empty() {
        return held;
    }
    let mut args = vec!["diff-tree", "-r", "-z", "--name-only"];
    args.extend(["--no-renames", from, to]);
    let Ok(raw) = syncgit::sgit_ok(&repo.top, "diff-tree", &args, None, syncgit::LONG) else {
        return held;
    };
    let mut changed: BTreeSet<String> = BTreeSet::new();
    for rel in raw.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let rel = String::from_utf8_lossy(rel);
        changed.insert(norm_path(&display(&repo.abs(&rel))));
    }
    let hit = |p: &String| changed.contains(&norm_path(p));
    held.into_iter().filter(hit).collect()
}

/// `merge --ff-only <to>` (the pull's merge without its download): the repository's own
/// filters run, as in a Get's fast-forward.
fn ff_upstream(top: &Path, to: &str) -> bool {
    let mut args = vec!["merge", "--ff-only", "--no-autostash"];
    args.extend(["--no-stat", "-q", to]);
    syncgit::checkout_git(top, &args).is_ok_and(|out| out.code == 0)
}

/// Where the branch here fast-forwards to (R3A2), with HEAD: the peer's HEAD when it is here,
/// else the upstream. `None` when HEAD is there already, past it, or went another way.
fn ff_target(repo: &RepoRef, stream: &StreamState) -> Result<Option<(String, String)>, SvcError> {
    let top = &repo.top;
    let Some(from) = syncgit::rev_parse(top, "HEAD")? else {
        return Ok(None);
    };
    let to = match peer_head_here(repo, stream)? {
        Some(h) => Some(h),
        None => syncgit::rev_parse(top, "@{u}")?,
    };
    let Some(to) = to else {
        return Ok(None);
    };
    if from == to || !syncgit::is_ancestor(top, &from, &to)? {
        return Ok(None);
    }
    Ok(Some((from, to)))
}

/// Readies the work tree for the fast-forward (C5.6): the target and the prep, `None` when there
/// is nothing to fast-forward.
fn ff_ready(
    core: &Arc<Core>,
    rec: &LinkRec,
    o: &Opened,
    stream: &StreamState,
) -> Result<Option<(String, syncget::FfPrep)>, SvcError> {
    let Some((from, to)) = ff_target(&o.repo, stream)? else {
        return Ok(None);
    };
    let got = syncstore::stream_got(core, &stream.id);
    let mine = mine_of(core, &rec.ws, &rec.repo_key);
    let received = received_of(core, &rec.ws, &rec.repo_key, &stream.machine);
    let uploaded = |rel: &str, oid: &str| uploaded_oid(&mine, rel, oid);
    let prep = syncget::ff_prep(core, &o.repo, &from, &to, &got, &uploaded, &received)?;
    Ok(Some((to, prep)))
}

/// The fast-forward may run: there is one, nothing here is in the way of it, and its prep worked.
fn may_pull(ready: &Result<Option<(String, syncget::FfPrep)>, SvcError>) -> bool {
    match ready {
        Ok(Some((_, prep))) => prep.conflicts.is_empty(),
        Ok(None) | Err(_) => false,
    }
}

/// `oid` is one this computer uploaded for `rel`.
fn uploaded_oid(mine: &HashMap<String, Vec<Option<String>>>, rel: &str, oid: &str) -> bool {
    let list = mine.get(rel);
    list.is_some_and(|l| l.iter().any(|o| o.as_deref() == Some(oid)))
}

/// The peer's branch may be followed (C5.8): nothing is held, and every dirty path here is what
/// the Get step wrote (`echo`), or what this computer uploaded and the record says the peer got.
fn may_follow(
    held: bool,
    dirty: &[Oid],
    echo: &HashMap<String, Option<String>>,
    mine: &HashMap<String, Vec<Option<String>>>,
    got: &BTreeMap<String, String>,
) -> bool {
    let fine = |(rel, oid): &Oid| {
        if echo.get(rel) == Some(oid) {
            return true;
        }
        let Some(oid) = oid else {
            return false;
        };
        uploaded_oid(mine, rel, oid) && got.get(rel) == Some(oid)
    };
    !held && dirty.iter().all(fine)
}

/// The peer switched to `branch` (C5.8): this copy follows it when nothing here is in the way,
/// else the link pauses (its action Follow switches with the changes).
fn follow(
    core: &Arc<Core>,
    rec: &LinkRec,
    o: &Opened,
    stream: &StreamState,
    branch: &str,
) -> Result<GetDone, Stop> {
    let repo = &o.repo;
    let key = rec.key();
    let none = HashSet::new();
    let found = syncup::candidates(repo, &o.entries, None, &none).map_err(|e| Stop::of(&e))?;
    let blocking = |why: &&str| !matches!(*why, "unchanged" | "submodule");
    let odd = found.skipped.iter().any(|(_, why)| blocking(why));
    let dirty = current_oids(repo, &found.list).map_err(|e| Stop::of(&e))?;
    let got = syncstore::stream_got(core, &stream.id);
    let (echo, mine, held) = {
        let st = lock(&core.auto);
        let editing = !held_in(&st.holds, &repo.top).is_empty();
        let held = editing || odd || upload_held(&st.up_holds, &rec.top);
        let rt = st.runtime.get(&key);
        let echo = rt.map(|r| r.echo.clone()).unwrap_or_default();
        let mine = rt.map(|r| r.mine.clone()).unwrap_or_default();
        (echo, mine, held)
    };
    let paused = |code: &'static str, detail: &str| {
        let mut p = Pause::new(State::Branch, Some(detail.to_string()), Vec::new());
        p.code = code;
        Err(Stop::Pause(p))
    };
    if !may_follow(held, &dirty, &echo, &mine, &got) {
        return paused("", branch);
    }
    let received = received_of(core, &rec.ws, &rec.repo_key, &stream.machine);
    let uploaded = |rel: &str, oid: &str| uploaded_oid(&mine, rel, oid);
    let mut cx = syncget::FollowCx {
        core,
        key: &o.key,
        repo,
        stream,
        echo: &echo,
        got: &got,
        mine: &uploaded,
        received: &received,
        peer_name: &rec.peer_name,
        fetched: false,
    };
    // A fetch at the download proxy's pace does not hold the repository (R3A4). A failed one is
    // what follow_branch finds missing.
    if let Err(e) = syncget::follow_fetch(&cx) {
        core.log(&format!(
            "sync-auto: {} fetch for {branch}: {}",
            rec.top, e.message
        ));
    }
    cx.fetched = true;
    let guard = crate::sync::lock_repo(&repo.repo_key, "get", &repo.top);
    let guard = guard.map_err(|e| Stop::of(&e))?;
    running(core, rec, State::Getting);
    let result = syncget::follow_branch(&cx);
    drop(guard);
    match result {
        Ok(f) if f.how == FROM_BRANCH => {
            note_from_branch(core, rec, branch, &f.branch);
            paused(FROM_BRANCH, &f.branch)
        }
        Ok(f) => {
            git::on_activity_now(core, &o.w);
            let reset = f.reset.len();
            let line = format!(
                "sync-auto: {} follows {} ({reset} reset)",
                rec.top, f.branch
            );
            core.log(&line);
            let again = open_link(core, rec)?;
            get_from(core, rec, &again, true, false)
        }
        Err(e) => paused(e.code, branch),
    }
}

/// "While you were away" and the problem rows hear that the peer's commits went to branch `to`:
/// this computer has commits on `branch` that the peer never got (C5.8, C12).
fn note_from_branch(core: &Core, rec: &LinkRec, branch: &str, to: &str) {
    let name = Path::new(&rec.top).file_name();
    let project = name.map(|n| n.to_string_lossy().into_owned());
    let item = crate::syncpub::AwayItem::Got {
        machine: rec.peer_machine.clone(),
        name: rec.peer_name.clone(),
        project: project.unwrap_or_default(),
        ws: rec.ws.clone(),
        files: 0,
        commits: 0,
        branch: Some(branch.to_string()),
        from_branch: Some(to.to_string()),
        batch: format!("frombranch {to}"),
    };
    crate::syncpub::away_note(core, item);
}

/// `sync.auto {follow:true}` (C5.8): `git switch` to the branch the peer is on, with the changes
/// here (git refuses when they overlap). A checkout: the repository's own filters run (git-lfs
/// writes its files, not their pointers), as in the Get's follow.
fn follow_now(core: &Core, rec: &LinkRec) -> Result<(), SvcError> {
    let branch = {
        let st = lock(&core.auto);
        let rt = st.runtime.get(&rec.key());
        let paused = rt.filter(|r| r.state == State::Branch && r.code != FROM_BRANCH);
        paused.and_then(|r| r.detail.clone())
    };
    let Some(b) = branch.filter(|b| b != DETACHED && !b.starts_with('-')) else {
        return Err(SvcError::new("E_CONFLICT", NOTHING_TO_FOLLOW));
    };
    let top = Path::new(&rec.top);
    if !syncgit::ref_format_ok(top, &format!("refs/heads/{b}"))? {
        return Err(SvcError::new("E_CONFLICT", NOTHING_TO_FOLLOW));
    }
    let guard = crate::sync::lock_repo(&rec.repo_key, "get", top)?;
    let out = syncgit::checkout_git(top, &["switch", b.as_str()]);
    drop(guard);
    let out = out?;
    if out.code != 0 {
        return Err(SvcError::new("E_CONFLICT", switch_failed(&b, &out.stderr)));
    }
    core.log(&format!("sync-auto: switched {} to {b}", rec.top));
    Ok(())
}

/// What a refused `git switch` says.
fn switch_failed(branch: &str, stderr: &str) -> String {
    if stderr.contains("would be overwritten") {
        return format!("your changes here overlap {branch}: commit or stash them first");
    }
    format!("could not switch to {branch}")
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
        group: None,
        mine: mine_of(core, &rec.ws, &rec.repo_key),
        received: received_of(core, &rec.ws, &rec.repo_key, &plan.stream.machine),
        auto: true,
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
    // A commits conflict moves nothing either (C5.6), nor commits that went another way (R3A1).
    let moved = !matches!(how, "have" | "conflict" | "branch");
    let done: HashSet<String> = applied.iter().map(|p| norm_path(p.as_str())).collect();
    {
        let mut st = lock(&core.auto);
        let rt = st.runtime.entry(rec.key()).or_default();
        let at = now_ms();
        for f in &plan.files.files {
            if done.contains(&norm_path(&f.path)) {
                rt.note_got(&f.rel, f.oid.clone(), at);
            }
        }
        if how == "ff" {
            rt.echo_head = tip;
            rt.maps_changed();
        }
    }
    // A version with files left over is looked at again next time.
    let clean = conflicts.is_empty() && unsaved.is_empty() && changed.is_empty();
    let version = (clean && !plan.pending).then_some(&plan.version);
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

/// The publish link of a checkout (C3): it uploads for whichever computer continues the work and
/// never Gets. Nothing changes when a pair link has the checkout.
pub(crate) fn ensure_publish(
    core: &Arc<Core>,
    ck: &crate::syncwt::CheckoutEntry,
) -> Result<(), SvcError> {
    if !valid_ws(&ck.ws) || !valid_ws(&ck.repo_key) || ck.top.is_empty() {
        return Err(SvcError::bad_param("checkout"));
    }
    if ck.tags.is_empty() {
        return Err(SvcError::new("E_BADPARAM", NO_TAGS));
    }
    let rec = LinkRec {
        ws: ck.ws.clone(),
        top: ck.top.clone(),
        repo_key: ck.repo_key.clone(),
        tags: ck.tags.clone(),
        branch: ck.branch.clone(),
        peer_machine: String::new(),
        peer_name: String::new(),
        peer_ws: None,
        since: now_ms(),
        last_up: None,
        last_get: None,
        last_stream: None,
        kind: KIND_PUBLISH.to_string(),
        peer_wt: None,
        peer_top: None,
        origin: ck.origin.clone(),
        wt: ck.wt.clone(),
        hash: ck.hash.clone(),
    };
    let changed = {
        let mut st = state(core);
        let s = &mut *st;
        let changed = place_publish(&mut s.links, &mut s.runtime, rec)?;
        if changed {
            save(core, &s.links);
            s.wake = true;
        }
        changed
    };
    if changed {
        core.auto_wake.notify_all();
    }
    Ok(())
}

/// Puts the publish link `rec` into `links`: nothing when a pair link has its checkout; the
/// publish link of the checkout is updated (its folder, top and origin; the looks keep its tags,
/// branch and hash current), else it is added. True when something changed.
fn place_publish(
    links: &mut Vec<LinkRec>,
    runtime: &mut HashMap<String, Runtime>,
    rec: LinkRec,
) -> Result<bool, SvcError> {
    let key = rec.key();
    let ours = |l: &LinkRec| l.key() == key || l.same_checkout(&rec.repo_key, &rec.wt, &rec.top);
    let Some(i) = links.iter().position(ours) else {
        if links.len() >= MAX_LINKS {
            return Err(SvcError::new("E_LIMIT", TOO_MANY));
        }
        links.push(rec);
        return Ok(true);
    };
    let Some(old) = links.get_mut(i).filter(|l| l.is_publish()) else {
        return Ok(false);
    };
    let tags = rec.origin.is_none() || old.tags == rec.tags;
    let wt = rec.wt.is_empty() || old.wt == rec.wt;
    let same = old.ws == rec.ws && old.top == rec.top && old.origin == rec.origin;
    if same && tags && wt {
        return Ok(false);
    }
    let old_key = old.key();
    old.ws = rec.ws;
    old.top = rec.top;
    if rec.origin.is_some() {
        old.tags = rec.tags;
    }
    old.origin = rec.origin;
    if !rec.wt.is_empty() {
        old.wt = rec.wt;
    }
    if old.hash.is_empty() {
        old.hash = rec.hash;
    }
    let new_key = old.key();
    if new_key != old_key {
        if let Some(rt) = runtime.remove(&old_key) {
            runtime.insert(new_key, rt);
        }
    }
    Ok(true)
}

/// Removes the publish link of worktree `wt` (C3).
pub(crate) fn drop_publish(core: &Arc<Core>, wt: &str) {
    if wt.is_empty() {
        return;
    }
    drop_links(core, |l| l.is_publish() && l.wt == wt);
}

/// A link as the handoff status shows it (C3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
pub(crate) fn link_views(core: &Core) -> Vec<LinkView> {
    let rows: Vec<(LinkRec, LinkView)> = {
        let st = state(core);
        let row = |l: &LinkRec| (l.clone(), view_of(l, st.runtime.get(&l.key())));
        st.links.iter().map(row).collect()
    };
    let fetching = syncstore::fetch_pending(core);
    let mut out = Vec::with_capacity(rows.len());
    for (l, mut v) in rows {
        let newest = if l.is_publish() {
            None
        } else {
            newest_of(core, &l)
        };
        v.caught_up = link_caught_up(&l, newest.as_ref(), fetching);
        out.push(v);
    }
    out
}

/// A link's view, `caught_up` aside. `seeded`: it uploaded once, or found nothing to send;
/// `state` "frombranch" for a branch pause whose commits went to a `<b>-from-<peer>` branch.
fn view_of(l: &LinkRec, rt: Option<&Runtime>) -> LinkView {
    let state = match rt {
        Some(r) if r.state == State::Branch && r.code == FROM_BRANCH => FROM_BRANCH,
        Some(r) => r.state.as_str(),
        None => State::Idle.as_str(),
    };
    let seeded = l.last_up.is_some() || rt.is_some_and(|r| r.sent.is_some());
    let kind = if l.is_publish() {
        KIND_PUBLISH
    } else {
        KIND_PAIR
    };
    LinkView {
        ws: l.ws.clone(),
        wt: l.wt.clone(),
        kind: kind.to_string(),
        peer_machine: l.peer_machine.clone(),
        peer_top: l.peer_top.clone(),
        peer_wt: l.peer_wt.clone(),
        state: state.to_string(),
        last_up: l.last_up,
        caught_up: false,
        seeded,
        pending: !seeded || rt.is_some_and(Runtime::pending),
        secret: rt.map(|r| r.secret.clone()).unwrap_or_default(),
    }
}

/// The peer's newest stream for a pair link (as its Get step picks it).
fn newest_of(core: &Core, l: &LinkRec) -> Option<(String, u64)> {
    let wt = l.peer_wt.as_deref();
    syncstore::newest_stream(core, &l.tags, &l.hash, &l.peer_machine, wt)
}

/// The link has what its peer announced (C11.7): a publish link always; a pair link once its Get
/// step took (or found nothing in) the peer's newest stream, and no fetch is running.
fn link_caught_up(rec: &LinkRec, newest: Option<&(String, u64)>, fetching: bool) -> bool {
    if rec.is_publish() {
        return true;
    }
    if fetching {
        return false;
    }
    newest.is_none_or(|n| rec.last_stream.as_ref() == Some(n))
}

/// What a mirror link knows beyond [`link_for_mirror_ex`]'s other arguments (C6.5).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinkExtra {
    pub peer_wt: Option<String>,
    pub peer_top: Option<String>,
    pub origin: Option<(String, String)>,
    pub tags: Option<Vec<String>>,
}

/// The mirror's link (`sync.mirror`): the repository at `root` of folder `w` with the computer
/// `peer` = (machineId, name), whose copy is in its folder `peer_ws`. A link of that repository
/// to another computer stays (`E_EXISTS`). Returns the link's key, and whether it is new (false:
/// it was linked to that computer already). `extra` (C6.5): the peer's worktree and top whose
/// stream the link takes, and for a worktree copy its origin and tags.
pub(crate) fn link_for_mirror_ex(
    core: &Arc<Core>,
    w: &Workspace,
    root: &str,
    peer: (&str, &str),
    peer_ws: Option<&str>,
    extra: LinkExtra,
) -> Result<(String, bool), SvcError> {
    let peer = Peer {
        machine: peer.0.to_string(),
        name: crate::syncfmt::clean_text(peer.1.trim(), NAME_MAX),
        ws: peer_ws.filter(|ws| valid_ws(ws)).map(str::to_string),
    };
    // A pass comes every 10 minutes: a link that is already as the catalogue has it stays as it
    // is (no status scan, no write, and its looks keep slowing down while it is idle). A publish
    // link of the checkout is replaced.
    let loc = syncgit::pick_repo(w, Some(root))?;
    let repo_key = syncgit::repo_key(&loc.common);
    let key = link_key(&w.ws, &repo_key);
    let top = display(&loc.top);
    {
        let st = state(core);
        let ours = |l: &&LinkRec| l.key() == key || l.same_checkout(&repo_key, "", &top);
        if let Some(l) = st.links.iter().filter(|l| !l.is_publish()).find(ours) {
            if l.peer_machine != peer.machine {
                return Err(SvcError::new("E_EXISTS", OTHER_PEER));
            }
            if as_listed(l, &peer, &extra) {
                return Ok((l.key(), false));
            }
        }
    }
    let made = make_link(core, w, Some(root), peer, true, extra)?;
    Ok((made.key, made.new))
}

/// The flush's upload step (C4.4): the links with changes not uploaded yet (at most 8, the
/// newest activity first) upload now, without the quiet wait; a seed stops for it. (done, left).
pub(crate) fn flush(core: &Arc<Core>, budget: Duration) -> (u32, u32) {
    let deadline = Instant::now() + budget;
    let todo: Vec<LinkRec> = {
        let st = state(core);
        if let Some(run) = &st.seeding {
            run.cancel.store(true, Ordering::SeqCst);
        }
        let picked = flush_scope(&st.links, &st.runtime, &st.up_holds);
        let rec = |i: usize| st.links.get(i).cloned();
        picked.into_iter().filter_map(rec).collect()
    };
    let total = u32::try_from(todo.len()).unwrap_or(u32::MAX);
    let due = Due {
        up: true,
        get: false,
    };
    let mut done: u32 = 0;
    for rec in &todo {
        if Instant::now() >= deadline || core.is_stopping() {
            break;
        }
        if run_steps(core, rec, due, true).1 {
            done += 1;
        }
    }
    save_maps(core, true);
    (done, total.saturating_sub(done))
}

/// The links a flush uploads (C4.4): with activity or a change seen and not sent, not held, the
/// newest first, at most 8. Idle links are not looked at.
fn flush_scope(
    links: &[LinkRec],
    runtime: &HashMap<String, Runtime>,
    holds: &BTreeMap<String, String>,
) -> Vec<usize> {
    let mut list: Vec<(Option<Instant>, usize)> = Vec::new();
    for (i, l) in links.iter().enumerate() {
        let Some(rt) = runtime.get(&l.key()) else {
            continue;
        };
        if rt.pending() && !upload_held(holds, &l.top) {
            let seen = rt.seen.as_ref().map(|(_, at)| *at);
            list.push((rt.activity.or(seen), i));
        }
    }
    list.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    list.into_iter().take(FLUSH_LINKS).map(|p| p.1).collect()
}

/// Holds (`on`) or releases the uploads of the checkout at `top` (C11): its links (and those
/// inside it) upload nothing meanwhile; their Get goes on.
pub(crate) fn hold_upload(core: &Core, top: &Path, reason: &str, on: bool) {
    let key = norm_path(&display(top));
    let full = {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        if !on {
            s.up_holds.remove(&key);
            s.wake = true;
            false
        } else if s.up_holds.len() >= UP_HOLDS_MAX && !s.up_holds.contains_key(&key) {
            true
        } else {
            s.up_holds.insert(key, reason.to_string());
            false
        }
    };
    if full {
        core.log("sync-auto: too many upload holds: one was not kept");
    } else if !on {
        core.auto_wake.notify_all();
    }
}

/// The uploads of the checkout at `top` are held: a hold on it or on a folder around it.
fn upload_held(holds: &BTreeMap<String, String>, top: &str) -> bool {
    if holds.is_empty() {
        return false;
    }
    let top = norm_path(top);
    let around = |h: &String| {
        let rest = top.strip_prefix(h.as_str());
        rest.is_some_and(|r| r.is_empty() || r.starts_with(['/', '\\']))
    };
    holds.keys().any(around)
}

/// Whether folder `ws` has everything its peer announced (C11.7); `None`: no pair link there.
pub(crate) fn caught_up(core: &Core, ws: &str) -> Option<bool> {
    let pairs: Vec<LinkRec> = {
        let st = state(core);
        let ours = |l: &&LinkRec| l.ws == ws && !l.is_publish();
        st.links.iter().filter(ours).cloned().collect()
    };
    if pairs.is_empty() {
        return None;
    }
    let fetching = syncstore::fetch_pending(core);
    let all = |l: &LinkRec| link_caught_up(l, newest_of(core, l).as_ref(), fetching);
    Some(pairs.iter().all(all))
}

/// The relay is back after more than 30 s away (a wake, C5.5): the pair links' uploads wait for
/// their Get after the next fetch.
pub(crate) fn after_away(core: &Core) {
    let mark = syncstore::fetch_mark(core);
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let now = Instant::now();
        for l in s.links.iter().filter(|l| !l.is_publish()) {
            let rt = s.runtime.entry(l.key()).or_default();
            rt.get_first = Some((now, mark));
            rt.get_due = true;
        }
        s.wake = true;
    }
    core.auto_wake.notify_all();
}

// ---- tp-seed (C4.1) --------------------------------------------------------------------------

/// `tp-seed`: the unseeded links upload here, one at a time, as Bulk work that edits and
/// flushes preempt, so the `sync-auto` pass never waits behind a first upload.
fn seed_worker(weak: &Weak<Core>) {
    loop {
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        if let Some(key) = next_seed(&core) {
            seed_one(&core, &key);
        }
    }
}

/// The next link in line to seed (waits up to a second for one).
fn next_seed(core: &Core) -> Option<String> {
    let mut st = lock(&core.auto);
    if st.seeds.is_empty() {
        let waited = core.auto_wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    st.seeds.front().cloned()
}

/// Seeds the link `key` (its first upload) when the seed gate lets it (S3: one checkout at a
/// time, in priority order).
fn seed_one(core: &Arc<Core>, key: &str) {
    let Some(_turn) = crate::syncpub::seed_gate(core) else {
        rest(core, SEED_RETRY);
        return;
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let found = {
        let mut st = state(core);
        let s = &mut *st;
        s.seeds.retain(|k| k != key);
        let found = s.links.iter().find(|l| l.key() == key).cloned();
        if found.is_some() {
            s.seeding = Some(SeedRun {
                key: key.to_string(),
                cancel: Arc::clone(&cancel),
                edited: false,
            });
        }
        found
    };
    let Some(rec) = found else {
        return;
    };
    let due = Due {
        up: true,
        get: false,
    };
    let flag = Arc::clone(&cancel);
    let seed = || syncpace::with_cancel(flag, || run_steps(core, &rec, due, true));
    syncpace::with_class(Class::Bulk, seed);
    {
        let mut st = lock(&core.auto);
        let s = &mut *st;
        let edited = s.seeding.take().is_some_and(|r| r.edited);
        if edited {
            // The edits' upload comes next, in the pass.
            let rt = s.runtime.entry(key.to_string()).or_default();
            let now = Instant::now();
            rt.activity = Some(now);
            if rt.burst.is_none() {
                rt.burst = Some(now);
            }
        } else if cancel.load(Ordering::SeqCst) && !s.seeds.iter().any(|k| k == key) {
            // A flush stopped it: it seeds again later.
            s.seeds.push_back(key.to_string());
        }
        s.wake = true;
    }
    core.auto_wake.notify_all();
}

/// Sleeps `total` in slices (a stop is noticed).
fn rest(core: &Core, total: Duration) {
    let end = Instant::now() + total;
    while !core.is_stopping() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(SLICE));
    }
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
            kind: String::new(),
            peer_wt: None,
            peer_top: None,
            origin: None,
            wt: String::new(),
            hash: String::new(),
        }
    }

    /// A publish link of worktree `wt` in folder `ws`.
    fn publish(ws: &str, wt: &str) -> LinkRec {
        LinkRec {
            kind: KIND_PUBLISH.to_string(),
            peer_machine: String::new(),
            peer_name: String::new(),
            wt: wt.to_string(),
            ..rec(ws)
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
        let mut runtime = HashMap::new();
        let numbered = |i: usize| LinkRec {
            top: format!("/r{i}"),
            ..rec(&format!("{i:016x}"))
        };
        for i in 0..MAX_LINKS {
            let made = place_pair(&mut list, &mut runtime, numbered(i), false);
            assert_eq!(made.unwrap(), (i, true));
        }
        let more = place_pair(&mut list, &mut runtime, numbered(MAX_LINKS), false);
        assert_eq!(more.unwrap_err().code, "E_LIMIT");
        let mut again = numbered(3);
        again.peer_name = "MACBOOK".to_string();
        let made = place_pair(&mut list, &mut runtime, again, true);
        assert_eq!(made.unwrap(), (3, false));
        assert_eq!(list.len(), MAX_LINKS);
        assert_eq!(list[3].peer_name, "MACBOOK");
        assert_eq!(list[3].kind, KIND_PAIR);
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

    /// R3A2, R3A3: after a quiet fetch the branch fast-forwards to the peer's HEAD (without an
    /// upstream, and not past it to newer commits of origin); a HEAD that got here another way is
    /// caught up to on a later pass; while one is to come, or the fetch failed, the upload is
    /// looked at again.
    #[test]
    fn the_branch_catches_up_to_the_peers_head() {
        let Some((bare, src)) = syncgit::test_pushed("auto-ff-head") else {
            return;
        };
        let (core, base) = test_core("auto-ff-head-core");
        syncstore::test_set_key(&core);
        let dir = bare.with_file_name(format!("tp-svc-auto-ff-head-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (bare_s, dir_s) = (display(&bare), display(&dir));
        let parent = bare.parent().unwrap();
        syncgit::tgit(parent, &["clone", "-q", bare_s.as_str(), dir_s.as_str()]);
        syncgit::tgit(&dir, &["branch", "--unset-upstream"]);
        let push = |text: &str| {
            syncgit::twrite(&src, "a.txt", text.as_bytes());
            syncgit::tgit(&src, &["commit", "-q", "-am", text.trim()]);
            syncgit::tgit(&src, &["push", "-q", "origin", "main"]);
            syncgit::tgit(&src, &["rev-parse", "HEAD"])
        };
        let h1 = push("v1\n");
        let h2 = push("v2\n");
        let loc = syncgit::test_loc(&dir);
        let rec = LinkRec {
            ws: crate::workspace::open_hidden(&core, &dir).unwrap(),
            top: display(&dir),
            repo_key: syncgit::repo_key(&loc.common),
            ..rec(KEY)
        };
        let key = rec.key();
        let mut stream = StreamState {
            id: "0123456789abcdef".to_string(),
            machine: PEER.to_string(),
            branch: "main".to_string(),
            head: Some(h1.clone()),
            pushed: true,
            at: 1,
            ..StreamState::default()
        };
        let head = || syncgit::tgit(&dir, &["rev-parse", "HEAD"]);
        let o = open_link(&core, &rec).unwrap();
        assert!(!head_ahead(&o.repo, &stream), "not here yet");
        assert_eq!(quiet_fetch(&core, &rec, &o, &stream), Some(Ff::Moved));
        assert_eq!(head(), h1, "the peer's HEAD, not origin's newer commit");
        let up = syncgit::rev_parse(&dir, "@{u}").unwrap();
        assert_eq!(up, None, "origin/main is past the peer's HEAD");
        // The next upload is at h2, which is here already: a pass catches up, no fetch.
        stream.head = Some(h2.clone());
        stream.at = 2;
        let o = open_link(&core, &rec).unwrap();
        assert!(waits_for_commits(&core, &key, &o.repo, &stream, false));
        assert_eq!(catch_up(&core, &rec, &o, &stream), Ff::Moved);
        assert_eq!(head(), h2);
        let o = open_link(&core, &rec).unwrap();
        assert!(!waits_for_commits(&core, &key, &o.repo, &stream, false));
        assert_eq!(catch_up(&core, &rec, &o, &stream), Ff::Nothing);
        // origin/main is the peer's HEAD now: the branch tracks it.
        track_origin(&core, &o.repo, &stream);
        let up = syncgit::tgit(&dir, &["rev-parse", "--abbrev-ref", "main@{upstream}"]);
        assert_eq!(up, "origin/main");
        // A fetch that fails: the upload is looked at again.
        let gone = display(&base.join("no-such-remote"));
        syncgit::tgit(&dir, &["remote", "set-url", "origin", gone.as_str()]);
        stream.head = Some("c".repeat(40));
        stream.at = 3;
        assert_eq!(quiet_fetch(&core, &rec, &o, &stream), None);
        assert!(waits_for_commits(&core, &key, &o.repo, &stream, true));
        assert!(!waits_for_commits(&core, &key, &o.repo, &stream, false));
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    /// R4A1: a fast-forward to the peer's pushed HEAD that has to wait pauses the link: `held`
    /// with an unsaved editor of a file it changes (one of another file is not in its way),
    /// `conflict` with a file changed here in its way. Once that is gone, the next Get
    /// fast-forwards.
    #[test]
    fn a_fast_forward_that_waits_pauses_the_link() {
        let Some((bare, src)) = syncgit::test_pushed("auto-ff-wait") else {
            return;
        };
        let (core, base) = test_core("auto-ff-wait-core");
        syncstore::test_set_key(&core);
        let dir = bare.with_file_name(format!("tp-svc-auto-ff-wait-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (bare_s, dir_s) = (display(&bare), display(&dir));
        let parent = bare.parent().unwrap();
        syncgit::tgit(parent, &["clone", "-q", bare_s.as_str(), dir_s.as_str()]);
        let push = |text: &str| {
            syncgit::twrite(&src, "a.txt", text.as_bytes());
            syncgit::tgit(&src, &["commit", "-q", "-am", text.trim()]);
            syncgit::tgit(&src, &["push", "-q", "origin", "main"]);
            syncgit::tgit(&src, &["rev-parse", "HEAD"])
        };
        let loc = syncgit::test_loc(&dir);
        let rec = LinkRec {
            ws: crate::workspace::open_hidden(&core, &dir).unwrap(),
            top: display(&dir),
            repo_key: syncgit::repo_key(&loc.common),
            ..rec(KEY)
        };
        let first = open_link(&core, &rec).unwrap();
        let (tags, hash) = (first.repo.tags.clone(), first.repo.hash.clone());
        let a = first.repo.abs("a.txt");
        // The peer's newest upload: no files, its HEAD pushed.
        let put = |head: &str, at: u64| {
            let s = StreamState {
                id: "0123456789abcdef".to_string(),
                machine: PEER.to_string(),
                branch: "main".to_string(),
                head: Some(head.to_string()),
                pushed: true,
                at,
                tags: tags.clone(),
                hash: hash.clone(),
                ..StreamState::default()
            };
            syncstore::put_streams(&core, BTreeMap::from([(s.id.clone(), s)]));
        };
        let hold = |path: Option<PathBuf>| {
            let mut st = lock(&core.auto);
            st.holds.clear();
            if let Some(p) = path {
                let key = (1, "c1".to_string(), rec.ws.clone());
                st.holds.insert(key, BTreeSet::from([display(&p)]));
            }
        };
        let get = || {
            let o = open_link(&core, &rec).unwrap();
            get_step(&core, &rec, &o, true)
        };
        let head = || syncgit::tgit(&dir, &["rev-parse", "HEAD"]);
        let h0 = head();
        // The peer pushed a change of a.txt, which has unsaved changes here: fetched, and held.
        let h1 = push("v1\n");
        put(&h1, 1);
        hold(Some(a.clone()));
        let held = Pause::new(State::Held, None, vec![display(&a)]);
        assert_eq!(get(), Err(Stop::Pause(held)));
        assert_eq!(head(), h0);
        // An unsaved editor of another file is not in its way.
        hold(Some(first.repo.abs("b.txt")));
        assert_eq!(get(), Ok(GetDone::Clear));
        assert_eq!(head(), h1);
        // A file changed here is in its way: a conflict until it is put back.
        hold(None);
        let h2 = push("v2\n");
        put(&h2, 2);
        syncgit::twrite(&dir, "a.txt", b"mine\n");
        let in_way = Pause::new(State::Conflict, None, vec![display(&a)]);
        assert_eq!(get(), Err(Stop::Pause(in_way)));
        assert_eq!(head(), h1);
        syncgit::tgit(&dir, &["checkout", "--", "a.txt"]);
        assert_eq!(get(), Ok(GetDone::Clear));
        assert_eq!(head(), h2);
        for d in [&dir, &src, &bare, &base] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn link_records_read_2_3_files_and_keep_publish_links() {
        // A 2.3 links.json: a pair link, nothing new written back.
        let old = json!({"v": 1, "links": [{
            "ws": KEY, "top": "/r", "repoKey": KEY, "tags": ["t"], "branch": "main",
            "peerMachine": PEER, "peerName": "WINDOWS-PC", "since": 1, "lastUp": 5,
        }]});
        let file: LinksFile = serde_json::from_value(old).unwrap();
        let first = &file.links[0];
        assert!(!first.is_publish() && valid_rec(first));
        assert_eq!((first.kind.as_str(), first.last_up), ("", Some(5)));
        let v = serde_json::to_value(first).unwrap();
        assert!(v.get("peerWt").is_none() && v.get("origin").is_none() && v.get("wt").is_none());
        // Only a publish link has no peer.
        let open = publish(KEY, "wt1");
        assert!(valid_rec(&open));
        let lost = LinkRec {
            peer_machine: String::new(),
            ..rec(KEY)
        };
        assert!(!valid_rec(&lost));
        let odd = LinkRec {
            kind: "other".to_string(),
            ..rec(KEY)
        };
        assert!(!valid_rec(&odd));
        let with_peer = LinkRec {
            peer_machine: PEER.to_string(),
            ..open.clone()
        };
        assert!(!valid_rec(&with_peer));
        // Saved and loaded again: the publish link and the times stay.
        let (core, base) = test_core("syncauto-publish-load");
        let _ = std::fs::create_dir_all(syncstore::sync_dir(&core));
        let kept = LinkRec {
            last_up: Some(9),
            ..open
        };
        let pair = LinkRec {
            ws: "1111111111111111".to_string(),
            last_up: Some(5),
            ..rec(KEY)
        };
        save(&core, &[kept.clone(), pair.clone()]);
        assert_eq!(load_links(&core), vec![kept, pair]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn publish_links_never_get_and_held_links_do_not_upload() {
        let both = Due {
            up: true,
            get: true,
        };
        let up_only = Due {
            up: true,
            get: false,
        };
        let get_only = Due {
            up: false,
            get: true,
        };
        let open = publish(KEY, "wt1");
        assert_eq!(allowed(both, &open, false), up_only);
        assert_eq!(allowed(both, &rec(KEY), false), both);
        assert_eq!(allowed(both, &rec(KEY), true), get_only);
        // A hold on the checkout or a folder around it.
        let mut holds = BTreeMap::new();
        assert!(!upload_held(&holds, "/r"));
        holds.insert(norm_path("/work/r"), "continued".to_string());
        assert!(upload_held(&holds, "/work/r"));
        assert!(upload_held(&holds, "/work/r/sub"));
        assert!(!upload_held(&holds, "/work/r2"));
        assert!(!upload_held(&holds, "/work"));
        let (core, base) = test_core("syncauto-hold-upload");
        hold_upload(&core, Path::new("/work/x"), "continued", true);
        assert!(upload_held(&lock(&core.auto).up_holds, "/work/x"));
        hold_upload(&core, Path::new("/work/x/"), "continued", false);
        assert!(lock(&core.auto).up_holds.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_mirror_link_takes_over_the_publish_link() {
        let mut links = Vec::new();
        let mut runtime: HashMap<String, Runtime> = HashMap::new();
        let hidden = "1111111111111111";
        let open = LinkRec {
            since: 3,
            last_up: Some(7),
            ..publish(hidden, "wt1")
        };
        assert!(place_publish(&mut links, &mut runtime, open.clone()).unwrap());
        assert!(!place_publish(&mut links, &mut runtime, open.clone()).unwrap());
        runtime.entry(open.key()).or_default().sent = Some("fp".to_string());
        // The mirror links the same checkout from a window's folder.
        let window = "2222222222222222";
        let pair = LinkRec {
            since: 9,
            wt: "wt1".to_string(),
            ..rec(window)
        };
        let made = place_pair(&mut links, &mut runtime, pair, true).unwrap();
        assert_eq!((made, links.len()), ((0, true), 1));
        let l = &links[0];
        assert_eq!((l.ws.as_str(), l.since, l.last_up), (window, 3, Some(7)));
        assert!(!l.is_publish());
        let moved = runtime.get(&l.key()).and_then(|r| r.sent.clone());
        assert_eq!(moved.as_deref(), Some("fp"));
        assert!(!runtime.contains_key(&open.key()));
        // The checkout keeps one link: no publish link next to it, no second pair link.
        assert!(!place_publish(&mut links, &mut runtime, open).unwrap());
        let other_folder = LinkRec {
            wt: "wt1".to_string(),
            ..rec("3333333333333333")
        };
        let made = place_pair(&mut links, &mut runtime, other_folder.clone(), false).unwrap();
        assert_eq!((made, links.len()), ((0, false), 1));
        let stranger = LinkRec {
            peer_machine: "01OTHERMACHINE000000000000".to_string(),
            ..other_folder
        };
        let refused = place_pair(&mut links, &mut runtime, stranger, true);
        assert_eq!(refused.unwrap_err().code, "E_EXISTS");
        // A worktree copy's link as the catalogue has it.
        let peer = Peer {
            machine: PEER.to_string(),
            name: "WINDOWS-PC".to_string(),
            ws: None,
        };
        let extra = LinkExtra {
            peer_wt: Some("pw".to_string()),
            ..LinkExtra::default()
        };
        assert!(as_listed(&links[0], &peer, &LinkExtra::default()));
        assert!(!as_listed(&links[0], &peer, &extra));
    }

    #[test]
    fn the_link_takes_its_peer_worktree_stream() {
        let st = |id: &str, machine: &str, wt: &str, at: u64| StreamState {
            id: id.to_string(),
            machine: machine.to_string(),
            wt: wt.to_string(),
            at,
            ..StreamState::default()
        };
        let all = vec![
            st("main", PEER, "w-main", 5),
            st("feature", PEER, "w-feature", 9),
            st("other", "01OTHERMACHINE000000000000", "w-main", 20),
        ];
        let newest = |wt: Option<&str>| {
            let theirs = peer_streams(all.clone(), PEER, wt);
            theirs.into_iter().max_by_key(|s| s.at).map(|s| s.id)
        };
        assert_eq!(newest(None).as_deref(), Some("feature"));
        assert_eq!(newest(Some("w-main")).as_deref(), Some("main"));
        assert_eq!(newest(Some("w-gone")), None);
    }

    #[test]
    fn maps_are_kept_and_an_unchanged_tree_is_not_uploaded_again() {
        let o = |s: &str| Some(s.to_string());
        let mut rt = Runtime::default();
        rt.note_got("a.txt", o("o1"), now_ms());
        rt.mark_sent("fp1");
        rt.remember_mine("b.txt".to_string(), o("o2"));
        rt.bundled = o("h1");
        let listed = Listed {
            oid: o("o2"),
            size: Some(3),
            ..Listed::default()
        };
        rt.listed.insert("b.txt".to_string(), listed);
        assert!(rt.maps_dirty.is_some());
        let maps = rt.maps();
        let (core, base) = test_core("syncauto-maps");
        syncstore::save_link_maps(&core, vec![("wt1".to_string(), maps.clone())]);
        // After a restart.
        let mut again = Runtime::default();
        again.load_maps(syncstore::link_maps(&core, "wt1"));
        assert!(again.maps_loaded);
        assert_eq!(again.maps(), maps);
        let plan = again.plan_upload("fp1", Instant::now(), false);
        assert_eq!(plan, UpPlan::Nothing);
        assert_eq!(again.prev().get("a.txt").map(String::as_str), Some("o1"));
        assert!(again.is_mine("b.txt", Some("o2")));
        assert!(again.nothing_new(&oids(&[("a.txt", "o1")])));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn got_goes_along_as_prev_until_it_expires() {
        let o = |s: &str| Some(s.to_string());
        let mut rt = Runtime::default();
        // Get X, edit, upload, edit, upload again: the newest set still names X.
        rt.note_got("a.txt", o("X"), now_ms());
        assert_eq!(rt.echo.get("a.txt"), Some(&o("X")));
        let answer = json!({"listed": {"a.txt": {"oid": "E1", "size": 2}}, "secret": [".env"]});
        rt.uploaded_now("fp1", &oids(&[("a.txt", "E1")]), None, &answer);
        assert!(rt.echo.is_empty());
        assert_eq!(rt.prev().get("a.txt").map(String::as_str), Some("X"));
        let listed = rt.listed.get("a.txt").and_then(|l| l.oid.as_deref());
        assert_eq!(listed, Some("E1"));
        assert_eq!(rt.secret, vec![".env".to_string()]);
        rt.uploaded_now("fp2", &oids(&[("a.txt", "E2")]), None, &json!({}));
        assert_eq!(rt.prev().get("a.txt").map(String::as_str), Some("X"));
        assert!(rt.is_mine("a.txt", Some("E1")) && rt.is_mine("a.txt", Some("E2")));
        // Clean at HEAD after this computer's commits went: it goes.
        rt.note_got("b.txt", o("Y"), now_ms());
        rt.uploaded_now("fp3", &oids(&[("b.txt", "E3")]), Some("h1"), &json!({}));
        assert_eq!(rt.bundled.as_deref(), Some("h1"));
        assert!(!rt.got.contains_key("a.txt"));
        assert!(rt.got.contains_key("b.txt"));
        // After 30 days.
        let later = now_ms() + GOT_KEEP_MS + 1;
        rt.expire_got(later, None);
        assert!(rt.got.is_empty() && rt.got_at.is_empty());
        // A delete has no oid to send.
        rt.note_got("c.txt", None, now_ms());
        assert!(!rt.prev().contains_key("c.txt"));
    }

    #[test]
    fn uploads_wait_for_the_first_get_and_leave_conflicts_out() {
        let t0 = Instant::now();
        let mut rt = Runtime::default();
        assert!(!rt.waits_for_get(t0));
        rt.get_first = Some((t0, 4));
        assert!(rt.waits_for_get(t0 + Duration::from_secs(60)));
        // A Get after an older fetch does not count; one after a newer fetch does.
        rt.get_ran(4);
        assert!(rt.waits_for_get(t0 + Duration::from_secs(61)));
        rt.get_ran(5);
        assert!(!rt.waits_for_get(t0 + Duration::from_secs(62)));
        // At most 10 minutes.
        rt.get_first = Some((t0, 9));
        assert!(rt.waits_for_get(t0 + GET_FIRST_MAX - Duration::from_secs(1)));
        assert!(!rt.waits_for_get(t0 + GET_FIRST_MAX));
        assert!(rt.get_first.is_none());
        // The files of a Get conflict stay out of the upload.
        let top = std::env::temp_dir().join("tp-s1-conflicts");
        let paths = [
            display(&top.join("a.txt")),
            display(&top.join("src").join("b.txt")),
        ];
        let out = conflict_rels(&top, &paths);
        let want = HashSet::from(["a.txt".to_string(), "src/b.txt".to_string()]);
        assert_eq!(out, want);
        let cand = |rel: &str, orig: Option<&str>| Cand {
            rel: rel.to_string(),
            op: Op::Put,
            orig: orig.map(str::to_string),
            base: None,
            mode: "100644".to_string(),
        };
        let renamed = cand("d.txt", Some("src/b.txt"));
        let mut list = vec![cand("a.txt", None), cand("c.txt", None), renamed];
        let only = keep_out(&mut list, &out);
        assert_eq!(list.len(), 1);
        assert_eq!(only, Some(HashSet::from(["c.txt".to_string()])));
        let mut list = vec![cand("c.txt", None)];
        assert_eq!(keep_out(&mut list, &out), None);
        assert_eq!(keep_out(&mut list, &HashSet::new()), None);
    }

    #[test]
    fn follow_and_fast_forward_only_over_own_changes() {
        let o = |s: &str| Some(s.to_string());
        let mut echo = HashMap::new();
        echo.insert("got.txt".to_string(), o("g1"));
        echo.insert("gone.txt".to_string(), None);
        let mut mine = HashMap::new();
        mine.insert("up.txt".to_string(), vec![o("u0"), o("u1")]);
        let got = BTreeMap::from([("up.txt".to_string(), "u1".to_string())]);
        let may = |dirty: &[Oid], held: bool| may_follow(held, dirty, &echo, &mine, &got);
        assert!(may(&[], false), "a clean tree");
        let gone: Oid = ("gone.txt".to_string(), None);
        let own = [oids(&[("got.txt", "g1"), ("up.txt", "u1")]), vec![gone]].concat();
        assert!(may(&own, false));
        assert!(!may(&own, true), "an unsaved editor");
        let changed = oids(&[("got.txt", "g2")]);
        assert!(!may(&changed, false), "changed since the Get");
        let older = oids(&[("up.txt", "u0")]);
        assert!(!may(&older, false), "the peer did not build on it");
        let new = oids(&[("new.txt", "n1")]);
        assert!(!may(&new, false), "a change of this computer");
        // The fast-forward waits for files in its way.
        let ready = |conflicts: &[&str]| syncget::FfPrep {
            conflicts: conflicts.iter().map(|c| c.to_string()).collect(),
            ..syncget::FfPrep::default()
        };
        let to = || "t".repeat(40);
        assert!(!may_pull(&Ok(None)), "nothing to fast-forward");
        assert!(may_pull(&Ok(Some((to(), ready(&[]))))));
        assert!(!may_pull(&Ok(Some((to(), ready(&["a.txt"]))))));
        assert!(!may_pull(&Err(SvcError::new("E_GIT", "failed"))));
        let refused = "error: Your local changes to the following files would be overwritten";
        assert!(switch_failed("feature-x", refused).contains("overlap feature-x"));
        assert_eq!(switch_failed("x", "fatal"), "could not switch to x");
    }

    #[test]
    fn caught_up_states() {
        let newest = ("s1".to_string(), 5);
        let mut l = rec(KEY);
        assert!(link_caught_up(&l, None, false), "the peer has no stream");
        assert!(!link_caught_up(&l, Some(&newest), false));
        l.last_stream = Some(newest.clone());
        assert!(link_caught_up(&l, Some(&newest), false));
        assert!(!link_caught_up(&l, Some(&newest), true), "a fetch runs");
        assert!(!link_caught_up(&l, Some(&("s1".to_string(), 6)), false));
        assert!(link_caught_up(&publish(KEY, "wt1"), Some(&newest), true));
        // The views: a branch pause whose commits went to another branch, an unseeded link.
        let mut rt = Runtime::default();
        let detail = Some("main-from-mac".to_string());
        let mut p = Pause::new(State::Branch, detail, Vec::new());
        p.code = FROM_BRANCH;
        rt.set(&p);
        let v = view_of(&l, Some(&rt));
        assert_eq!(v.state, "frombranch");
        assert_eq!(v.kind, "pair");
        assert!(!v.seeded && v.pending);
        rt.set(&Pause::default());
        rt.mark_sent("fp");
        let v = view_of(&l, Some(&rt));
        assert_eq!(v.state, "idle");
        assert!(v.seeded && !v.pending);
        let v = view_of(&publish(KEY, "wt1"), None);
        assert_eq!((v.kind.as_str(), v.wt.as_str()), ("publish", "wt1"));
        // A folder without pair links: not known.
        let (core, base) = test_core("syncauto-caught-up");
        assert_eq!(caught_up(&core, KEY), None);
        lock(&core.auto).loaded = true;
        lock(&core.auto).links.push(rec(KEY));
        assert_eq!(caught_up(&core, KEY), Some(true));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn seeds_run_aside_and_edits_preempt_them() {
        // An unseeded link without activity waits for tp-seed; with activity it uploads here.
        assert_eq!(route(true, true, false, false), Route::Queue);
        assert_eq!(route(true, true, true, false), Route::Here);
        assert_eq!(route(true, false, false, false), Route::Here);
        // No tp-seed thread.
        assert_eq!(route(false, true, false, false), Route::Here);
        // Its seed runs: edits preempt it, else the link waits.
        assert_eq!(route(true, true, true, true), Route::Preempt);
        assert_eq!(route(true, false, false, true), Route::Wait);
        // An idle publish link spreads its first look over the idle tick.
        let late = stagger_in(&link_key(KEY, KEY), IDLE_TICK);
        assert!(late < IDLE_TICK);
        assert_eq!(stagger_in("k", Duration::ZERO), Duration::ZERO);
    }

    #[test]
    fn a_flush_takes_the_active_links_first() {
        let t0 = Instant::now();
        let mut links = Vec::new();
        let mut runtime: HashMap<String, Runtime> = HashMap::new();
        for i in 0..12u64 {
            let l = LinkRec {
                top: format!("/r{i}"),
                ..rec(&format!("{i:016x}"))
            };
            let rt = runtime.entry(l.key()).or_default();
            match i {
                // Idle.
                0 | 1 => rt.sent = Some("fp".to_string()),
                // A change seen and not sent.
                2 => rt.seen = Some(("fp2".to_string(), t0)),
                _ => rt.activity = Some(t0 + Duration::from_secs(i)),
            }
            links.push(l);
        }
        let none = BTreeMap::new();
        let picked = flush_scope(&links, &runtime, &none);
        assert_eq!(picked, vec![11, 10, 9, 8, 7, 6, 5, 4]);
        let holds = BTreeMap::from([(norm_path("/r11"), "continued".to_string())]);
        let picked = flush_scope(&links, &runtime, &holds);
        assert_eq!(picked.first(), Some(&10));
        assert!(!picked.contains(&11));
    }

    #[test]
    fn the_upload_lock_is_per_worktree() {
        let key = "5151515151515151";
        let a = std::env::temp_dir().join("tp-s1-lock-a");
        let b = std::env::temp_dir().join("tp-s1-lock-b");
        // Two worktrees of one repository upload at once; one worktree does not twice.
        let up_a = crate::sync::lock_repo(key, "upload", &a).unwrap();
        let up_b = crate::sync::lock_repo(key, "upload", &b).unwrap();
        let again = crate::sync::lock_repo(key, "upload", &a);
        assert_eq!(again.err().map(|e| e.code), Some("E_BUSY"));
        // A Get of a worktree waits for that worktree's upload …
        let started = Instant::now();
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(up_a);
            });
            let get = crate::sync::lock_repo(key, "get", &a);
            assert!(get.is_ok());
        });
        assert!(started.elapsed() >= Duration::from_millis(150));
        // … for a while only.
        let get = crate::sync::lock_repo(key, "get", &b);
        assert_eq!(get.err().map(|e| e.code), Some("E_BUSY"));
        drop(up_b);
        assert!(crate::sync::lock_repo(key, "get", &b).is_ok());
    }

    /// A fake relay behind a fake engine (link `link`): the requests are kept; every object is
    /// missing and then stored, the log takes every record.
    fn fake_relay(core: &Arc<Core>, link: u64) -> std::thread::JoinHandle<Vec<Value>> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        crate::syncnet::attach(core, link, tx);
        let core = Arc::clone(core);
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Some(line) = rx.blocking_recv() {
                let frame: Value = serde_json::from_str(&line).unwrap();
                let req = frame["req"].clone();
                let mut res = relay_answer(&req);
                res["op"] = json!("net.res");
                res["id"] = frame["id"].clone();
                crate::syncnet::on_response(&core, &res);
                seen.push(req);
            }
            seen
        })
    }

    fn relay_answer(req: &Value) -> Value {
        let ok = |json: Value| json!({"status": 200, "json": json});
        let method = req["method"].as_str().unwrap_or_default();
        let path = req["path"].as_str().unwrap_or_default();
        let ids = req["json"]["ids"].clone();
        let records = req["json"]["records"].as_array().map_or(0, Vec::len);
        match (method, path) {
            ("POST", "/sync/v1/obj/have") => ok(json!({"ok": true, "missing": ids})),
            ("PUT", _) => json!({"status": 201, "json": {"ok": true, "stored": true}}),
            ("POST", "/sync/v1/log") => {
                let seqs: Vec<usize> = (1..=records).collect();
                ok(json!({"ok": true, "seqs": seqs, "head": records}))
            }
            ("GET", "/sync/v1/usage") => ok(json!({"ok": true, "used": 0, "quota": 1u64 << 30})),
            _ => json!({"status": 404, "json": {"ok": false, "code": "E_NOREF"}}),
        }
    }

    #[test]
    fn a_publish_link_uploads_a_record_with_no_peer() {
        // Wiring (§7 "Integration"): a publish link (no other computer), its upload, the record
        // on a fake relay.
        let Some((bare, dir)) = syncgit::test_pushed("auto-publish-up") else {
            return;
        };
        let (core, base) = test_core("auto-publish-up-core");
        syncstore::test_set_key(&core);
        let found = crate::syncwt::discover(&core, &dir).unwrap();
        let mut ck = found.into_iter().find(|c| c.main).unwrap();
        let info = crate::workspace::open_folder(&core, &dir).unwrap();
        ck.ws = info["ws"].as_str().unwrap().to_string();
        ensure_publish(&core, &ck).unwrap();
        let rec = lock(&core.auto).links.first().cloned().unwrap();
        assert!(rec.is_publish() && rec.peer_machine.is_empty(), "{rec:?}");
        syncgit::twrite(&dir, "a.txt", b"changed here\n");
        crate::syncnet::test_online(&core, &format!("s_{}", "3f".repeat(12)));
        let engine = fake_relay(&core, 11);
        let due = Due {
            up: true,
            get: false,
        };
        let ran = run_steps(&core, &rec, due, true);
        let shown = {
            let st = lock(&core.auto);
            link_value(&rec, st.runtime.get(&rec.key()))
        };
        assert_eq!(ran, (false, true), "{shown}");
        crate::syncnet::detach(&core, 11);
        let seen = engine.join().unwrap();
        let is_log = |r: &&Value| r["path"] == "/sync/v1/log";
        let logs: Vec<&Value> = seen.iter().filter(is_log).collect();
        assert!(!logs.is_empty(), "{seen:?}");
        let tag = json!(ck.tags[0]);
        for log in &logs {
            for r in log["json"]["records"].as_array().unwrap() {
                assert!(r["tags"].as_array().unwrap().contains(&tag), "{r}");
            }
        }
        let views = link_views(&core);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].kind, "publish");
        assert!(views[0].last_up.is_some(), "uploaded once");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_worktree_link_leaves_the_repository_tags() {
        // A look of a worktree's link (its stream has the worktree tag only) keeps the
        // repository's own tags in `repos.json`: they do not flip, the catalogue stays.
        let Some((bare, dir)) = syncgit::test_pushed("auto-wt-tags") else {
            return;
        };
        let (core, base) = test_core("auto-wt-tags-core");
        syncstore::test_set_key(&core);
        let key = syncstore::key(&core).unwrap();
        let loc = syncgit::test_loc(&dir);
        let scanned = syncgit::scan(&loc.top, &loc.sub).unwrap();
        let machine = core.machine_id().unwrap();
        let main = syncgit::repo_from(&machine, &loc, &scanned.info, Some(&*key)).unwrap();
        assert!(!main.tags.is_empty());
        syncgit::remember(&core, &main, "");
        let wt_dir = dir.with_file_name(format!("tp-svc-auto-wtt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt_dir);
        let wt_s = display(&wt_dir);
        let add = ["worktree", "add", "-q", "-b", "w", wt_s.as_str()];
        syncgit::tgit(&dir, &add);
        let found = crate::syncwt::discover(&core, &wt_dir).unwrap();
        let linked = found.iter().find(|c| !c.main).unwrap();
        let ck = crate::syncwt::checkout(&core, &linked.wt).unwrap();
        assert_eq!(ck.tags.len(), 1, "{ck:?}");
        let ws = crate::workspace::open_hidden(&core, &wt_dir).unwrap();
        let rec = LinkRec {
            top: display(&wt_dir),
            repo_key: ck.repo_key.clone(),
            tags: ck.tags.clone(),
            origin: ck.origin.clone(),
            ..publish(&ws, &ck.wt)
        };
        assert!(open_link(&core, &rec).is_ok());
        let known = syncstore::known_repos(&core);
        assert_eq!(known.len(), 1, "{known:?}");
        assert!(!known[0].tags.contains(&ck.tags[0]), "{known:?}");
        assert_eq!(known[0].tags, main.tags);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&bare);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn follow_now_runs_the_repository_filters() {
        // `sync.auto {follow:true}` is a checkout: the repository's filters write the files (here
        // a required smudge filter that cannot run), so a failing one stops the switch.
        let Some(dir) = test_repo("auto-follow-lfs", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("auto-follow-lfs-core");
        syncgit::tgit(&dir, &["switch", "-q", "-c", "feature"]);
        syncgit::twrite(&dir, "big.bin", b"big\n");
        syncgit::tgit(&dir, &["add", "-A"]);
        syncgit::tgit(&dir, &["commit", "-q", "-m", "feature"]);
        syncgit::tgit(&dir, &["switch", "-q", "main"]);
        syncgit::twrite(&dir, ".git/info/attributes", b"big.bin filter=tpx\n");
        let smudge = ["config", "filter.tpx.smudge", "tp-no-such-filter"];
        syncgit::tgit(&dir, &smudge);
        syncgit::tgit(&dir, &["config", "filter.tpx.required", "true"]);
        let loc = syncgit::test_loc(&dir);
        let rec = LinkRec {
            top: display(&dir),
            repo_key: syncgit::repo_key(&loc.common),
            ..rec(KEY)
        };
        let paused = Runtime {
            state: State::Branch,
            detail: Some("feature".to_string()),
            ..Runtime::default()
        };
        lock(&core.auto).runtime.insert(rec.key(), paused);
        let e = follow_now(&core, &rec).unwrap_err();
        assert_eq!(e.code, "E_CONFLICT", "{}", e.message);
        let branch = |d: &Path| syncgit::tgit(d, &["rev-parse", "--abbrev-ref", "HEAD"]);
        assert_eq!(branch(&dir), "main");
        assert!(!dir.join("big.bin").exists());
        // Once the filter can run (here: none is set), the follow switches.
        syncgit::tgit(&dir, &["config", "--unset", "filter.tpx.smudge"]);
        syncgit::tgit(&dir, &["config", "--unset", "filter.tpx.required"]);
        follow_now(&core, &rec).unwrap();
        assert_eq!(branch(&dir), "feature");
        assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), b"big\n");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&base);
    }
}
