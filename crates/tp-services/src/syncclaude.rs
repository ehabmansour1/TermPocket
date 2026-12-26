//! Claude conversations (2.4, C9, C10): each conversation's transcript and lease in one sealed
//! vault ref, uploaded while it grows, fetched and installed on the computer that continues it.
//!
//! - The ref `"claude\n" + sid` lists the transcript as pieces: its complete 256 KiB chunks, the
//!   complete 32 KiB sub-chunks of the last partial chunk (sealed objects named
//!   `"tx:" + sha256`), and the rest inline (`tail`); the session folder's settled files; and the
//!   lease (`holder`, `live`, `beat`). Only the holder writes it, always compare-and-set.
//! - Thread `tp-claude` looks every 5 s (the first look 45 s after start).
//!   `<data>/sync/syncclaude.json` keeps the refs this computer created, and what it uploaded
//!   and installed.
//! - `"leasereq\n" + sid` asks the holder to hand a conversation over.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::error::SvcError;
use crate::ptyhost;
use crate::ptysess;
use crate::svccore::Core;
use crate::syncfmt::{self, clean_text, valid_machine};
use crate::synckey::SyncKey;
use crate::syncnet::{self, VaultListing, VaultRef};
use crate::syncpace::{self, Class};
use crate::syncpub;
use crate::syncshelf;
use crate::syncstore;
use crate::util::{
    atomic_write, display, hex, is_lower_hex, load_json, lock, mtime_ms, now_ms, sha256, str_of,
};

const MIB: u64 = 1024 * 1024;
/// A transcript chunk: a complete chunk is one object that never changes (C10).
const TX_CHUNK: u64 = 262_144;
/// A sub-chunk of the transcript's last partial chunk.
const TX_SUB: u64 = 32_768;
/// Over a budget, a hand-over's inline tail must leave this much room for the lines `/exit` adds.
const GIVE_ROOM: u64 = 4_096;
/// A bigger transcript is not carried.
const TX_MAX: u64 = 64 * MIB;
/// What this computer's conversations may pin on the relay.
const CLAUDE_BUDGET: u64 = 384 * MIB;
/// The session folder: bytes, files and depth.
const DIR_MAX: u64 = 16 * MIB;
const DIR_FILES: usize = 128;
const DIR_DEPTH: usize = 4;
/// Entries one walk of a session folder looks at.
const WALK_MAX: usize = 1024;
/// A session file is uploaded once it has not changed for a minute.
const STABLE_MS: u64 = 60_000;
/// Conversations carried at once (the newest).
const CONVS_MAX: usize = 32;
/// Conversation refs this computer creates at most (C9).
const CREATED_MAX: usize = 32;
/// New refs only while this computer counts fewer (256 − 48).
const REFS_STOP: usize = 208;
/// Above this the inline tail goes as one more sub-chunk.
const BODY_FIT: usize = 61_440;
/// Ids a ref lists itself; the rest go in pin sets of 64.
const OBJS_MAX: usize = 256;
const PIN_GROUP: usize = 64;
const PINS_MAX: usize = 15;
/// Pieces a ref body lists at most.
const CHUNKS_MAX: usize = 256;
const SUBS_MAX: usize = 8;
const FILE_CHUNKS_MAX: usize = 64;
const SKIPPED_MAX: usize = 64;
/// Ids per `have` request.
const HAVE_BATCH: usize = 256;
/// Object bytes one look sends (a flush sends them all).
const SEND_MAX: u64 = 4 * MIB;
/// Claude's longer project folder names carry a hash (C11.4).
const DIR_NAME_MAX: usize = 200;
/// Project folders one scan looks at.
const SCAN_MAX: usize = 2000;
const SCANS_MAX: usize = 256;
/// The end of a transcript read for its last `cwd` (C10.6).
const CWD_TAIL: u64 = 65_536;
const SESSIONS_MAX: usize = 256;
const SESSION_FILE_MAX: u64 = 65_536;
const RECS_MAX: usize = 512;
const TAKEN_MAX: usize = 16;
const FETCHED_MAX: usize = 64;
const BLOCK: usize = 65_536;
const NAME_MAX: usize = 64;
const TITLE_MAX: usize = 200;
const CWD_MAX: usize = 4096;
const TEXT_MAX: usize = 1024;
const FULL_PERCENT: u64 = 85;

const SLICE: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_secs(5);
const FIRST_LOOK: Duration = Duration::from_secs(45);
/// Upload when the file has been quiet 5 s, or 30 s late while it keeps growing; uploads of one
/// conversation are at least 30 s apart.
const QUIET: Duration = Duration::from_secs(5);
const LATE: Duration = Duration::from_secs(30);
const SPACING: Duration = Duration::from_secs(30);
/// While live, the holder puts at least this often.
const BEAT: Duration = Duration::from_secs(300);
/// The holder check before an upload uses a read at most this old (or its own write).
const READ_FRESH: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(60);
const RECHECK: Duration = Duration::from_secs(60);
const CWD_EVERY: Duration = Duration::from_secs(60);
const SCAN_TTL: Duration = Duration::from_secs(600);
const LISTING_TTL: Duration = Duration::from_secs(60);
const CARRIED_TTL: Duration = Duration::from_secs(60);
const PRUNE_EVERY: Duration = Duration::from_secs(600);
const USAGE_EVERY: Duration = Duration::from_secs(600);
const REQ_EVERY: Duration = Duration::from_secs(60);
const ASK_EVERY: Duration = Duration::from_secs(10);
const KEY_RETRY: Duration = Duration::from_secs(600);
/// No puts between a take and the install that follows it, nor after a hand-over.
const TAKE_HOLD: Duration = Duration::from_secs(300);
const GIVE_HOLD: Duration = Duration::from_secs(600);

const DAY_MS: u64 = 86_400_000;
const CACHE_TTL_MS: u64 = 60_000;
/// A conversation counts as running on its holder while its last put is this recent (C9).
const LIVE_FRESH_MS: u64 = 720_000;
/// The holder deletes a ref a day after no terminal carried its conversation.
const DROP_AFTER_MS: u64 = DAY_MS;
const FORGET_MS: u64 = 7 * DAY_MS;
const ASK_TTL_MS: u64 = 600_000;
/// A longer gap between two looks is a wake: every ref is read again before its next upload.
const WAKE_GAP_MS: u64 = 60_000;

const CACHE_FILE: &str = "syncclaude.json";
const CHANGED_EV: &str = "sync.handoff.changed";
const PROGRESS_EV: &str = "sync.handoff.progress";

const TOO_MANY: &str =
    "Too many conversations are kept on your server. Close old Claude terminals.";
const BUDGET: &str =
    "Your server is nearly full for conversations: some changes were not kept today.";
const BUSY: &str = "Claude already runs this conversation in another terminal here.";
const DIVERGED: &str = "This conversation changed on both computers.";
const DAMAGED: &str = "the conversation on your server could not be read";
const STALE: &str = "the conversation on your server changed meanwhile";
const MOVED_ON: &str = "the conversation went on after it was downloaded: download it again";
const NO_REF: &str = "this conversation is not on your server";
const GONE: &str = "a part of this conversation is no longer on your server";
const NO_REQUEST: &str = "no computer asked for this conversation";
const LEASED: &str = "another computer took this conversation meanwhile";
const CHANGED_FILE: &str = "the transcript changed while it was read";
const TOO_BIG_BODY: &str = "the conversation does not fit in one copy on your server";

// ---- the ref and the cache -------------------------------------------------------------------

/// A piece of a transcript or file: its object name (`"tx:" + sha256 hex`) and length.
type Piece = (String, u64);
type Put = Result<Result<u64, u64>, SvcError>;
/// Pin sets (64 ids each) and the ids the ref lists itself.
type Split = (Vec<Vec<String>>, Vec<String>);
/// A ref to delete: its conversation, tag and version.
type Victim = (String, String, u64);
/// A hand-over request and its version.
type Req = (u64, LeaseReq);
/// A settled session file: its size and mtime when it was read, and its record.
type Settled = (u64, u64, FileRec);
type ScanKey = (PathBuf, String);
type Scan = (Instant, Option<PathBuf>);

/// The sealed body of a conversation ref (C9).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Body {
    v: u32,
    kind: String,
    sid: String,
    /// Grows with every change of holder.
    n: u64,
    at: u64,
    holder: Holder,
    /// The terminal id on the holder.
    term: String,
    live: bool,
    beat: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    closed: Option<Closed>,
    cfg_name: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_cwd: Option<String>,
    project: String,
    tx: Tx,
    files: Vec<FileRec>,
    skipped: Vec<Skipped>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prev: Option<Prev>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Holder {
    machine: String,
    name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Closed {
    at: u64,
    why: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Prev {
    machine: String,
    at: u64,
}

/// The transcript up to a line end: chunks, sub-chunks, then the tail (text, or base64 in
/// `tail64` when the cut falls inside a character).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Tx {
    size: u64,
    sha256: String,
    lines: u64,
    mtime: u64,
    chunks: Vec<Piece>,
    subs: Vec<Piece>,
    tail: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    tail64: String,
}

/// A file of the session folder (`rel` with `/`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct FileRec {
    rel: String,
    size: u64,
    sha256: String,
    chunks: Vec<Piece>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Skipped {
    rel: String,
    why: String,
}

/// The sealed body of `"leasereq\n" + sid`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct LeaseReq {
    v: u32,
    kind: String,
    sid: String,
    from: Holder,
    at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    answered_at: Option<u64>,
}

/// `syncclaude.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct CacheFile {
    v: u32,
    /// The conversation refs this computer created (pruned when the relay no longer lists them).
    created: Vec<String>,
    convs: BTreeMap<String, Rec>,
}

/// What this computer knows of one conversation ref.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Rec {
    tag: String,
    ver: u64,
    holder: String,
    name: String,
    term: String,
    live: bool,
    /// The holder's clock.
    beat: u64,
    /// The relay's clock (the version's time).
    at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    closed: Option<Closed>,
    trusted: bool,
    cfg_name: String,
    cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_cwd: Option<String>,
    size: u64,
    /// The transcript bytes this computer last put or installed.
    #[serde(skip_serializing_if = "Option::is_none")]
    uploaded: Option<Mark>,
    #[serde(skip_serializing_if = "Option::is_none")]
    written: Option<Written>,
    /// When it was last read or written here (ms; 0: to read again).
    read: u64,
    /// Since when no terminal on any computer carries it (ms; 0: one does).
    free: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Mark {
    size: u64,
    sha: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Written {
    size: u64,
    sha: String,
    at: u64,
}

/// A conversation ref (C9): its version, holder (machineId, name), lease and transcript facts.
/// `beat` is the time of its version on this computer's clock.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Conv {
    pub ver: u64,
    pub holder: (String, String),
    pub term: String,
    pub live: bool,
    pub beat: u64,
    pub closed: Option<(u64, String)>,
    pub trusted: bool,
    pub cfg_name: String,
    pub cwd: String,
    pub last_cwd: Option<String>,
    pub size: u64,
}

/// A transcript downloaded to a temporary file, not installed yet.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Fetched {
    pub tmp: PathBuf,
    pub size: u64,
    pub sha: String,
    pub conv: Conv,
}

/// How a fetched transcript was installed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Installed {
    #[default]
    Written,
    Appended,
    ReplacedTail {
        saved: PathBuf,
        lines: u32,
    },
}

// ---- the state -------------------------------------------------------------------------------

/// A terminal of this computer with a Claude conversation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Term {
    id: String,
    title: String,
    sid: String,
    running: bool,
    cfg: Option<PathBuf>,
    cwd: String,
    created_at: u64,
}

/// The ref version this computer knows.
#[derive(Clone, Copy, Debug)]
struct Known {
    ver: u64,
    at: Instant,
    /// This computer wrote it.
    ours: bool,
}

/// The complete chunks of a transcript, hashed once.
#[derive(Clone, Default)]
struct Inc {
    done: u64,
    hasher: Sha256,
    lines: u64,
    chunks: Vec<Piece>,
}

/// One conversation as the worker follows it.
#[derive(Default)]
struct Track {
    sid: String,
    tag: String,
    term: String,
    title: String,
    cfg: PathBuf,
    cwd: String,
    path: Option<PathBuf>,
    running: bool,
    /// No terminal carries it any more: one last put, then it is dropped (`done`).
    gone: bool,
    done: bool,
    /// The file's size at the last look, when it last changed, and since when it has grown
    /// without an upload.
    size: u64,
    moved: Option<Instant>,
    since: Option<Instant>,
    /// The file's size at the last snapshot put (or found unchanged).
    snap_size: Option<u64>,
    put_at: Option<Instant>,
    up_at: Option<Instant>,
    sent_live: Option<bool>,
    sent_closed: Option<String>,
    known: Option<Known>,
    /// The body of `known`.
    body: Option<Body>,
    inc: Inc,
    files: BTreeMap<String, Settled>,
    last_cwd: Option<String>,
    cwd_at: Option<Instant>,
    checked: Option<Instant>,
    /// Another computer holds it: no uploads.
    elsewhere: bool,
    /// The first upload since start (class Bulk).
    first: bool,
    retry: Option<Instant>,
}

impl Track {
    /// A new track; what this computer put before (the cache) is not uploaded again.
    fn fresh(sid: &str, tag: String, rec: Option<&Rec>, me: &str) -> Track {
        let ours = rec.filter(|r| r.holder == me);
        let sent = ours.and_then(|r| r.uploaded.as_ref()).map(|m| m.size);
        Track {
            sid: sid.to_string(),
            tag,
            snap_size: sent,
            first: sent.is_none(),
            ..Track::default()
        }
    }

    fn adopt_term(&mut self, term: &Term, cfg: PathBuf, path: Option<PathBuf>) {
        if self.path != path {
            self.inc = Inc::default();
            self.files.clear();
            self.cwd_at = None;
        }
        self.term.clone_from(&term.id);
        self.title.clone_from(&term.title);
        self.cwd.clone_from(&term.cwd);
        self.cfg = cfg;
        self.path = path;
        self.running = term.running;
        self.gone = false;
        self.done = false;
    }
}

/// When a pass looks, and whether it is a flush and why: "quit", "exit", "shutdown", "sleep",
/// or "give" (a hand-over).
#[derive(Clone, Copy, Debug)]
struct Look {
    now: Instant,
    ms: u64,
    flush: Option<&'static str>,
}

impl Look {
    fn at_now(flush: Option<&'static str>) -> Look {
        Look {
            now: Instant::now(),
            ms: now_ms(),
            flush,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    Nothing,
    /// The transcript grew.
    Upload,
    /// The same transcript with a new lease (live, closed, beat).
    Reput,
}

/// A problem row (`kind`: "claude" or "budget").
#[derive(Clone, Debug, PartialEq, Eq)]
struct Problem {
    kind: &'static str,
    text: String,
    at: u64,
}

/// A hand-over request this computer made.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ask {
    tag: String,
    machine: String,
    at: u64,
    /// "give" or "keep", and when it was seen.
    answer: Option<(String, u64)>,
}

/// A hand-over request to this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    machine: String,
    name: String,
    at: u64,
}

/// A ref as read: `body` is None when it cannot be opened or is not a conversation.
struct Got {
    ver: u64,
    at: u64,
    dev: String,
    body: Option<Body>,
}

/// The next put: the body, sealed, and the objects the relay lacks.
struct Plan {
    body: Body,
    sealed: Vec<u8>,
    missing: Vec<Need>,
    /// An upload: the file's length when it was read (None: a re-put).
    seen: Option<u64>,
}

impl Plan {
    fn new_bytes(&self) -> u64 {
        self.missing.iter().map(|n| n.len).sum()
    }
}

/// An object a body lists, and where its bytes are.
struct Need {
    id: String,
    o: String,
    len: u64,
    /// The session file it is in (None: the transcript).
    file: Option<String>,
    offset: u64,
}

/// A file found in a session folder.
struct Found {
    path: PathBuf,
    size: u64,
    mtime: u64,
}

/// What an install needs to know of this computer.
struct Setup {
    sid: String,
    home: PathBuf,
    /// `$CLAUDE_CONFIG_DIR`, when it is set.
    env_cfg: Option<PathBuf>,
    /// A TermPocket terminal here runs Claude with this conversation.
    running: bool,
}

/// How an incoming transcript meets the local one (C10 install rules).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Write,
    Append,
    /// The local file already holds all of it.
    Keep,
    /// The power-off tail: the lines after this computer's last upload are saved as a copy.
    Replace(u32),
    Diverged,
}

#[derive(Default)]
struct State {
    started: bool,
    wake: bool,
    loaded: bool,
    file: CacheFile,
    me: String,
    tracks: BTreeMap<String, Track>,
    /// Conversations whose track starts over (taken, given back, installed).
    reset: BTreeSet<String>,
    /// Conversations whose ref changed on the relay (a push).
    stale: BTreeSet<String>,
    /// No puts for these until then (taken and not installed yet, or handed over).
    hold: BTreeMap<String, Instant>,
    state: &'static str,
    offline: bool,
    offline_n: u32,
    error: String,
    halt: Option<Instant>,
    key_try: Option<Instant>,
    last_ms: u64,
    net_ok: bool,
    /// This computer's clock minus the relay's (ms), from the versions of its puts.
    skew: i64,
    problems: BTreeMap<String, Problem>,
    /// The day (ms / DAY_MS) a budget left changes out.
    budget_day: Option<u64>,
    /// The vault is over 85% full.
    full: bool,
    usage_at: Option<Instant>,
    prune_at: Option<Instant>,
    req_at: Option<Instant>,
    ask_at: Option<Instant>,
    listing: Option<(Instant, VaultListing)>,
    carried: Option<(Instant, BTreeSet<String>)>,
    /// The body before this computer's take, and the version the take wrote (for a release).
    taken: BTreeMap<String, (u64, Body)>,
    fetched: BTreeMap<PathBuf, String>,
    asks: BTreeMap<String, Ask>,
    requests: BTreeMap<String, Request>,
    scans: BTreeMap<ScanKey, Scan>,
    sessions: usize,
    cwds: Vec<PathBuf>,
    /// Flushes, takes, releases, installs, requests and answers waiting for the gate.
    gate_waiting: usize,
}

#[derive(Default)]
struct Claude {
    st: Mutex<State>,
    wake: Condvar,
    /// One look, take, release, install, request or answer at a time.
    gate: Mutex<()>,
    /// Set while something waits for the gate: the worker's pass stops between its objects
    /// (C4.1) and goes on at its next look.
    cancel: Arc<AtomicBool>,
}

type Slot = (Weak<Core>, Arc<Claude>);

/// The conversations of every Core, found by the Core's address (as the shelf's).
static ALL: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn claude_of(core: &Arc<Core>) -> Arc<Claude> {
    let mut all = lock(&ALL);
    all.retain(|(w, _)| w.strong_count() > 0);
    let me = Arc::as_ptr(core);
    if let Some((_, cl)) = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me)) {
        return Arc::clone(cl);
    }
    let cl = Arc::new(Claude::default());
    all.push((Arc::downgrade(core), Arc::clone(&cl)));
    cl
}

/// The conversations of `core`, when something made them already.
fn found(core: &Core) -> Option<Arc<Claude>> {
    let all = lock(&ALL);
    let me: *const Core = core;
    let slot = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me));
    slot.map(|(_, cl)| Arc::clone(cl))
}

// ---- the provided calls ----------------------------------------------------------------------

/// Starts the conversation worker once.
pub(crate) fn start(core: &Arc<Core>) {
    let cl = claude_of(core);
    {
        let mut st = lock(&cl.st);
        if st.started {
            return;
        }
        st.started = true;
    }
    let weak = Arc::downgrade(core);
    let claude = Arc::clone(&cl);
    let spawned = std::thread::Builder::new()
        .name("tp-claude".to_string())
        .spawn(move || worker(&weak, &claude));
    if let Err(e) = spawned {
        lock(&cl.st).started = false;
        core.log(&format!("claude: could not start: {e}"));
    }
}

/// The conversations' state for `sync.handoff.get` (`claude`).
pub(crate) fn status(core: &Arc<Core>) -> Value {
    let cl = claude_of(core);
    let mut st = lock(&cl.st);
    load(core, &mut st);
    status_value(&st, now_ms())
}

/// Quit, exit, end of session, sleep: the transcript tails, waiting at most `budget` (C4.4).
/// "quit", "exit" or "shutdown" write `live:false` with `closed`; "sleep" only `closed` (the
/// processes survive it). A pass uploading now stops between its objects for it; it goes on in
/// the background after `budget`.
pub(crate) fn flush_as(core: &Arc<Core>, budget: Duration, why: &'static str) {
    if core.is_stopping() {
        return;
    }
    let why = match why {
        "exit" | "shutdown" | "sleep" => why,
        _ => "quit",
    };
    let (tx, rx) = mpsc::channel::<()>();
    let target = Arc::clone(core);
    let cl = claude_of(core);
    let spawned = std::thread::Builder::new()
        .name("tp-claude-flush".to_string())
        .spawn(move || {
            tick(&target, &cl, Some(why));
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(budget);
    }
}

/// The ref of conversation `sid` (`fresh`: read from the relay, not the cache).
pub(crate) fn conv_of(core: &Arc<Core>, sid: &str, fresh: bool) -> Result<Option<Conv>, SvcError> {
    check_sid(sid)?;
    if !fresh {
        let cl = claude_of(core);
        let mut st = lock(&cl.st);
        load(core, &mut st);
        if let Some(r) = st.file.convs.get(sid) {
            if r.read != 0 && now_ms().saturating_sub(r.read) <= CACHE_TTL_MS {
                return Ok((r.ver != 0).then(|| conv_of_rec(r, st.skew)));
            }
        }
    }
    with_live(core, false, |cx| read_conv(cx, sid, Look::at_now(None)))
}

/// Downloads conversation `sid` next to `target` (progress events).
pub(crate) fn fetch(core: &Arc<Core>, sid: &str, target: &Path) -> Result<Fetched, SvcError> {
    check_sid(sid)?;
    let look = Look::at_now(None);
    with_live(core, false, |cx| fetch_in(cx, sid, target, look))
}

/// Takes the lease of `sid` from `from` for terminal `term` (compare-and-set; `E_LEASE`).
pub(crate) fn take(core: &Arc<Core>, sid: &str, from: &Conv, term: &str) -> Result<Conv, SvcError> {
    check_sid(sid)?;
    let look = Look::at_now(None);
    with_live(core, true, |cx| take_in(cx, sid, from, term, look))
}

/// Writes the lease of `sid` back to `back_to`.
pub(crate) fn release(core: &Arc<Core>, sid: &str, back_to: &Conv) -> Result<(), SvcError> {
    check_sid(sid)?;
    let look = Look::at_now(None);
    with_live(core, true, |cx| release_in(cx, sid, back_to, look))
}

/// After a take that keeps this computer's own transcript (changed on both computers, "Keep this
/// computer's version"; no install follows): its uploads go on at once.
pub(crate) fn unhold(core: &Arc<Core>, sid: &str) {
    let cl = claude_of(core);
    lock(&cl.st).hold.remove(sid);
}

/// A fetched transcript that is not installed (the take or the install failed): its download
/// and session files next to `target` go.
pub(crate) fn discard(core: &Arc<Core>, f: &Fetched, target: &Path) {
    let cl = claude_of(core);
    lock(&cl.st).fetched.remove(&f.tmp);
    let _ = std::fs::remove_file(&f.tmp);
    let _ = std::fs::remove_dir_all(with_suffix(target, ".tp-files"));
}

/// Whether installing `f` as `target` would find the conversation changed on both computers
/// (rule d): the rule read under the gate, with nothing moved (a dry run before a take).
pub(crate) fn diverged(core: &Arc<Core>, f: &Fetched, target: &Path) -> Result<bool, SvcError> {
    let cl = claude_of(core);
    let _gate = gate_now(&cl);
    let sid = sid_for(&cl, f, target)?;
    let mark = {
        let mut st = lock(&cl.st);
        load(core, &mut st);
        let rec = st.file.convs.get(&sid);
        rec.and_then(|r| r.uploaded.clone())
    };
    let rule = rule_for(target, &f.tmp, mark.as_ref()).map_err(io_err("read", target))?;
    Ok(matches!(rule, Rule::Diverged))
}

/// Installs `f` as `target` (`E_TX_BUSY`, `E_TX_DIVERGED {saved}`).
pub(crate) fn install(core: &Arc<Core>, f: &Fetched, target: &Path) -> Result<Installed, SvcError> {
    let cl = claude_of(core);
    let _gate = gate_now(&cl);
    {
        let mut st = lock(&cl.st);
        load(core, &mut st);
    }
    let sid = sid_for(&cl, f, target)?;
    let terms = Live(core).terms();
    let running = terms.iter().any(|t| t.sid == sid && t.running);
    let env_cfg = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty());
    let setup = Setup {
        sid,
        home: ptyhost::home_dir(),
        env_cfg: env_cfg.map(PathBuf::from),
        running,
    };
    install_in(core, &cl, f, target, &setup)
}

/// Claude's project folder name for `path`.
pub(crate) fn project_dir_name(path: &str) -> Option<String> {
    // Claude replaces every UTF-16 unit that is not ASCII alphanumeric (a JS regex).
    let name: String = path.encode_utf16().map(dir_char).collect();
    let fits = !name.is_empty() && name.len() <= DIR_NAME_MAX;
    fits.then_some(name)
}

/// Whether a live Claude in one of the config dirs `cfgs` runs conversation `sid`.
pub(crate) fn sessions_busy(cfgs: &[PathBuf], sid: &str) -> bool {
    cfgs.iter().any(|cfg| dir_busy(&cfg.join("sessions"), sid))
}

/// Claude's last folders on this computer (C10.6).
pub(crate) fn last_cwds(core: &Core) -> Vec<PathBuf> {
    let Some(cl) = found(core) else {
        return Vec::new();
    };
    let st = lock(&cl.st);
    st.cwds.clone()
}

/// Asks computer `machine` to hand conversation `sid` over (`leasereq`).
pub(crate) fn ask(core: &Arc<Core>, machine: &str, sid: &str) -> Result<(), SvcError> {
    check_sid(sid)?;
    if !valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let look = Look::at_now(None);
    with_live(core, true, |cx| ask_in(cx, machine, sid, look))
}

/// Answers a hand-over request for `sid` (`give`: hand it over).
pub(crate) fn answer(core: &Arc<Core>, sid: &str, give: bool) -> Result<(), SvcError> {
    check_sid(sid)?;
    let look = Look::at_now(None);
    with_live(core, true, |cx| answer_in(cx, sid, give, look))
}

/// Before a hand-over types `/exit` (R3C1): whether every line of conversation `sid` would go up
/// now, so that `give` hands all of it over. Over a budget the growth must fit the inline tail,
/// with room left for the lines `/exit` adds. Writes nothing; true when it cannot tell (the
/// answer looks again after `/exit`).
pub(crate) fn can_give(core: &Arc<Core>, sid: &str) -> bool {
    if check_sid(sid).is_err() {
        return true;
    }
    let look = Look::at_now(Some("give"));
    with_live(core, true, |cx| Ok(can_give_in(cx, sid, look))).unwrap_or(true)
}

/// Whether conversation `c` counts as running on its holder (C9): live, not closed, and its
/// last put less than 12 minutes before `now` (this computer's clock, as `c.beat`).
pub(crate) fn running_elsewhere(c: &Conv, now: u64) -> bool {
    c.live && c.closed.is_none() && now.saturating_sub(c.beat) < LIVE_FRESH_MS
}

/// `{"op":"sync.vault","tag","ver","dev"}` from the engine (the relay's push) or `{gen}`: a
/// conversation ref that changed is read again before its next put and the clients hear of
/// it; a hand-over request or answer is looked at soon.
pub(crate) fn on_vault(core: &Arc<Core>, msg: &Value) {
    let cl = claude_of(core);
    let changed = {
        let mut st = lock(&cl.st);
        let st = &mut *st;
        st.listing = None;
        if msg.get("gen").is_some() {
            return;
        }
        let tag = str_of(msg, "tag");
        let ver = msg.get("ver").and_then(Value::as_u64).unwrap_or(0);
        let hit = st.file.convs.iter_mut().find(|(_, r)| r.tag == tag);
        let changed = match hit {
            Some((sid, r)) if r.ver != ver => {
                r.read = 0;
                st.stale.insert(sid.clone());
                true
            }
            Some(_) => false,
            None => {
                st.req_at = None;
                st.ask_at = None;
                false
            }
        };
        st.wake = true;
        changed
    };
    cl.wake.notify_all();
    if changed {
        core.emit_all(CHANGED_EV, json!({}));
    }
}

fn check_sid(sid: &str) -> Result<(), SvcError> {
    if valid_sid(sid) {
        return Ok(());
    }
    Err(SvcError::bad_param("sid"))
}

/// Runs `f` with the relay, the key and this computer (`gated`: one at a time with the looks).
fn with_live<T>(
    core: &Arc<Core>,
    gated: bool,
    f: impl FnOnce(&Ctx) -> Result<T, SvcError>,
) -> Result<T, SvcError> {
    let cl = claude_of(core);
    let _gate = gated.then(|| gate_now(&cl));
    {
        let mut st = lock(&cl.st);
        load(core, &mut st);
    }
    let key = syncstore::key(core)?;
    let me = core.machine_id()?;
    lock(&cl.st).me.clone_from(&me);
    let name = host_name(core, &me);
    let net = syncnet::net_state(core);
    let vault = Relay { core, key };
    let env = Live(core);
    let cx = Ctx {
        core,
        cl: &cl,
        vault: &vault,
        env: &env,
        me: &me,
        name: &name,
        dev: &net.dev,
        sent: Cell::new(0),
    };
    f(&cx)
}

/// Locks the gate for a flush, take, release, install, request or answer: a pass uploading now
/// stops between its objects (C4.1) and goes on at its next look.
fn gate_now(cl: &Claude) -> MutexGuard<'_, ()> {
    {
        let mut st = lock(&cl.st);
        st.gate_waiting += 1;
        cl.cancel.store(true, Ordering::SeqCst);
    }
    let gate = lock(&cl.gate);
    let mut st = lock(&cl.st);
    st.gate_waiting = st.gate_waiting.saturating_sub(1);
    if st.gate_waiting == 0 {
        cl.cancel.store(false, Ordering::SeqCst);
    }
    drop(st);
    gate
}

/// This computer's name for the other computers.
fn host_name(core: &Core, me: &str) -> String {
    let host = core.engine_host();
    let host = clean_text(host.trim(), NAME_MAX);
    if host.is_empty() {
        return me.to_string();
    }
    host
}

// ---- the worker ------------------------------------------------------------------------------

fn worker(weak: &Weak<Core>, cl: &Claude) {
    let begun = Instant::now();
    let mut last: Option<Instant> = None;
    loop {
        let woke = wait_slice(cl);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        let due = last.is_none_or(|t| t.elapsed() >= TICK);
        if woke || (due && begun.elapsed() >= FIRST_LOOK) {
            last = Some(Instant::now());
            tick(&core, cl, None);
        }
    }
}

/// Sleeps up to a second, or until woken; true when woken.
fn wait_slice(cl: &Claude) -> bool {
    let mut st = lock(&cl.st);
    if !st.wake {
        let waited = cl.wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    std::mem::take(&mut st.wake)
}

/// One look: the gates (C10 "which"), then a pass over the conversations. A flush gets the gate
/// as soon as the worker's pass stops between its objects.
fn tick(core: &Arc<Core>, cl: &Claude, flush: Option<&'static str>) {
    let _gate = match flush {
        Some(_) => gate_now(cl),
        None => lock(&cl.gate),
    };
    let look = Look::at_now(flush);
    let halted = {
        let mut st = lock(&cl.st);
        load(core, &mut st);
        st.halt.is_some_and(|t| look.now < t)
    };
    if halted && flush.is_none() {
        return;
    }
    let flags = syncpub::flags(core);
    if !(flags.on && flags.claude) {
        set_state(core, cl, "off");
        return;
    }
    if flags.consent_at.is_none() {
        set_state(core, cl, "consent");
        return;
    }
    let net = syncnet::net_state(core);
    note_net(cl, &net.state, look.ms);
    if net.state == "old" {
        set_state(core, cl, "old");
        return;
    }
    if net.state != "ok" {
        lock(&cl.st).offline = true;
        return;
    }
    let Some(key) = key_for(core, cl, look.now) else {
        set_state(core, cl, "nokey");
        return;
    };
    let me = match core.machine_id() {
        Ok(m) => m,
        Err(e) => {
            lock(&cl.st).error = e.message;
            return;
        }
    };
    lock(&cl.st).me.clone_from(&me);
    let name = host_name(core, &me);
    let vault = Relay { core, key };
    let env = Live(core);
    let cx = Ctx {
        core,
        cl,
        vault: &vault,
        env: &env,
        me: &me,
        name: &name,
        dev: &net.dev,
        sent: Cell::new(0),
    };
    usage_check(&cx, look.now);
    let result = match flush {
        // The worker's pass gives way to a flush, a take or an install (C4.1).
        None => syncpace::with_cancel(Arc::clone(&cl.cancel), || run_pass(&cx, look)),
        Some(_) => run_pass(&cx, look),
    };
    settle(core, cl, result);
}

/// The loaded key; without one the keychain is asked at most every 10 minutes.
fn key_for(core: &Core, cl: &Claude, now: Instant) -> Option<Arc<SyncKey>> {
    if let Some(key) = syncstore::loaded_key(core) {
        return Some(key);
    }
    {
        let mut st = lock(&cl.st);
        if within(st.key_try, now, KEY_RETRY) {
            return None;
        }
        st.key_try = Some(now);
    }
    syncstore::key(core).ok()
}

/// A wake (a gap between the looks) or a reconnect: every ref is read again before its next
/// upload (C9 fresh reads).
fn note_net(cl: &Claude, state: &str, ms: u64) {
    let mut st = lock(&cl.st);
    let ok = state == "ok";
    let gap = st.last_ms != 0 && ms.saturating_sub(st.last_ms) > WAKE_GAP_MS;
    if gap || (ok && !st.net_ok) {
        for t in st.tracks.values_mut() {
            t.known = None;
        }
        st.listing = None;
        st.carried = None;
    }
    st.last_ms = ms;
    st.net_ok = ok;
}

/// The vault's use, every 10 minutes: over 85% nothing new is uploaded (C10 caps).
fn usage_check(cx: &Ctx, now: Instant) {
    {
        let mut st = lock(&cx.cl.st);
        if within(st.usage_at, now, USAGE_EVERY) {
            return;
        }
        st.usage_at = Some(now);
    }
    let Ok(usage) = cx.vault.usage() else {
        return;
    };
    lock(&cx.cl.st).full = vault_full(&usage);
}

/// `GET /usage` → `vault:{used, quota}` over 85%.
fn vault_full(usage: &Value) -> bool {
    let get = |p: &str| usage.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let (used, quota) = (get("/vault/used"), get("/vault/quota"));
    quota > 0 && used.saturating_mul(100) > quota.saturating_mul(FULL_PERCENT)
}

/// After a look: an error with the relay leaves it alone a while.
fn settle(core: &Core, cl: &Claude, result: Result<(), SvcError>) {
    let mut st = lock(&cl.st);
    let Err(e) = result else {
        st.offline = false;
        st.offline_n = 0;
        st.halt = None;
        st.error.clear();
        to_state(core, &mut st, "on");
        return;
    };
    let (state, wait) = halt_for(e.code, st.offline_n);
    if let Some(wait) = wait {
        st.halt = Some(Instant::now() + wait);
    }
    st.error = clean_text(&e.message, TEXT_MAX);
    if state == "offline" {
        st.offline = true;
        st.offline_n += 1;
        return;
    }
    to_state(core, &mut st, state);
}

/// The state after an error, and how long the relay is left alone (None: not the relay's).
fn halt_for(code: &str, offline: u32) -> (&'static str, Option<Duration>) {
    let mins = |m: u64| Some(Duration::from_secs(m * 60));
    match code {
        "E_RELAY_OLD" => ("old", mins(30)),
        "E_SYNC_OFFLINE" if offline == 0 => ("offline", mins(1)),
        "E_SYNC_OFFLINE" | "E_SYNC_NOSERVER" => ("offline", mins(5)),
        "E_SYNC_FULL" => ("full", mins(10)),
        "E_SYNC_NOKEY" => ("nokey", mins(10)),
        _ => ("on", None),
    }
}

/// The relay as a whole cannot be used now (the pass stops).
fn relay_wide(e: &SvcError) -> bool {
    halt_for(e.code, 0).1.is_some()
}

fn set_state(core: &Core, cl: &Claude, state: &'static str) {
    to_state(core, &mut lock(&cl.st), state);
}

fn to_state(core: &Core, st: &mut State, state: &'static str) {
    if st.state != state {
        st.state = state;
        core.log(&format!("claude: {state}"));
    }
}

// ---- a pass ----------------------------------------------------------------------------------

/// What a pass works with.
struct Ctx<'a> {
    core: &'a Core,
    cl: &'a Claude,
    vault: &'a dyn Vault,
    env: &'a dyn Env,
    me: &'a str,
    name: &'a str,
    /// This computer's relay device id ("" until known).
    dev: &'a str,
    /// The object bytes this pass sent (a look sends at most 4 MiB in all).
    sent: Cell<u64>,
}

/// One pass: the conversations of this computer's terminals, then (not in a flush) the
/// deletions, the requests and the answers. Err: the relay cannot be used now. Preempted (a
/// flush, a take or an install waits for the gate), it stops between two conversations.
fn run_pass(cx: &Ctx, look: Look) -> Result<(), SvcError> {
    cx.sent.set(0);
    let mut tracks = take_tracks(cx, look);
    // The later uploads (tails, live:false, closed) before the first uploads, each group newest
    // first: a large first upload does not hold back the other conversations.
    tracks.sort_by_key(|t| t.first);
    let mut result = Ok(());
    for t in &mut tracks {
        if syncpace::cancelled() {
            break;
        }
        if t.retry.is_some_and(|r| look.now < r) && look.flush.is_none() {
            continue;
        }
        t.retry = None;
        match sync_one(cx, t, look) {
            Ok(()) => t.done = t.gone,
            Err(e) if relay_wide(&e) => {
                result = Err(e);
                break;
            }
            Err(e) => {
                t.retry = Some(look.now + RETRY);
                let line = format!("claude: a conversation was not kept: {}", e.message);
                cx.core.log(&line);
            }
        }
    }
    put_back(cx, tracks);
    result?;
    if look.flush.is_none() && !syncpace::cancelled() {
        housekeeping(cx, look)?;
    }
    Ok(())
}

/// This computer's conversations now: one terminal per conversation (the running one, else the
/// newest), the 32 with the newest transcripts. Their tracks leave the state for the pass; a
/// track no terminal carries any more is `gone` (its last put says so).
fn take_tracks(cx: &Ctx, look: Look) -> Vec<Track> {
    let home = cx.env.home();
    let mut best: BTreeMap<String, Term> = BTreeMap::new();
    for t in cx.env.terms() {
        let better = best.get(&t.sid).is_none_or(|o| better_term(&t, o));
        if better {
            best.insert(t.sid.clone(), t);
        }
    }
    let mut listed = Vec::new();
    for (sid, term) in best {
        let cfg = term.cfg.clone().unwrap_or_else(|| home.join(".claude"));
        let path = find_tx(cx.cl, &cfg, &term.cwd, &sid, look.now);
        let meta = path.as_deref().and_then(|p| std::fs::metadata(p).ok());
        let mtime = meta.map_or(0, |m| mtime_ms(&m));
        listed.push((term, cfg, path, mtime));
    }
    listed.sort_by_key(|f| Reverse(f.3));
    listed.truncate(CONVS_MAX);
    let mut st = lock(&cx.cl.st);
    let st = &mut *st;
    let mut out = Vec::new();
    for (term, cfg, path, _) in listed {
        let sid = term.sid.clone();
        let reset = st.reset.remove(&sid);
        let old = st.tracks.remove(&sid).filter(|_| !reset);
        let mut t = old.unwrap_or_else(|| fresh_track(cx, st, &sid));
        if st.stale.remove(&sid) {
            t.known = None;
        }
        t.adopt_term(&term, cfg, path);
        out.push(t);
    }
    for (sid, mut t) in std::mem::take(&mut st.tracks) {
        if st.reset.remove(&sid) {
            continue;
        }
        t.gone = true;
        t.running = false;
        out.push(t);
    }
    st.reset.clear();
    out
}

fn fresh_track(cx: &Ctx, st: &State, sid: &str) -> Track {
    let tag = cx.vault.tag(&conv_label(sid));
    let rec = st.file.convs.get(sid);
    Track::fresh(sid, tag, rec, cx.me)
}

/// The terminal that stands for a conversation: the running one, else the newest.
fn better_term(a: &Term, b: &Term) -> bool {
    if a.running != b.running {
        return a.running;
    }
    a.created_at > b.created_at
}

/// The tracks back into the state after a pass (`done` ones are dropped).
fn put_back(cx: &Ctx, tracks: Vec<Track>) {
    let mut st_guard = lock(&cx.cl.st);
    let st = &mut *st_guard;
    let mut cwds = Vec::new();
    for t in tracks {
        if t.done {
            st.problems.remove(&big_key(&t.sid));
            continue;
        }
        if !t.gone {
            let cwd = t.last_cwd.as_deref().unwrap_or(&t.cwd);
            if !cwd.is_empty() {
                cwds.push(PathBuf::from(cwd));
            }
        }
        st.tracks.insert(t.sid.clone(), t);
    }
    cwds.sort();
    cwds.dedup();
    st.sessions = st.tracks.values().filter(|t| !t.gone).count();
    let is_new = |c: &&PathBuf| !st.cwds.contains(c);
    let fresh: Vec<PathBuf> = cwds.iter().filter(is_new).cloned().collect();
    st.cwds = cwds;
    drop(st_guard);
    for cwd in &fresh {
        cx.env.new_cwd(cwd);
    }
}

/// After a pass: the deletions (every 10 minutes), the requests and the answers.
fn housekeeping(cx: &Ctx, look: Look) -> Result<(), SvcError> {
    let prune_due = {
        let mut st = lock(&cx.cl.st);
        let due = !within(st.prune_at, look.now, PRUNE_EVERY);
        if due {
            st.prune_at = Some(look.now);
        }
        due
    };
    if prune_due {
        prune(cx, look)?;
    }
    poll_requests(cx, look)?;
    poll_asks(cx, look)
}

/// The transcript of conversation `sid`: `<cfg>/projects/<project_dir_name(cwd)>/<sid>.jsonl`,
/// else the first `<cfg>/projects/*/<sid>.jsonl` (a scan, kept 10 minutes).
fn find_tx(cl: &Claude, cfg: &Path, cwd: &str, sid: &str, now: Instant) -> Option<PathBuf> {
    let projects = cfg.join("projects");
    let name = format!("{sid}.jsonl");
    if let Some(dir) = project_dir_name(cwd) {
        let path = projects.join(dir).join(&name);
        if path.is_file() {
            return Some(path);
        }
    }
    let key = (cfg.to_path_buf(), sid.to_string());
    {
        let st = lock(&cl.st);
        if let Some((at, path)) = st.scans.get(&key) {
            let usable = path.as_ref().is_none_or(|p| p.is_file());
            if usable && now.duration_since(*at) < SCAN_TTL {
                return path.clone();
            }
        }
    }
    let path = scan_projects(&projects, &name);
    let mut st = lock(&cl.st);
    if st.scans.len() >= SCANS_MAX {
        st.scans.clear();
    }
    st.scans.insert(key, (now, path.clone()));
    path
}

/// `<projects>/*/<name>` (≤ 2000 folders): where Claude moved a conversation (a worktree).
fn scan_projects(projects: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(projects).ok()?;
    for e in entries.flatten().take(SCAN_MAX) {
        let path = e.path().join(name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

// ---- one conversation ------------------------------------------------------------------------

/// One conversation: its upload or re-put when one is due (C9, C10).
fn sync_one(cx: &Ctx, t: &mut Track, look: Look) -> Result<(), SvcError> {
    if t.elsewhere {
        return recheck(cx, t, look);
    }
    if held(cx, &t.sid, look.now) {
        return Ok(());
    }
    let Some(path) = t.path.clone() else {
        return Ok(());
    };
    let Ok(meta) = std::fs::metadata(&path) else {
        t.path = None;
        return Ok(());
    };
    observe(t, meta.len(), look.now);
    if meta.len() > TX_MAX {
        too_big(cx, t, meta.len(), look.ms);
        return Ok(());
    }
    if !within(t.cwd_at, look.now, CWD_EVERY) {
        t.last_cwd = read_last_cwd(&path);
        t.cwd_at = Some(look.now);
    }
    let due = due_now(t, look);
    if due == Due::Nothing {
        return Ok(());
    }
    if due == Due::Upload {
        t.up_at = Some(look.now);
    }
    let (ver, base) = current(cx, t, look)?;
    if !held_here(cx, base.as_ref()) {
        went_elsewhere(cx, t, look);
        return Ok(());
    }
    if look.flush.is_some() && t.first {
        // A flush has no time for a first upload: the lease only (live, closed), and the upload
        // goes on after (the snapshot size stays).
        return match lease_plan(cx, t, base.as_ref(), look)? {
            Some(plan) => write(cx, t, ver, plan, look),
            None => Ok(()),
        };
    }
    if ver == 0 && !may_create(cx, look)? {
        problem(cx, "many", "claude", TOO_MANY, look.ms);
        t.retry = Some(look.now + RETRY);
        return Ok(());
    }
    let Some(plan) = plan_put(cx, t, &path, due, look, base.as_ref())? else {
        return Ok(());
    };
    if !send(cx, t, &path, &plan, look)? {
        t.up_at = None;
        return Ok(());
    }
    write(cx, t, ver, plan, look)
}

/// Taken and not installed yet, or handed over: no puts for now.
fn held(cx: &Ctx, sid: &str, now: Instant) -> bool {
    let st = lock(&cx.cl.st);
    st.hold.get(sid).is_some_and(|until| now < *until)
}

/// The file's size now: when it last changed, and since when it differs from the last snapshot.
fn observe(t: &mut Track, len: u64, now: Instant) {
    if t.size != len || t.moved.is_none() {
        t.size = len;
        t.moved = Some(now);
    }
    if t.snap_size == Some(len) {
        t.since = None;
    } else if t.since.is_none() {
        t.since = Some(now);
    }
}

fn due_now(t: &Track, look: Look) -> Due {
    let urgent = look.flush.is_some() || t.gone;
    let grown = t.snap_size != Some(t.size);
    let spaced = !within(t.up_at, look.now, SPACING);
    let quiet = !within(t.moved, look.now, QUIET);
    let late = past(t.since, look.now, LATE);
    if grown && (urgent || (spaced && (quiet || late))) {
        return Due::Upload;
    }
    let live = live_of(t, look.flush);
    let closed = closed_for(look.flush);
    let changed = t.sent_live != Some(live) || t.sent_closed.as_deref() != closed;
    if changed || beat_due(t, look) {
        return Due::Reput;
    }
    Due::Nothing
}

/// `live` for the next put: Claude runs this conversation here, and no quit, exit, shutdown or
/// hand-over ends it.
fn live_of(t: &Track, flush: Option<&str>) -> bool {
    let ends = matches!(flush, Some("quit" | "exit" | "shutdown" | "give"));
    t.running && !(t.gone || ends)
}

/// `closed.why` for the next put (a hand-over is not a close).
fn closed_for(flush: Option<&'static str>) -> Option<&'static str> {
    flush.filter(|why| *why != "give")
}

fn beat_due(t: &Track, look: Look) -> bool {
    let quiet = t.put_at.is_none_or(|p| look.now.duration_since(p) >= BEAT);
    live_of(t, look.flush) && quiet
}

/// The ref's version and body as this computer knows them: the version it wrote, a read at
/// most 5 s old, else a read now (C9 fresh reads).
fn current(cx: &Ctx, t: &mut Track, look: Look) -> Result<(u64, Option<Body>), SvcError> {
    if let Some(k) = t.known {
        if k.ours || look.now.duration_since(k.at) <= READ_FRESH {
            return Ok((k.ver, t.body.clone()));
        }
    }
    let got = read_ref(cx.vault, &t.tag, &t.sid)?;
    let ver = got.as_ref().map_or(0, |g| g.ver);
    t.known = Some(Known {
        ver,
        at: look.now,
        ours: false,
    });
    t.body = got.as_ref().and_then(|g| g.body.clone());
    note_got(cx, &t.sid, &t.tag, got.as_ref(), None, look.ms);
    if let Some(b) = t.body.as_ref().filter(|b| b.holder.machine == cx.me) {
        t.sent_live = Some(b.live);
        t.sent_closed = b.closed.as_ref().map(|c| c.why.clone());
    }
    Ok((ver, t.body.clone()))
}

/// No ref yet, or one this computer holds (an unreadable body counts as no holder).
fn held_here(cx: &Ctx, base: Option<&Body>) -> bool {
    base.is_none_or(|b| b.holder.machine == cx.me)
}

/// Another computer holds the conversation now: its uploads stop (C9).
fn went_elsewhere(cx: &Ctx, t: &mut Track, look: Look) {
    t.elsewhere = true;
    t.checked = Some(look.now);
    t.known = None;
    let line = "claude: a conversation continues on another computer; its uploads stop";
    cx.core.log(line);
    cx.env.emit(CHANGED_EV, json!({}));
}

/// A conversation held elsewhere is read again every minute: back here (or gone), it is
/// uploaded again.
fn recheck(cx: &Ctx, t: &mut Track, look: Look) -> Result<(), SvcError> {
    if within(t.checked, look.now, RECHECK) {
        return Ok(());
    }
    t.checked = Some(look.now);
    let got = read_ref(cx.vault, &t.tag, &t.sid)?;
    note_got(cx, &t.sid, &t.tag, got.as_ref(), None, look.ms);
    let body = got.as_ref().and_then(|g| g.body.as_ref());
    if held_here(cx, body) {
        t.elsewhere = false;
        t.known = None;
        t.sent_live = None;
        t.sent_closed = None;
    }
    Ok(())
}

fn too_big(cx: &Ctx, t: &Track, size: u64, ms: u64) {
    let mb = size.div_ceil(MIB);
    let title = &t.title;
    let text = format!("{title}: this conversation is too large to keep ({mb} MB).");
    problem(cx, &big_key(&t.sid), "claude", &text, ms);
}

fn big_key(sid: &str) -> String {
    format!("big:{sid}")
}

fn problem(cx: &Ctx, key: &str, kind: &'static str, text: &str, ms: u64) {
    let p = Problem {
        kind,
        text: text.to_string(),
        at: ms,
    };
    lock(&cx.cl.st).problems.insert(key.to_string(), p);
}

/// A budget left changes out today: the problem row and the state (C13).
fn note_budget(cx: &Ctx, ms: u64) {
    problem(cx, "budget", "budget", BUDGET, ms);
    lock(&cx.cl.st).budget_day = Some(ms / DAY_MS);
}

// ---- the put ---------------------------------------------------------------------------------

/// The next put, sealed, with the objects the relay lacks (None: nothing to put).
fn plan_put(
    cx: &Ctx,
    t: &mut Track,
    path: &Path,
    due: Due,
    look: Look,
    base: Option<&Body>,
) -> Result<Option<Plan>, SvcError> {
    let live = live_of(t, look.flush);
    let closed = closed_for(look.flush);
    let beat = beat_due(t, look);
    let upload = due == Due::Upload || base.is_none();
    let (mut body, seen) = match base {
        Some(b) if !upload => (b.clone(), None),
        _ => {
            let Some((b, seen)) = upload_body(t, path, look.ms)? else {
                t.snap_size = Some(t.size);
                t.sent_live = Some(live);
                t.sent_closed = closed.map(str::to_string);
                return Ok(None);
            };
            (b, Some(seen))
        }
    };
    let same = base.is_some_and(|b| same_state(b, &body, live, closed));
    if same && !beat {
        if seen.is_some() {
            t.snap_size = seen;
            t.since = None;
        }
        t.sent_live = Some(live);
        t.sent_closed = closed.map(str::to_string);
        return Ok(None);
    }
    fill_header(&mut body, cx, t, base, look.ms);
    body.live = live;
    body.closed = closed.map(|why| closed_at(look.ms, why));
    let plan = make_plan(cx, t, body, seen)?;
    let new = plan.new_bytes();
    if new == 0 || room(cx, &t.sid, &plan.body, new) {
        return Ok(Some(plan));
    }
    note_budget(cx, look.ms);
    // A hand-over goes only with every line: live:false on a cut inline tail would hand over a
    // stale copy (R3C1).
    let give = look.flush == Some("give");
    let gated = gated_plan(cx, t, path, base, plan.body)?;
    if let Some(plan) = gated.filter(|p| !give || reaches_end(path, &p.body)) {
        return Ok(Some(plan));
    }
    lease_plan(cx, t, base, look)
}

/// Over a budget, with growth that does not fit: the ref as it is with the lease now (live,
/// closed, the beat), so a quit or a shutdown still says so; the growth waits (the snapshot size
/// stays). Not for a hand-over: `live:false` on a transcript without its last lines would hand
/// over a stale copy (the holder keeps it instead).
fn lease_plan(
    cx: &Ctx,
    t: &Track,
    base: Option<&Body>,
    look: Look,
) -> Result<Option<Plan>, SvcError> {
    let Some(b) = base.filter(|_| look.flush != Some("give")) else {
        return Ok(None);
    };
    let live = live_of(t, look.flush);
    let closed = closed_for(look.flush);
    let was = b.closed.as_ref().map(|c| c.why.as_str());
    if b.live == live && was == closed && !beat_due(t, look) {
        return Ok(None);
    }
    let mut body = b.clone();
    fill_header(&mut body, cx, t, base, look.ms);
    body.live = live;
    body.closed = closed.map(|why| closed_at(look.ms, why));
    make_plan(cx, t, body, None).map(Some)
}

fn closed_at(at: u64, why: &str) -> Closed {
    Closed {
        at,
        why: why.to_string(),
    }
}

/// The transcript snapshot and the session folder for an upload (None: no complete line yet),
/// with the file's length when it was read.
fn upload_body(t: &mut Track, path: &Path, ms: u64) -> Result<Option<(Body, u64)>, SvcError> {
    let read = read_tx(path, &mut t.inc).map_err(io_err("read", path))?;
    let Some((tx, seen)) = read else {
        return Ok(None);
    };
    let (files, skipped) = session_files(t, path, ms);
    let body = Body {
        tx,
        files,
        skipped,
        ..Body::default()
    };
    Ok(Some((body, seen)))
}

/// The ref already says all of it.
fn same_state(b: &Body, body: &Body, live: bool, closed: Option<&str>) -> bool {
    let tx = b.tx.size == body.tx.size && b.tx.sha256 == body.tx.sha256;
    let was = b.closed.as_ref().map(|c| c.why.as_str());
    tx && b.files == body.files && b.live == live && was == closed
}

fn fill_header(body: &mut Body, cx: &Ctx, t: &Track, base: Option<&Body>, ms: u64) {
    body.v = 1;
    body.kind = "claude".to_string();
    body.sid.clone_from(&t.sid);
    body.n = base.map_or(1, |b| b.n.max(1));
    body.at = ms;
    body.holder = Holder {
        machine: cx.me.to_string(),
        name: cx.name.to_string(),
    };
    body.term.clone_from(&t.term);
    body.beat = ms;
    body.cfg_name = cfg_name_of(&t.cfg);
    body.cwd.clone_from(&t.cwd);
    body.last_cwd.clone_from(&t.last_cwd);
    body.project = t.path.as_deref().map(project_of).unwrap_or_default();
    body.prev = base.and_then(|b| b.prev.clone());
}

fn make_plan(cx: &Ctx, t: &Track, mut body: Body, seen: Option<u64>) -> Result<Plan, SvcError> {
    let sealed = fit(cx.vault, &t.tag, &mut body)?;
    let needs = needs_of(cx.vault, &body);
    let missing = missing_of(cx.vault, needs)?;
    Ok(Plan {
        body,
        sealed,
        missing,
        seen,
    })
}

/// Room for `new` more object bytes: the vault not over 85%, this computer's conversations
/// within 384 MiB, and the `claude` daily budget.
fn room(cx: &Ctx, sid: &str, body: &Body, new: u64) -> bool {
    let (full, mut pinned) = {
        let st = lock(&cx.cl.st);
        let mut pinned = 0;
        for (s, r) in &st.file.convs {
            if s != sid && r.holder == cx.me {
                pinned += r.size;
            }
        }
        (st.full, pinned)
    };
    pinned += body.tx.size;
    pinned += body.files.iter().map(|f| f.size).sum::<u64>();
    !full && pinned <= CLAUDE_BUDGET && cx.env.budget_ok(new)
}

/// Over a budget: no new objects. The tail still goes while the transcript's chunks are the
/// ones on the relay and the growth fits the inline tail (C13: inline tails are not skipped).
fn gated_plan(
    cx: &Ctx,
    t: &Track,
    path: &Path,
    base: Option<&Body>,
    fresh: Body,
) -> Result<Option<Plan>, SvcError> {
    let Some(base) = base else {
        return Ok(None);
    };
    let done = pieces_len(&base.tx.chunks);
    if base.tx.chunks != fresh.tx.chunks || t.inc.done != done {
        return Ok(None);
    }
    let tx = gated_tx(&t.inc, path, &base.tx, fresh.tx.mtime).map_err(io_err("read", path))?;
    let Some(tx) = tx else {
        return Ok(None);
    };
    let mut body = fresh;
    body.tx = tx;
    body.files.clone_from(&base.files);
    body.skipped.clone_from(&base.skipped);
    let plan = make_plan(cx, t, body, None)?;
    Ok(plan.missing.is_empty().then_some(plan))
}

/// `base` with a new inline tail: from the end of its sub-chunks to the last line end less
/// than 32 KiB after it. None when its sub-chunks are not the file's or no line was added.
fn gated_tx(inc: &Inc, path: &Path, base: &Tx, mtime: u64) -> std::io::Result<Option<Tx>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let head = read_exact_at(&mut file, inc.done, pieces_len(&base.subs))?;
    let mut from = 0;
    for (o, len) in &base.subs {
        let to = from + *len as usize;
        let ok = head.get(from..to).is_some_and(|p| piece_name(p) == *o);
        if !ok {
            return Ok(None);
        }
        from = to;
    }
    let start = inc.done + head.len() as u64;
    let max = size.saturating_sub(start).min(TX_SUB - 1);
    let rest = read_exact_at(&mut file, start, max)?;
    let Some(end) = rest.iter().rposition(|b| *b == b'\n') else {
        return Ok(None);
    };
    let tail = rest.get(..=end).unwrap_or_default();
    let cut = start + tail.len() as u64;
    if cut <= base.size {
        return Ok(None);
    }
    let mut hasher = inc.hasher.clone();
    hasher.update(&head);
    hasher.update(tail);
    let mut tx = base.clone();
    tx.size = cut;
    tx.sha256 = hex(&hasher.finalize());
    tx.lines = inc.lines + count_lines(&head) + count_lines(tail);
    tx.mtime = mtime;
    set_tail(&mut tx, tail);
    Ok(Some(tx))
}

/// Seals `body` within the ref's 64 KiB: over 60 KiB the tail becomes one more sub-chunk;
/// still over, session files (then skipped rows) leave it.
fn fit(vault: &dyn Vault, tag: &str, body: &mut Body) -> Result<Vec<u8>, SvcError> {
    let sealed = seal_body(vault, tag, body)?;
    if sealed.len() <= BODY_FIT {
        return Ok(sealed);
    }
    let tail = tail_bytes(&body.tx).unwrap_or_default();
    if !tail.is_empty() {
        body.tx.subs.push((piece_name(&tail), tail.len() as u64));
        body.tx.tail.clear();
        body.tx.tail64.clear();
    }
    loop {
        let sealed = seal_body(vault, tag, body)?;
        if sealed.len() <= syncfmt::VAULT_BODY_MAX {
            return Ok(sealed);
        }
        if let Some(f) = body.files.pop() {
            if body.skipped.len() < SKIPPED_MAX {
                let row = Skipped {
                    rel: f.rel,
                    why: "room".to_string(),
                };
                body.skipped.push(row);
            }
        } else if body.skipped.pop().is_none() {
            return Err(SvcError::new("E_TOOBIG", TOO_BIG_BODY));
        }
    }
}

fn seal_body(vault: &dyn Vault, tag: &str, body: &Body) -> Result<Vec<u8>, SvcError> {
    vault.seal(tag, &plain_of(body)?)
}

fn plain_of<T: Serialize>(v: &T) -> Result<Vec<u8>, SvcError> {
    serde_json::to_vec(v).map_err(|e| SvcError::new("E_IO", e.to_string()))
}

/// The objects a body lists, each once, with where their bytes are: the transcript chunks, the
/// session files' chunks, then the sub-chunks (the ones that change last).
fn needs_of(vault: &dyn Vault, body: &Body) -> Vec<Need> {
    let mut out: Vec<Need> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut add = |o: &str, len: u64, file: Option<&str>, offset: u64| {
        let id = vault.obj_id(o, len);
        if seen.insert(id.clone()) {
            out.push(Need {
                id,
                o: o.to_string(),
                len,
                file: file.map(str::to_string),
                offset,
            });
        }
    };
    let mut offset = 0;
    for (o, len) in &body.tx.chunks {
        add(o, *len, None, offset);
        offset += len;
    }
    for f in &body.files {
        let mut at = 0;
        for (o, len) in &f.chunks {
            add(o, *len, Some(&f.rel), at);
            at += len;
        }
    }
    for (o, len) in &body.tx.subs {
        add(o, *len, None, offset);
        offset += len;
    }
    out
}

/// The needs whose objects the relay does not have.
fn missing_of(vault: &dyn Vault, needs: Vec<Need>) -> Result<Vec<Need>, SvcError> {
    let ids: Vec<String> = needs.iter().map(|n| n.id.clone()).collect();
    let mut missing = BTreeSet::new();
    for batch in ids.chunks(HAVE_BATCH) {
        missing.extend(vault.missing(batch)?);
    }
    let kept = needs.into_iter().filter(|n| missing.contains(&n.id));
    Ok(kept.collect())
}

/// Puts the objects the relay lacks (a look at most 4 MiB in all, a flush all of them). false:
/// the rest waits for the next look (also when a flush, a take or an install preempts the pass,
/// C4.1: it stops between two objects).
fn send(cx: &Ctx, t: &mut Track, path: &Path, plan: &Plan, look: Look) -> Result<bool, SvcError> {
    let class = class_of(t, look);
    let cap = look.flush.map_or(SEND_MAX, |_| u64::MAX);
    // First uploads (Bulk) share SEND_MAX per pass; a later upload has SEND_MAX of its own.
    let bulk = class == Class::Bulk;
    let mut own = 0u64;
    let dir = session_dir(path, &t.sid);
    for need in &plan.missing {
        let used = if bulk { cx.sent.get() } else { own };
        if used >= cap || syncpace::cancelled() {
            return Ok(false);
        }
        let source = match &need.file {
            Some(rel) => join_rel(&dir, rel),
            None => path.to_path_buf(),
        };
        let raw = read_at(&source, need.offset, need.len).map_err(io_err("read", &source))?;
        if piece_name(&raw) != need.o {
            t.inc = Inc::default();
            t.files.clear();
            return Err(SvcError::new("E_IO", CHANGED_FILE));
        }
        let sealed = cx.vault.seal_obj(&need.o, &raw)?;
        match syncpace::with_class(class, || cx.vault.put_obj(&need.id, &sealed)) {
            Ok(()) if bulk => cx.sent.set(cx.sent.get().saturating_add(need.len)),
            Ok(()) => own = own.saturating_add(need.len),
            // Preempted while it waited for the speed limit: the rest goes at the next look.
            Err(_) if syncpace::cancelled() => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Flush > Normal > Bulk: a flush, the later uploads, the first upload of a transcript.
fn class_of(t: &Track, look: Look) -> Class {
    match (look.flush, t.first) {
        (Some(_), _) => Class::Flush,
        (None, true) => Class::Bulk,
        (None, false) => Class::Normal,
    }
}

/// The put itself (compare-and-set). Stale: read again; still this computer's (its own earlier
/// write raced), once more on the version now there; another computer's: elsewhere.
fn write(cx: &Ctx, t: &mut Track, ver: u64, mut plan: Plan, look: Look) -> Result<(), SvcError> {
    let mut expect = ver;
    for round in 0..2 {
        let put = put_sealed(cx.vault, &t.tag, expect, &plan.body, &plan.sealed);
        match put {
            Ok(Ok(ver)) => {
                stored(cx, t, expect, ver, plan, look);
                return Ok(());
            }
            Ok(Err(_)) if round == 0 => {
                t.known = None;
                let (cur, base) = current(cx, t, look)?;
                if !held_here(cx, base.as_ref()) {
                    went_elsewhere(cx, t, look);
                    return Ok(());
                }
                if let Some(b) = &base {
                    plan.body.n = b.n.max(1);
                    plan.body.prev.clone_from(&b.prev);
                }
                plan.sealed = seal_body(cx.vault, &t.tag, &plan.body)?;
                expect = cur;
            }
            Ok(Err(_)) => break,
            Err(e) if e.code == "E_TOOMANY" && expect == 0 => {
                problem(cx, "many", "claude", TOO_MANY, look.ms);
                t.retry = Some(look.now + RETRY);
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

/// The ref with its objects: up to 256 ids in `objs`, the rest in pin sets (put first).
fn put_sealed(vault: &dyn Vault, tag: &str, expect: u64, body: &Body, sealed: &[u8]) -> Put {
    let ids: Vec<String> = needs_of(vault, body).into_iter().map(|n| n.id).collect();
    let Some((groups, objs)) = split_pins(ids) else {
        return Err(SvcError::new("E_TOOBIG", TOO_BIG_BODY));
    };
    let mut pins = Vec::with_capacity(groups.len());
    for group in &groups {
        pins.push(vault.put_pins(group)?);
    }
    vault.put(tag, expect, sealed, &objs, &pins)
}

/// Over 256 ids, the first ones (the chunks, which do not change) go in pin sets of 64, at most
/// 15 of them.
fn split_pins(mut ids: Vec<String>) -> Option<Split> {
    if ids.len() <= OBJS_MAX {
        return Some((Vec::new(), ids));
    }
    let groups = (ids.len() - OBJS_MAX).div_ceil(PIN_GROUP);
    if groups > PINS_MAX {
        return None;
    }
    let rest = ids.split_off(groups * PIN_GROUP);
    let sets = ids.chunks(PIN_GROUP).map(<[String]>::to_vec).collect();
    Some((sets, rest))
}

/// After a put: the version is this computer's, the cache says what it put.
fn stored(cx: &Ctx, t: &mut Track, expect: u64, ver: u64, plan: Plan, look: Look) {
    t.known = Some(Known {
        ver,
        at: look.now,
        ours: true,
    });
    t.put_at = Some(look.now);
    t.sent_live = Some(plan.body.live);
    t.sent_closed = plan.body.closed.as_ref().map(|c| c.why.clone());
    if let Some(seen) = plan.seen {
        t.snap_size = Some(seen);
        t.since = None;
        t.first = false;
    }
    {
        let mut st = lock(&cx.cl.st);
        let st = &mut *st;
        let skew = signed_gap(look.ms, ver);
        if skew.unsigned_abs() < DAY_MS {
            st.skew = skew;
        }
        if expect == 0 {
            if !st.file.created.contains(&t.tag) {
                st.file.created.push(t.tag.clone());
            }
            st.listing = None;
        }
        st.problems.remove("many");
        let rec = st.file.convs.entry(t.sid.clone()).or_default();
        rec.tag.clone_from(&t.tag);
        rec_of_body(rec, ver, ver, Some(&plan.body));
        rec.trusted = true;
        rec.read = look.ms;
        rec.free = 0;
        rec.uploaded = Some(Mark {
            size: plan.body.tx.size,
            sha: plan.body.tx.sha256.clone(),
        });
        save(cx.core, &st.file);
    }
    t.body = Some(plan.body);
}

/// `a − b`, signed.
fn signed_gap(a: u64, b: u64) -> i64 {
    let gap = i64::try_from(a.abs_diff(b)).unwrap_or(i64::MAX);
    if a >= b {
        gap
    } else {
        -gap
    }
}

// ---- reading the ref -------------------------------------------------------------------------

fn conv_label(sid: &str) -> String {
    format!("claude\n{sid}")
}

fn req_label(sid: &str) -> String {
    format!("leasereq\n{sid}")
}

/// The ref `tag` of conversation `sid`, opened (None: there is none).
fn read_ref(vault: &dyn Vault, tag: &str, sid: &str) -> Result<Option<Got>, SvcError> {
    let Some(r) = vault.get(tag)? else {
        return Ok(None);
    };
    let plain = vault.open(tag, &r.body).ok();
    let body = plain.and_then(|p| parse_body(&p, sid));
    Ok(Some(Got {
        ver: r.ver,
        at: r.at,
        dev: r.dev,
        body,
    }))
}

fn parse_body(plain: &[u8], sid: &str) -> Option<Body> {
    let body: Body = serde_json::from_slice(plain).ok()?;
    valid_body(&body, sid).then_some(body)
}

/// Notes a read of conversation `sid` in the cache (`trusted` None: as it was); the Conv it is.
fn note_got(
    cx: &Ctx,
    sid: &str,
    tag: &str,
    got: Option<&Got>,
    trusted: Option<bool>,
    ms: u64,
) -> Conv {
    let mut st = lock(&cx.cl.st);
    let st = &mut *st;
    let rec = st.file.convs.entry(sid.to_string()).or_default();
    rec.tag = tag.to_string();
    match got {
        Some(g) => rec_of_body(rec, g.ver, g.at, g.body.as_ref()),
        None => rec_of_body(rec, 0, 0, None),
    }
    if let Some(trusted) = trusted {
        rec.trusted = trusted;
    }
    rec.read = ms;
    let conv = conv_of_rec(rec, st.skew);
    cap_recs(st);
    save(cx.core, &st.file);
    conv
}

fn rec_of_body(rec: &mut Rec, ver: u64, at: u64, body: Option<&Body>) {
    let empty = Body::default();
    let b = body.unwrap_or(&empty);
    rec.ver = ver;
    rec.at = at;
    rec.holder.clone_from(&b.holder.machine);
    rec.name.clone_from(&b.holder.name);
    rec.term.clone_from(&b.term);
    rec.live = b.live;
    rec.beat = b.beat;
    rec.closed.clone_from(&b.closed);
    rec.cfg_name.clone_from(&b.cfg_name);
    rec.cwd.clone_from(&b.cwd);
    rec.last_cwd.clone_from(&b.last_cwd);
    rec.size = b.tx.size;
}

/// The Conv of a cache record; `beat` is its version's time on this computer's clock.
fn conv_of_rec(r: &Rec, skew: i64) -> Conv {
    let beat = r.at.saturating_add_signed(skew);
    let closed = r.closed.as_ref().map(|c| (c.at, c.why.clone()));
    Conv {
        ver: r.ver,
        holder: (r.holder.clone(), r.name.clone()),
        term: r.term.clone(),
        live: r.live,
        beat,
        closed,
        trusted: r.trusted,
        cfg_name: r.cfg_name.clone(),
        cwd: r.cwd.clone(),
        last_cwd: r.last_cwd.clone(),
        size: r.size,
    }
}

/// At most 512 records: the ones read longest ago that this computer does not hold go first.
fn cap_recs(st: &mut State) {
    while st.file.convs.len() > RECS_MAX {
        let mut oldest: Option<(u64, String)> = None;
        for (sid, r) in &st.file.convs {
            let theirs = r.holder != st.me;
            if theirs && oldest.as_ref().is_none_or(|(read, _)| r.read < *read) {
                oldest = Some((r.read, sid.clone()));
            }
        }
        let Some((_, sid)) = oldest else {
            return;
        };
        st.file.convs.remove(&sid);
    }
}

/// The reader check (C9, relay 1.4): its holder's computer wrote the ref, or the computer that
/// handed it back (`prev`). Relay 1.3 lists no devices.
fn trust_of(listing: &VaultListing, got: &Got) -> bool {
    if !listing.web {
        return true;
    }
    let Some(b) = &got.body else {
        return false;
    };
    let wrote = |machine: &str| listing.dev_of(machine) == Some(got.dev.as_str());
    let back = b.prev.as_ref().is_some_and(|p| wrote(&p.machine));
    !got.dev.is_empty() && (wrote(&b.holder.machine) || back)
}

fn read_conv(cx: &Ctx, sid: &str, look: Look) -> Result<Option<Conv>, SvcError> {
    let tag = cx.vault.tag(&conv_label(sid));
    let Some(got) = read_ref(cx.vault, &tag, sid)? else {
        note_got(cx, sid, &tag, None, Some(false), look.ms);
        return Ok(None);
    };
    let listing = listing_of(cx, look.now, false)?;
    let trusted = trust_of(&listing, &got);
    let conv = note_got(cx, sid, &tag, Some(&got), Some(trusted), look.ms);
    Ok(Some(conv))
}

/// `GET /vault`, kept a minute (`fresh`: read now).
fn listing_of(cx: &Ctx, now: Instant, fresh: bool) -> Result<VaultListing, SvcError> {
    if !fresh {
        let st = lock(&cx.cl.st);
        if let Some((at, listing)) = &st.listing {
            if now.duration_since(*at) < LISTING_TTL {
                return Ok(listing.clone());
            }
        }
    }
    let listing = cx.vault.listing()?;
    lock(&cx.cl.st).listing = Some((now, listing.clone()));
    Ok(listing)
}

// ---- ref accounting --------------------------------------------------------------------------

/// Whether this computer may create one more conversation ref (C9): at 32 created it first
/// deletes its oldest one nothing carries; no new one while it counts 208.
fn may_create(cx: &Ctx, look: Look) -> Result<bool, SvcError> {
    let mut listing = listing_of(cx, look.now, false)?;
    let created = {
        let mut st = lock(&cx.cl.st);
        prune_created(&mut st, &listing);
        st.file.created.len()
    };
    if created >= CREATED_MAX {
        if !make_room(cx, &listing, look)? {
            return Ok(false);
        }
        listing = listing_of(cx, look.now, false)?;
    }
    let st = lock(&cx.cl.st);
    Ok(count_refs(&st, &listing, cx.dev) < REFS_STOP)
}

/// `created` without the tags the relay no longer lists.
fn prune_created(st: &mut State, listing: &VaultListing) {
    let tags: BTreeSet<&str> = listing.refs.iter().map(|r| r.tag.as_str()).collect();
    st.file.created.retain(|t| tags.contains(t.as_str()));
}

/// The refs this computer counts: the ones it created or asked with, and the ones its device
/// wrote last (C9).
fn count_refs(st: &State, listing: &VaultListing, dev: &str) -> usize {
    let mut tags: BTreeSet<&str> = st.file.created.iter().map(String::as_str).collect();
    tags.extend(st.asks.values().map(|a| a.tag.as_str()));
    for r in &listing.refs {
        if !dev.is_empty() && r.dev == dev {
            tags.insert(r.tag.as_str());
        }
    }
    tags.len()
}

/// Deletes the oldest conversation ref this computer created and holds that is not live and
/// that no terminal on any computer carries.
fn make_room(cx: &Ctx, listing: &VaultListing, look: Look) -> Result<bool, SvcError> {
    let Some(carried) = carried_sids(cx, listing, look.now) else {
        return Ok(false);
    };
    let victim = {
        let st = lock(&cx.cl.st);
        oldest_free(&st, cx.me, &carried)
    };
    let Some((sid, tag, ver)) = victim else {
        return Ok(false);
    };
    drop_ref(cx, &sid, &tag, ver, look.ms)
}

fn oldest_free(st: &State, me: &str, carried: &BTreeSet<String>) -> Option<Victim> {
    let mut best: Option<(u64, Victim)> = None;
    for (sid, r) in &st.file.convs {
        let mine = r.holder == me && st.file.created.contains(&r.tag);
        if !mine || r.live || carried.contains(sid) {
            continue;
        }
        if best.as_ref().is_none_or(|(at, _)| r.at < *at) {
            best = Some((r.at, (sid.clone(), r.tag.clone(), r.ver)));
        }
    }
    best.map(|(_, v)| v)
}

/// The conversations a live, dormant or shelved terminal carries: this computer's and the
/// other computers' shelves (None: a shelf could not be read). Kept a minute.
fn carried_sids(cx: &Ctx, listing: &VaultListing, now: Instant) -> Option<BTreeSet<String>> {
    {
        let st = lock(&cx.cl.st);
        if let Some((at, set)) = &st.carried {
            if now.duration_since(*at) < CARRIED_TTL {
                return Some(set.clone());
            }
        }
    }
    let mut set: BTreeSet<String> = cx.env.terms().into_iter().map(|t| t.sid).collect();
    for m in &listing.machines {
        if m.machine_id != cx.me {
            set.extend(cx.env.shelf_sids(&m.machine_id)?);
        }
    }
    lock(&cx.cl.st).carried = Some((now, set.clone()));
    Some(set)
}

/// Deletes conversation ref `tag` (compare-and-set); changed meanwhile, it is read again and
/// deleted only while it is still this computer's and not live.
fn drop_ref(cx: &Ctx, sid: &str, tag: &str, ver: u64, ms: u64) -> Result<bool, SvcError> {
    let mut expect = ver;
    for _ in 0..2 {
        match cx.vault.delete(tag, expect) {
            Ok(()) => {
                forget(cx, sid, tag);
                return Ok(true);
            }
            Err(e) if e.code == "E_STALE" => {
                let Some(got) = read_ref(cx.vault, tag, sid)? else {
                    forget(cx, sid, tag);
                    return Ok(true);
                };
                let body = got.body.as_ref();
                let ours = body.is_some_and(|b| b.holder.machine == cx.me && !b.live);
                if !ours {
                    note_got(cx, sid, tag, Some(&got), None, ms);
                    return Ok(false);
                }
                expect = got.ver;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

fn forget(cx: &Ctx, sid: &str, tag: &str) {
    let mut st = lock(&cx.cl.st);
    st.file.created.retain(|t| t != tag);
    st.file.convs.remove(sid);
    st.listing = None;
    save(cx.core, &st.file);
}

/// Every 10 minutes: the refs gone from the relay leave the cache, and a ref this computer holds
/// is deleted a day after no terminal on any computer carried its conversation (C9).
fn prune(cx: &Ctx, look: Look) -> Result<(), SvcError> {
    let listing = listing_of(cx, look.now, true)?;
    let held = !held_sids(&lock(&cx.cl.st), cx.me).is_empty();
    let carried = if held {
        carried_sids(cx, &listing, look.now)
    } else {
        None
    };
    let drops = {
        let mut st = lock(&cx.cl.st);
        let st = &mut *st;
        prune_created(st, &listing);
        let tags: BTreeSet<&str> = listing.refs.iter().map(|r| r.tag.as_str()).collect();
        let mut drops = Vec::new();
        for (sid, rec) in &mut st.file.convs {
            if rec.holder != cx.me || !tags.contains(rec.tag.as_str()) {
                continue;
            }
            match &carried {
                Some(set) if set.contains(sid) => rec.free = 0,
                Some(_) if rec.free == 0 => rec.free = look.ms,
                Some(_) if look.ms.saturating_sub(rec.free) >= DROP_AFTER_MS => {
                    drops.push((sid.clone(), rec.tag.clone(), rec.ver));
                }
                _ => {}
            }
        }
        let keep = |_: &String, r: &mut Rec| keep_rec(r, &tags, cx.me, look.ms);
        st.file.convs.retain(keep);
        save(cx.core, &st.file);
        drops
    };
    for (sid, tag, ver) in drops {
        drop_ref(cx, &sid, &tag, ver, look.ms)?;
    }
    Ok(())
}

/// A record stays while its ref is on the relay, and (another computer's) a week after it was
/// last read.
fn keep_rec(r: &Rec, tags: &BTreeSet<&str>, me: &str, ms: u64) -> bool {
    let recent = r.holder == me || ms.saturating_sub(r.read) < FORGET_MS;
    tags.contains(r.tag.as_str()) && recent
}

// ---- hand-over requests ----------------------------------------------------------------------

/// The hand-over requests for the conversations this computer holds (every minute, or soon
/// after a push): `sync.handoff.changed` when they change.
fn poll_requests(cx: &Ctx, look: Look) -> Result<(), SvcError> {
    let mine = {
        let mut st = lock(&cx.cl.st);
        if within(st.req_at, look.now, REQ_EVERY) {
            return Ok(());
        }
        st.req_at = Some(look.now);
        held_sids(&st, cx.me)
    };
    let asked = requests_for(cx, mine, look)?;
    let changed = {
        let mut st = lock(&cx.cl.st);
        let changed = st.requests != asked;
        st.requests = asked;
        changed
    };
    if changed {
        cx.env.emit(CHANGED_EV, json!({}));
    }
    Ok(())
}

/// The open hand-over requests for conversations `mine` (the listing says which exist).
fn requests_for(
    cx: &Ctx,
    mine: Vec<String>,
    look: Look,
) -> Result<BTreeMap<String, Request>, SvcError> {
    let mut asked = BTreeMap::new();
    if mine.is_empty() {
        return Ok(asked);
    }
    let listing = listing_of(cx, look.now, false)?;
    let tags: BTreeSet<&str> = listing.refs.iter().map(|r| r.tag.as_str()).collect();
    for sid in mine {
        let tag = cx.vault.tag(&req_label(&sid));
        if !tags.contains(tag.as_str()) {
            continue;
        }
        let Some((_, req)) = read_request(cx.vault, &tag, &sid)? else {
            continue;
        };
        if req.answer.is_none() && req.from.machine != cx.me {
            let r = Request {
                machine: req.from.machine,
                name: clean_text(&req.from.name, NAME_MAX),
                at: req.at,
            };
            asked.insert(sid, r);
        }
    }
    Ok(asked)
}

fn held_sids(st: &State, me: &str) -> Vec<String> {
    let mut out = Vec::new();
    for (sid, r) in &st.file.convs {
        if r.holder == me && r.ver != 0 {
            out.push(sid.clone());
        }
    }
    out
}

/// This computer's hand-over requests: an answer is noted and the request deleted; after 10
/// minutes without one it is deleted too.
fn poll_asks(cx: &Ctx, look: Look) -> Result<(), SvcError> {
    let asks = {
        let mut st = lock(&cx.cl.st);
        if st.asks.is_empty() || within(st.ask_at, look.now, ASK_EVERY) {
            return Ok(());
        }
        st.ask_at = Some(look.now);
        st.asks.clone()
    };
    let mut changed = false;
    for (sid, ask) in asks {
        if let Some((_, seen)) = &ask.answer {
            if look.ms.saturating_sub(*seen) >= ASK_TTL_MS {
                lock(&cx.cl.st).asks.remove(&sid);
                changed = true;
            }
            continue;
        }
        let old = look.ms.saturating_sub(ask.at) >= ASK_TTL_MS;
        match read_request(cx.vault, &ask.tag, &sid)? {
            Some((ver, req)) if req.answer.is_some() || old => {
                drop_request(cx.vault, &ask.tag, ver)?;
                answered(cx, &sid, req.answer.map(|a| (a, look.ms)));
                changed = true;
            }
            Some(_) => {}
            None => {
                lock(&cx.cl.st).asks.remove(&sid);
                changed = true;
            }
        }
    }
    if changed {
        cx.env.emit(CHANGED_EV, json!({}));
    }
    Ok(())
}

/// A request answered (kept 10 minutes for the status), or given up (`answer` None).
fn answered(cx: &Ctx, sid: &str, answer: Option<(String, u64)>) {
    let mut st = lock(&cx.cl.st);
    match answer {
        Some(a) => {
            if let Some(ask) = st.asks.get_mut(sid) {
                ask.answer = Some(a);
            }
        }
        None => {
            st.asks.remove(sid);
        }
    }
    st.listing = None;
}

fn drop_request(vault: &dyn Vault, tag: &str, ver: u64) -> Result<(), SvcError> {
    match vault.delete(tag, ver) {
        Err(e) if e.code != "E_STALE" => Err(e),
        _ => Ok(()),
    }
}

fn read_request(vault: &dyn Vault, tag: &str, sid: &str) -> Result<Option<Req>, SvcError> {
    let Some(r) = vault.get(tag)? else {
        return Ok(None);
    };
    let plain = vault.open(tag, &r.body).ok();
    let req = plain.and_then(|p| serde_json::from_slice::<LeaseReq>(&p).ok());
    let req = req.filter(|q| valid_req(q, sid));
    Ok(req.map(|q| (r.ver, q)))
}

fn valid_req(q: &LeaseReq, sid: &str) -> bool {
    let answer = q.answer.as_deref();
    let answer = answer.is_none_or(|a| a == "give" || a == "keep");
    q.v == 1 && q.kind == "leasereq" && q.sid == sid && valid_machine(&q.from.machine) && answer
}

fn ask_in(cx: &Ctx, machine: &str, sid: &str, look: Look) -> Result<(), SvcError> {
    if machine == cx.me {
        return Err(SvcError::bad_param("machineId"));
    }
    let listing = listing_of(cx, look.now, true)?;
    let count = count_refs(&lock(&cx.cl.st), &listing, cx.dev);
    if count >= REFS_STOP {
        return Err(SvcError::new("E_TOOMANY", TOO_MANY));
    }
    let tag = cx.vault.tag(&req_label(sid));
    let req = LeaseReq {
        v: 1,
        kind: "leasereq".to_string(),
        sid: sid.to_string(),
        from: Holder {
            machine: cx.me.to_string(),
            name: cx.name.to_string(),
        },
        at: look.ms,
        answer: None,
        answered_at: None,
    };
    let sealed = cx.vault.seal(&tag, &plain_of(&req)?)?;
    let mut expect = 0;
    for _ in 0..2 {
        match cx.vault.put(&tag, expect, &sealed, &[], &[])? {
            Ok(_) => {
                asked(cx, sid, &tag, machine, look);
                return Ok(());
            }
            Err(cur) => expect = cur,
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

fn asked(cx: &Ctx, sid: &str, tag: &str, machine: &str, look: Look) {
    let mut st = lock(&cx.cl.st);
    let ask = Ask {
        tag: tag.to_string(),
        machine: machine.to_string(),
        at: look.ms,
        answer: None,
    };
    st.asks.insert(sid.to_string(), ask);
    st.ask_at = None;
    st.listing = None;
    st.wake = true;
    drop(st);
    cx.cl.wake.notify_all();
}

/// The holder's answer (CAS). Give: the transcript's last tail and `live:false` go first, and no
/// puts follow while the other computer takes it.
fn answer_in(cx: &Ctx, sid: &str, give: bool, look: Look) -> Result<(), SvcError> {
    let tag = cx.vault.tag(&req_label(sid));
    let Some((ver, mut req)) = read_request(cx.vault, &tag, sid)? else {
        return Err(SvcError::new("E_NOREF", NO_REQUEST));
    };
    // Over the budget the last lines could not go up: the conversation stays here (keep).
    let give = if give {
        match give_up(cx, sid, look) {
            Ok(()) => true,
            Err(e) if e.code == "E_BUDGET" => false,
            Err(e) => return Err(e),
        }
    } else {
        false
    };
    let word = if give { "give" } else { "keep" };
    req.answer = Some(word.to_string());
    req.answered_at = Some(look.ms);
    let sealed = cx.vault.seal(&tag, &plain_of(&req)?)?;
    if cx.vault.put(&tag, ver, &sealed, &[], &[])?.is_err() {
        return Err(SvcError::new("E_STALE", STALE));
    }
    lock(&cx.cl.st).requests.remove(sid);
    cx.env.emit(CHANGED_EV, json!({}));
    Ok(())
}

fn give_up(cx: &Ctx, sid: &str, look: Look) -> Result<(), SvcError> {
    let track = lock(&cx.cl.st).tracks.remove(sid);
    let Some(mut t) = track else {
        return Ok(());
    };
    let was = t.running;
    t.running = false;
    let last = Look {
        flush: Some("give"),
        ..look
    };
    let result = sync_one(cx, &mut t, last);
    // The last lines did not go up (over the budget): it is not handed over. A put that carried
    // them in its inline tail counts, though it leaves the snapshot size as it was (R3C2).
    let short = !t.elsewhere && t.path.is_some() && !all_up(&t);
    let kept = result.is_ok() && short;
    let mut st = lock(&cx.cl.st);
    if kept {
        t.running = was;
    } else {
        st.hold.insert(sid.to_string(), look.now + GIVE_HOLD);
    }
    st.tracks.insert(sid.to_string(), t);
    drop(st);
    if kept {
        return Err(SvcError::new("E_BUDGET", BUDGET));
    }
    result
}

/// Every line of the transcript is on the relay: the last snapshot read all of the file, or the
/// body put last reaches its last line end.
fn all_up(t: &Track) -> bool {
    if t.snap_size.is_some_and(|s| s >= t.size) {
        return true;
    }
    let (Some(path), Some(body)) = (t.path.as_deref(), t.body.as_ref()) else {
        return false;
    };
    reaches_end(path, body)
}

/// `body`'s transcript reaches the file's last line end (false when the file cannot be read).
fn reaches_end(path: &Path, body: &Body) -> bool {
    line_end(path).is_ok_and(|end| body.tx.size >= end)
}

/// The position after the transcript's last line end (0: no complete line yet).
fn line_end(path: &Path) -> std::io::Result<u64> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    Ok(last_line_end(&mut file, 0, size)?.unwrap_or(0))
}

/// [`can_give`] under the gate: the track is looked at and put back as it was found (its
/// hashed chunks may have grown).
fn can_give_in(cx: &Ctx, sid: &str, look: Look) -> bool {
    let Some(mut t) = lock(&cx.cl.st).tracks.remove(sid) else {
        return true;
    };
    let can = goes_whole(cx, &mut t, look).unwrap_or(true);
    lock(&cx.cl.st).tracks.insert(sid.to_string(), t);
    can
}

/// [`can_give_in`] for one track: every line is up already, there is room for the growth, or it
/// fits the inline tail with [`GIVE_ROOM`] to spare.
fn goes_whole(cx: &Ctx, t: &mut Track, look: Look) -> Result<bool, SvcError> {
    let Some(path) = t.path.clone().filter(|_| !t.elsewhere) else {
        return Ok(true);
    };
    let Some(base) = t.body.clone() else {
        return Ok(true);
    };
    let end = line_end(&path).map_err(io_err("read", &path))?;
    if base.tx.size >= end {
        return Ok(true);
    }
    let Some((mut fresh, _)) = upload_body(t, &path, look.ms)? else {
        return Ok(true);
    };
    fill_header(&mut fresh, cx, t, Some(&base), look.ms);
    fresh.live = live_of(t, look.flush);
    fresh.closed = closed_for(look.flush).map(|why| closed_at(look.ms, why));
    let plan = make_plan(cx, t, fresh, None)?;
    let new = plan.new_bytes();
    if new == 0 || room(cx, &t.sid, &plan.body, new) {
        return Ok(true);
    }
    let done = pieces_len(&base.tx.chunks);
    if base.tx.chunks != plan.body.tx.chunks || t.inc.done != done {
        return Ok(false);
    }
    let start = t.inc.done + pieces_len(&base.tx.subs);
    Ok(end.saturating_sub(start) + GIVE_ROOM < TX_SUB)
}

// ---- fetch, take, release --------------------------------------------------------------------

fn fetch_in(cx: &Ctx, sid: &str, target: &Path, look: Look) -> Result<Fetched, SvcError> {
    let tag = cx.vault.tag(&conv_label(sid));
    let Some(got) = read_ref(cx.vault, &tag, sid)? else {
        return Err(SvcError::new("E_NOREF", NO_REF));
    };
    let listing = listing_of(cx, look.now, false)?;
    let trusted = trust_of(&listing, &got);
    let conv = note_got(cx, sid, &tag, Some(&got), Some(trusted), look.ms);
    let Some(body) = got.body else {
        return Err(damaged());
    };
    let tmp = with_suffix(target, ".tp-tmp");
    if let Err(e) = download_tx(cx, sid, &body.tx, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    download_files(cx.vault, &body.files, &with_suffix(target, ".tp-files"));
    {
        let mut st = lock(&cx.cl.st);
        if st.fetched.len() >= FETCHED_MAX {
            st.fetched.pop_first();
        }
        st.fetched.insert(tmp.clone(), sid.to_string());
    }
    Ok(Fetched {
        tmp,
        size: body.tx.size,
        sha: body.tx.sha256,
        conv,
    })
}

/// Downloads the transcript to `tmp` (progress events), checking every piece and the sha256.
fn download_tx(cx: &Ctx, sid: &str, tx: &Tx, tmp: &Path) -> Result<(), SvcError> {
    if !valid_tx(tx) {
        return Err(damaged());
    }
    if let Some(dir) = tmp.parent() {
        std::fs::create_dir_all(dir).map_err(io_err("create", dir))?;
    }
    let mut file = File::create(tmp).map_err(io_err("write", tmp))?;
    let mut hasher = Sha256::new();
    let mut done = 0;
    progress(cx, sid, done, tx.size);
    for (o, len) in tx.chunks.iter().chain(&tx.subs) {
        let raw = get_piece(cx.vault, o, *len)?;
        hasher.update(&raw);
        file.write_all(&raw).map_err(io_err("write", tmp))?;
        done += len;
        progress(cx, sid, done, tx.size);
    }
    let tail = tail_bytes(tx).ok_or_else(damaged)?;
    hasher.update(&tail);
    file.write_all(&tail).map_err(io_err("write", tmp))?;
    file.sync_all().map_err(io_err("write", tmp))?;
    let size = done + tail.len() as u64;
    if size != tx.size || hex(&hasher.finalize()) != tx.sha256 {
        return Err(damaged());
    }
    progress(cx, sid, size, tx.size);
    Ok(())
}

fn progress(cx: &Ctx, sid: &str, done: u64, total: u64) {
    let p = json!({"sid": sid, "phase": "conversation", "done": done, "total": total});
    cx.env.emit(PROGRESS_EV, p);
}

/// One piece, checked against its name.
fn get_piece(vault: &dyn Vault, o: &str, len: u64) -> Result<Vec<u8>, SvcError> {
    let id = vault.obj_id(o, len);
    let Some(sealed) = vault.get_obj(&id)? else {
        return Err(SvcError::new("E_SYNC_MISSING", GONE));
    };
    let raw = vault.open_obj(o, len, &sealed)?;
    if raw.len() as u64 != len || piece_name(&raw) != o {
        return Err(damaged());
    }
    Ok(raw)
}

/// The session folder's files into `dir` (a file that cannot be had is left out).
fn download_files(vault: &dyn Vault, files: &[FileRec], dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    for f in files {
        if !valid_file(f) {
            continue;
        }
        let Some(bytes) = file_bytes(vault, f) else {
            continue;
        };
        let _ = atomic_write(&join_rel(dir, &f.rel), &bytes);
    }
}

fn file_bytes(vault: &dyn Vault, f: &FileRec) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for (o, len) in &f.chunks {
        bytes.extend(get_piece(vault, o, *len).ok()?);
    }
    (hex(&sha256(&bytes)) == f.sha256).then_some(bytes)
}

/// Take (C9): a compare-and-set put that makes this computer the holder of the version just
/// read, with its transcript and files; a third computer holding it now: `E_LEASE`.
fn take_in(cx: &Ctx, sid: &str, from: &Conv, term: &str, look: Look) -> Result<Conv, SvcError> {
    let tag = cx.vault.tag(&conv_label(sid));
    for _ in 0..3 {
        let Some(got) = read_ref(cx.vault, &tag, sid)? else {
            return Ok(unwritten(cx, term));
        };
        let Some(cur) = got.body.clone() else {
            return Err(damaged());
        };
        if cur.holder.machine == cx.me {
            return Ok(note_got(cx, sid, &tag, Some(&got), Some(true), look.ms));
        }
        if cur.holder.machine != from.holder.0 {
            return Err(lease_error(&cur, got.at));
        }
        if cur.tx.size != from.size {
            return Err(SvcError::new("E_STALE", MOVED_ON));
        }
        let body = taken_body(cx, &cur, term, look.ms);
        let sealed = seal_body(cx.vault, &tag, &body)?;
        if let Ok(ver) = put_sealed(cx.vault, &tag, got.ver, &body, &sealed)? {
            return Ok(took(cx, sid, &tag, ver, body, cur, look));
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

/// No ref yet: nothing to take, this computer's first put creates it.
fn unwritten(cx: &Ctx, term: &str) -> Conv {
    Conv {
        holder: (cx.me.to_string(), cx.name.to_string()),
        term: term.to_string(),
        trusted: true,
        ..Conv::default()
    }
}

fn lease_error(cur: &Body, at: u64) -> SvcError {
    let data = json!({"holder": cur.holder.machine, "name": cur.holder.name, "at": at});
    SvcError::new("E_LEASE", LEASED).with_data(data)
}

fn taken_body(cx: &Ctx, cur: &Body, term: &str, ms: u64) -> Body {
    let mut b = cur.clone();
    b.n = cur.n.saturating_add(1);
    b.at = ms;
    b.holder = Holder {
        machine: cx.me.to_string(),
        name: cx.name.to_string(),
    };
    b.term = term.to_string();
    b.live = false;
    b.beat = ms;
    b.closed = None;
    b.prev = Some(Prev {
        machine: cur.holder.machine.clone(),
        at: cur.at,
    });
    b
}

/// After a take: the body before it is kept for a release, and no puts until the install.
fn took(cx: &Ctx, sid: &str, tag: &str, ver: u64, body: Body, prev: Body, look: Look) -> Conv {
    let mut st = lock(&cx.cl.st);
    let st = &mut *st;
    if st.taken.len() >= TAKEN_MAX {
        st.taken.pop_first();
    }
    st.taken.insert(sid.to_string(), (ver, prev));
    st.hold.insert(sid.to_string(), look.now + TAKE_HOLD);
    st.reset.insert(sid.to_string());
    let rec = st.file.convs.entry(sid.to_string()).or_default();
    rec.tag = tag.to_string();
    rec_of_body(rec, ver, ver, Some(&body));
    rec.trusted = true;
    rec.read = look.ms;
    rec.free = 0;
    let conv = conv_of_rec(rec, st.skew);
    save(cx.core, &st.file);
    conv
}

/// Release on failure (C9): the body from before this computer's take is written back
/// (compare-and-set on the version this computer wrote).
fn release_in(cx: &Ctx, sid: &str, back_to: &Conv, look: Look) -> Result<(), SvcError> {
    let tag = cx.vault.tag(&conv_label(sid));
    let saved = lock(&cx.cl.st).taken.remove(sid);
    let Some(got) = read_ref(cx.vault, &tag, sid)? else {
        return Ok(());
    };
    let Some(cur) = got.body else {
        return Err(damaged());
    };
    if cur.holder.machine != cx.me {
        return Ok(());
    }
    let mut body = match saved {
        Some((ver, prev)) if ver == got.ver => prev,
        _ => handed_back(&cur, back_to)?,
    };
    body.n = cur.n.saturating_add(1);
    body.at = look.ms;
    body.prev = Some(Prev {
        machine: cx.me.to_string(),
        at: look.ms,
    });
    let sealed = seal_body(cx.vault, &tag, &body)?;
    match put_sealed(cx.vault, &tag, got.ver, &body, &sealed)? {
        Ok(ver) => {
            released(cx, sid, &tag, ver, &body, look.ms);
            Ok(())
        }
        Err(_) => Err(SvcError::new("E_STALE", STALE)),
    }
}

/// The current body with the lease of `back_to` (when the body before the take is not known).
fn handed_back(cur: &Body, back_to: &Conv) -> Result<Body, SvcError> {
    let (machine, name) = &back_to.holder;
    if !valid_machine(machine) {
        return Err(SvcError::bad_param("backTo"));
    }
    let mut b = cur.clone();
    b.holder = Holder {
        machine: machine.clone(),
        name: clean_text(name, NAME_MAX),
    };
    b.term.clone_from(&back_to.term);
    b.live = back_to.live;
    b.beat = back_to.beat;
    b.closed = back_to.closed.as_ref().map(closed_of);
    Ok(b)
}

fn closed_of(c: &(u64, String)) -> Closed {
    closed_at(c.0, &c.1)
}

fn released(cx: &Ctx, sid: &str, tag: &str, ver: u64, body: &Body, ms: u64) {
    let mut st = lock(&cx.cl.st);
    let st = &mut *st;
    st.hold.remove(sid);
    st.reset.insert(sid.to_string());
    let rec = st.file.convs.entry(sid.to_string()).or_default();
    rec.tag = tag.to_string();
    rec_of_body(rec, ver, ver, Some(body));
    rec.read = ms;
    save(cx.core, &st.file);
}

// ---- install ---------------------------------------------------------------------------------

/// The install rules (C10): busy, missing, a prefix, the power-off tail, diverged.
fn install_in(
    core: &Core,
    cl: &Claude,
    f: &Fetched,
    target: &Path,
    setup: &Setup,
) -> Result<Installed, SvcError> {
    let more = [cfg_of_target(target), setup.env_cfg.clone()];
    let cfgs = candidate_cfgs(&setup.home, more.into_iter().flatten().collect());
    if setup.running || sessions_busy(&cfgs, &setup.sid) {
        return Err(SvcError::new("E_TX_BUSY", BUSY));
    }
    let mark = {
        let st = lock(&cl.st);
        let rec = st.file.convs.get(&setup.sid);
        rec.and_then(|r| r.uploaded.clone())
    };
    let rule = rule_for(target, &f.tmp, mark.as_ref()).map_err(io_err("read", target))?;
    let ms = now_ms();
    let saved_dir = syncstore::sync_dir(core).join("claude").join(&setup.sid);
    let done = match rule {
        Rule::Write => {
            move_file(&f.tmp, target)?;
            Installed::Written
        }
        Rule::Append => {
            move_file(&f.tmp, target)?;
            Installed::Appended
        }
        Rule::Keep => {
            let _ = std::fs::remove_file(&f.tmp);
            Installed::Appended
        }
        Rule::Replace(lines) => {
            let saved = saved_dir.join(format!("local-{ms}.jsonl"));
            move_file(target, &saved)?;
            move_file(&f.tmp, target)?;
            Installed::ReplacedTail { saved, lines }
        }
        Rule::Diverged => {
            let holder = f.conv.holder.0.as_str();
            let holder = if valid_machine(holder) {
                holder
            } else {
                "other"
            };
            let saved = saved_dir.join(format!("{holder}-{ms}.jsonl"));
            move_file(&f.tmp, &saved)?;
            let _ = std::fs::remove_dir_all(with_suffix(target, ".tp-files"));
            let data = json!({"saved": display(&saved)});
            return Err(SvcError::new("E_TX_DIVERGED", DIVERGED).with_data(data));
        }
    };
    install_files(target, &setup.sid);
    written(core, cl, &setup.sid, f, ms);
    Ok(done)
}

/// The installed transcript is the one on the relay now: it counts as this computer's last
/// upload (rule c′ later).
fn written(core: &Core, cl: &Claude, sid: &str, f: &Fetched, ms: u64) {
    let mut st = lock(&cl.st);
    let st = &mut *st;
    st.fetched.remove(&f.tmp);
    st.hold.remove(sid);
    st.reset.insert(sid.to_string());
    let rec = st.file.convs.entry(sid.to_string()).or_default();
    rec.uploaded = Some(Mark {
        size: f.size,
        sha: f.sha.clone(),
    });
    rec.written = Some(Written {
        size: f.size,
        sha: f.sha.clone(),
        at: ms,
    });
    save(core, &st.file);
}

fn sid_for(cl: &Claude, f: &Fetched, target: &Path) -> Result<String, SvcError> {
    let known = lock(&cl.st).fetched.get(&f.tmp).cloned();
    let stem = target.file_stem().and_then(|s| s.to_str());
    let sid = known.unwrap_or_else(|| stem.unwrap_or_default().to_string());
    check_sid(&sid)?;
    Ok(sid)
}

fn rule_for(local: &Path, incoming: &Path, mark: Option<&Mark>) -> std::io::Result<Rule> {
    let Ok(meta) = std::fs::metadata(local) else {
        return Ok(Rule::Write);
    };
    let have = meta.len();
    let size = std::fs::metadata(incoming)?.len();
    if have <= size && is_prefix(local, incoming, have)? {
        return Ok(Rule::Append);
    }
    if size < have && is_prefix(incoming, local, size)? {
        return Ok(Rule::Keep);
    }
    let Some(mark) = mark.filter(|m| m.size > 0) else {
        return Ok(Rule::Diverged);
    };
    if hash_prefix(incoming, mark.size)?.is_some_and(|h| h == mark.sha) {
        return Ok(Rule::Replace(lines_after(local, mark.size)?));
    }
    Ok(Rule::Diverged)
}

/// The config dirs a running Claude may use here: `<home>/.claude*` and `more` (the target's,
/// `$CLAUDE_CONFIG_DIR`).
fn candidate_cfgs(home: &Path, more: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = more;
    if let Ok(entries) = std::fs::read_dir(home) {
        for e in entries.flatten() {
            let named = e.file_name().to_string_lossy().starts_with(".claude");
            if named && e.path().is_dir() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// `<cfg>` of a target `<cfg>/projects/<p>/<sid>.jsonl`.
fn cfg_of_target(target: &Path) -> Option<PathBuf> {
    let projects = target.parent()?.parent()?;
    if projects.file_name()? != "projects" {
        return None;
    }
    projects.parent().map(Path::to_path_buf)
}

/// `<cfg>/sessions/<pid>.json` naming `sid` with a live pid (Claude's internal format,
/// crates/ptyd/src/claude.rs).
fn dir_busy(dir: &Path, sid: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for e in entries.flatten().take(SESSIONS_MAX) {
        let path = e.path();
        if !path.extension().is_some_and(|x| x == "json") {
            continue;
        }
        let Some((pid, id)) = session_file(&path) else {
            continue;
        };
        if id == sid && pid != 0 && tp_ipc::util::pid_alive(pid) {
            return true;
        }
    }
    false
}

fn session_file(path: &Path) -> Option<(u32, String)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > SESSION_FILE_MAX {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let v: Value = serde_json::from_slice(&bytes).ok()?;
    let pid = v.get("pid").and_then(Value::as_u64)?;
    let pid = u32::try_from(pid).ok()?;
    Some((pid, str_of(&v, "sessionId").to_string()))
}

/// The fetched session files (`<target>.tp-files`) into `<project>/<sid>/`: a missing file, or
/// one the incoming file continues; a local file that differs is kept.
fn install_files(target: &Path, sid: &str) {
    let from = with_suffix(target, ".tp-files");
    let to = target.with_file_name(sid);
    for (rel, f) in walk(&from) {
        if !valid_rel(&rel) {
            continue;
        }
        let dest = join_rel(&to, &rel);
        let replace = match std::fs::metadata(&dest) {
            Ok(m) => m.len() <= f.size && is_prefix(&dest, &f.path, m.len()).unwrap_or(false),
            Err(_) => true,
        };
        if replace {
            let _ = move_file(&f.path, &dest);
        }
    }
    let _ = std::fs::remove_dir_all(from);
}

/// Rename (atomic), else copy and remove.
fn move_file(from: &Path, to: &Path) -> Result<(), SvcError> {
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).map_err(io_err("create", dir))?;
    }
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to).map_err(io_err("copy", to))?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

// ---- the transcript --------------------------------------------------------------------------

impl Inc {
    /// One more complete chunk.
    fn push(&mut self, raw: &[u8]) {
        self.hasher.update(raw);
        self.lines += count_lines(raw);
        self.chunks.push((piece_name(raw), raw.len() as u64));
        self.done += raw.len() as u64;
    }

    /// The snapshot: the complete chunks, then `rem` (the bytes after them, to a line end).
    fn finish(&self, rem: &[u8], mtime: u64) -> Tx {
        let mut hasher = self.hasher.clone();
        hasher.update(rem);
        let (pieces, tail) = rem.as_chunks::<{ TX_SUB as usize }>();
        let subs = pieces.iter().map(|p| (piece_name(p), TX_SUB)).collect();
        let mut tx = Tx {
            size: self.done + rem.len() as u64,
            sha256: hex(&hasher.finalize()),
            lines: self.lines + count_lines(rem),
            mtime,
            chunks: self.chunks.clone(),
            subs,
            ..Tx::default()
        };
        set_tail(&mut tx, tail);
        tx
    }
}

/// The transcript up to its last line end (None: no complete line yet), with the file's length.
/// The complete chunks are read and hashed once (`inc`); a file that changed under them starts
/// over.
fn read_tx(path: &Path, inc: &mut Inc) -> std::io::Result<Option<(Tx, u64)>> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let size = meta.len();
    if !inc_holds(&mut file, inc, size)? {
        *inc = Inc::default();
    }
    let mut cut = last_line_end(&mut file, inc.done.saturating_sub(1), size)?;
    if cut.is_none() && inc.done > 0 {
        *inc = Inc::default();
        cut = last_line_end(&mut file, 0, size)?;
    }
    let Some(cut) = cut else {
        return Ok(None);
    };
    while inc.done + TX_CHUNK <= cut {
        let raw = read_exact_at(&mut file, inc.done, TX_CHUNK)?;
        inc.push(&raw);
    }
    let rem = read_exact_at(&mut file, inc.done, cut - inc.done)?;
    Ok(Some((inc.finish(&rem, mtime_ms(&meta)), size)))
}

/// The last chunk `inc` hashed is still the file's.
fn inc_holds(file: &mut File, inc: &Inc, size: u64) -> std::io::Result<bool> {
    let Some((o, len)) = inc.chunks.last() else {
        return Ok(true);
    };
    if size < inc.done {
        return Ok(false);
    }
    let raw = read_exact_at(file, inc.done - len, *len)?;
    Ok(piece_name(&raw) == *o)
}

/// The position after the last `\n` at or after `from` (None: there is none).
fn last_line_end(file: &mut File, from: u64, size: u64) -> std::io::Result<Option<u64>> {
    let mut end = size;
    while end > from {
        let start = end.saturating_sub(BLOCK as u64).max(from);
        let block = read_exact_at(file, start, end - start)?;
        if let Some(i) = block.iter().rposition(|b| *b == b'\n') {
            return Ok(Some(start + i as u64 + 1));
        }
        end = start;
    }
    Ok(None)
}

fn read_at(path: &Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    read_exact_at(&mut file, offset, len)
}

fn read_exact_at(file: &mut File, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let n = usize::try_from(len).map_err(|_| std::io::Error::other("too long"))?;
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; n];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

fn piece_name(raw: &[u8]) -> String {
    format!("tx:{}", hex(&sha256(raw)))
}

fn count_lines(raw: &[u8]) -> u64 {
    raw.iter().filter(|b| **b == b'\n').count() as u64
}

fn set_tail(tx: &mut Tx, bytes: &[u8]) {
    match std::str::from_utf8(bytes) {
        Ok(text) => {
            tx.tail = text.to_string();
            tx.tail64.clear();
        }
        Err(_) => {
            tx.tail.clear();
            tx.tail64 = STANDARD.encode(bytes);
        }
    }
}

/// The inline tail's bytes (None: bad base64).
fn tail_bytes(tx: &Tx) -> Option<Vec<u8>> {
    if tx.tail64.is_empty() {
        return Some(tx.tail.as_bytes().to_vec());
    }
    STANDARD.decode(&tx.tail64).ok()
}

fn pieces_len(pieces: &[Piece]) -> u64 {
    pieces.iter().map(|(_, len)| len).sum()
}

/// The `cwd` of the last transcript line that has one, in the last 64 KiB (C10.6).
fn read_last_cwd(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let from = size.saturating_sub(CWD_TAIL);
    let bytes = read_exact_at(&mut file, from, size - from).ok()?;
    last_cwd_of(&bytes)
}

fn last_cwd_of(bytes: &[u8]) -> Option<String> {
    for line in bytes.split(|b| *b == b'\n').rev() {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let cwd = str_of(&v, "cwd");
        if !cwd.is_empty() {
            return Some(clean_text(cwd, CWD_MAX));
        }
    }
    None
}

fn project_of(path: &Path) -> String {
    let dir = path.parent().and_then(Path::file_name).unwrap_or_default();
    dir.to_string_lossy().into_owned()
}

fn cfg_name_of(cfg: &Path) -> String {
    let name = cfg.file_name().unwrap_or_default();
    clean_text(&name.to_string_lossy(), NAME_MAX)
}

fn dir_char(unit: u16) -> char {
    match u8::try_from(unit) {
        Ok(b) if b.is_ascii_alphanumeric() => char::from(b),
        _ => '-',
    }
}

// ---- the session folder ----------------------------------------------------------------------

/// `<project>/<sid>/` next to the transcript.
fn session_dir(path: &Path, sid: &str) -> PathBuf {
    path.with_file_name(sid)
}

/// The session folder's settled files (≤ 16 MiB, ≤ 128 files; a file once it has not changed
/// for a minute), and the ones left out.
fn session_files(t: &mut Track, path: &Path, ms: u64) -> (Vec<FileRec>, Vec<Skipped>) {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    let mut bytes = 0;
    let mut kept = BTreeMap::new();
    for (rel, f) in walk(&session_dir(path, &t.sid)) {
        if let Some(why) = skip_why(&rel, files.len(), bytes, f.size) {
            if skipped.len() < SKIPPED_MAX {
                let rel = clean_text(&rel, TITLE_MAX);
                let why = why.to_string();
                skipped.push(Skipped { rel, why });
            }
            continue;
        }
        let old = t.files.remove(&rel);
        let settled = match old {
            Some(s) if s.0 == f.size && s.1 == f.mtime => Some(s),
            old if ms.saturating_sub(f.mtime) < STABLE_MS => old,
            _ => file_rec(&rel, &f).map(|r| (f.size, f.mtime, r)),
        };
        let Some(settled) = settled else {
            continue;
        };
        bytes += settled.2.size;
        files.push(settled.2.clone());
        kept.insert(rel, settled);
    }
    t.files = kept;
    (files, skipped)
}

fn skip_why(rel: &str, count: usize, bytes: u64, size: u64) -> Option<&'static str> {
    if !valid_rel(rel) {
        return Some("name");
    }
    if count >= DIR_FILES {
        return Some("many");
    }
    if bytes + size > DIR_MAX {
        return Some("big");
    }
    None
}

fn file_rec(rel: &str, f: &Found) -> Option<FileRec> {
    let raw = std::fs::read(&f.path).ok()?;
    if raw.len() as u64 > DIR_MAX {
        return None;
    }
    let chunks = raw.chunks(TX_CHUNK as usize);
    let chunks = chunks.map(|c| (piece_name(c), c.len() as u64)).collect();
    Some(FileRec {
        rel: rel.to_string(),
        size: raw.len() as u64,
        sha256: hex(&sha256(&raw)),
        chunks,
    })
}

/// The files under `dir` (no links; not a top-level `file-history`), by `/` path.
fn walk(dir: &Path) -> BTreeMap<String, Found> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(dir.to_path_buf(), String::new(), 1)];
    let mut left = WALK_MAX;
    while let Some((at, base, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(at) else {
            continue;
        };
        for e in entries.flatten() {
            if left == 0 {
                return out;
            }
            left -= 1;
            let name = e.file_name().to_string_lossy().into_owned();
            let Ok(kind) = e.file_type() else {
                continue;
            };
            let top = base.is_empty();
            let rel = if top {
                name.clone()
            } else {
                format!("{base}/{name}")
            };
            if kind.is_dir() {
                let history = top && name == "file-history";
                if !history && depth < DIR_DEPTH {
                    stack.push((e.path(), rel, depth + 1));
                }
                continue;
            }
            if !kind.is_file() {
                continue;
            }
            let Ok(meta) = e.metadata() else {
                continue;
            };
            let item = Found {
                path: e.path(),
                size: meta.len(),
                mtime: mtime_ms(&meta),
            };
            out.insert(rel, item);
        }
    }
    out
}

fn join_rel(dir: &Path, rel: &str) -> PathBuf {
    let mut path = dir.to_path_buf();
    path.extend(rel.split('/'));
    path
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn is_prefix(short: &Path, long: &Path, n: u64) -> std::io::Result<bool> {
    let mut a = File::open(short)?;
    let mut b = File::open(long)?;
    if b.metadata()?.len() < n {
        return Ok(false);
    }
    let mut x = vec![0u8; BLOCK];
    let mut y = vec![0u8; BLOCK];
    let mut left = n;
    while left > 0 {
        let k = left.min(BLOCK as u64) as usize;
        let (Some(xs), Some(ys)) = (x.get_mut(..k), y.get_mut(..k)) else {
            return Ok(false);
        };
        a.read_exact(xs)?;
        b.read_exact(ys)?;
        if xs != ys {
            return Ok(false);
        }
        left -= k as u64;
    }
    Ok(true)
}

/// The sha256 hex of the first `n` bytes (None: the file is shorter).
fn hash_prefix(path: &Path, n: u64) -> std::io::Result<Option<String>> {
    let mut file = File::open(path)?;
    if file.metadata()?.len() < n {
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; BLOCK];
    let mut left = n;
    while left > 0 {
        let k = left.min(BLOCK as u64) as usize;
        let Some(part) = buf.get_mut(..k) else {
            return Ok(None);
        };
        file.read_exact(part)?;
        hasher.update(part);
        left -= k as u64;
    }
    Ok(Some(hex(&hasher.finalize())))
}

/// The lines after byte `from` (a last line without `\n` counts).
fn lines_after(path: &Path, from: u64) -> std::io::Result<u32> {
    let size = std::fs::metadata(path)?.len();
    let rest = read_at(path, from.min(size), size.saturating_sub(from))?;
    let open = rest.last().is_some_and(|b| *b != b'\n');
    let lines = count_lines(&rest) + u64::from(open);
    Ok(u32::try_from(lines).unwrap_or(u32::MAX))
}

// ---- checks ----------------------------------------------------------------------------------

/// Claude's session id: a lowercase UUID.
fn valid_sid(sid: &str) -> bool {
    sid.len() == 36 && sid.bytes().all(|b| is_lower_hex(b) || b == b'-')
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"._-".contains(&b)
}

/// A session file's path: at most 4 parts of `[A-Za-z0-9._-]`, no `.` or `..`.
fn valid_rel(rel: &str) -> bool {
    let depth = rel.split('/').count();
    rel.len() <= 255 && depth <= DIR_DEPTH && rel.split('/').all(valid_part)
}

fn valid_part(p: &str) -> bool {
    !p.is_empty() && p != "." && p != ".." && p.bytes().all(name_byte)
}

fn is_sha(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(is_lower_hex)
}

fn valid_piece(o: &str) -> bool {
    o.strip_prefix("tx:").is_some_and(is_sha)
}

fn pieces_ok(pieces: &[Piece], min: u64, max: u64) -> bool {
    let ok = |(o, len): &Piece| valid_piece(o) && (min..=max).contains(len);
    pieces.iter().all(ok)
}

fn valid_body(b: &Body, sid: &str) -> bool {
    let holder = b.holder.machine.is_empty() || valid_machine(&b.holder.machine);
    let files = b.files.len() <= DIR_FILES && b.files.iter().all(valid_file);
    let head = b.v == 1 && b.kind == "claude" && b.sid == sid;
    head && holder && files && b.skipped.len() <= 4096 && valid_tx(&b.tx)
}

fn valid_tx(tx: &Tx) -> bool {
    let Some(tail) = tail_bytes(tx) else {
        return false;
    };
    let chunks = tx.chunks.len() <= CHUNKS_MAX && pieces_ok(&tx.chunks, TX_CHUNK, TX_CHUNK);
    let subs = tx.subs.len() <= SUBS_MAX && pieces_ok(&tx.subs, 1, TX_SUB);
    let size = pieces_len(&tx.chunks) + pieces_len(&tx.subs) + tail.len() as u64;
    chunks && subs && size == tx.size && tx.size <= TX_MAX && is_sha(&tx.sha256)
}

fn valid_file(f: &FileRec) -> bool {
    let chunks = f.chunks.len() <= FILE_CHUNKS_MAX && pieces_ok(&f.chunks, 1, TX_CHUNK);
    valid_rel(&f.rel) && chunks && pieces_len(&f.chunks) == f.size && is_sha(&f.sha256)
}

fn damaged() -> SvcError {
    SvcError::new("E_SYNC_DAMAGED", DAMAGED)
}

fn io_err<'a>(op: &'a str, path: &'a Path) -> impl Fn(std::io::Error) -> SvcError + 'a {
    move |e| SvcError::io(op, &display(path), &e)
}

/// `at` is set and less than `d` before `now`.
fn within(at: Option<Instant>, now: Instant, d: Duration) -> bool {
    at.is_some_and(|t| now.duration_since(t) < d)
}

/// `at` is set and at least `d` before `now`.
fn past(at: Option<Instant>, now: Instant, d: Duration) -> bool {
    at.is_some_and(|t| now.duration_since(t) >= d)
}

// ---- the status ------------------------------------------------------------------------------

fn status_value(st: &State, ms: u64) -> Value {
    let day = ms / DAY_MS;
    let mut bytes = 0;
    let mut names = BTreeSet::new();
    for r in st.file.convs.values() {
        if r.holder == st.me && r.ver != 0 {
            bytes += r.size;
        }
        if !r.cfg_name.is_empty() {
            names.insert(r.cfg_name.as_str());
        }
    }
    let mut problems = Vec::new();
    for p in st.problems.values() {
        if p.kind == "budget" && st.budget_day != Some(day) {
            continue;
        }
        problems.push(json!({"kind": p.kind, "text": p.text, "at": p.at}));
    }
    let asks: Vec<Value> = st.asks.iter().map(|(sid, a)| ask_json(sid, a)).collect();
    let requests = st.requests.iter().map(|(s, r)| request_json(s, r));
    let requests: Vec<Value> = requests.collect();
    json!({
        "state": state_now(st, day),
        "offline": st.offline,
        "sessions": st.sessions,
        "bytes": bytes,
        "problems": problems,
        "cfgNames": names,
        "asks": asks,
        "requests": requests,
        "error": st.error,
    })
}

/// "on", "off", "consent", "nokey", "old", "full" or "budget".
fn state_now(st: &State, day: u64) -> &'static str {
    match st.state {
        "" => "off",
        "on" if st.full => "full",
        "on" if st.budget_day == Some(day) => "budget",
        state => state,
    }
}

fn ask_json(sid: &str, a: &Ask) -> Value {
    let answer = a.answer.as_ref().map(|(word, _)| word.as_str());
    json!({"sid": sid, "machineId": a.machine, "at": a.at, "answer": answer})
}

fn request_json(sid: &str, r: &Request) -> Value {
    json!({"sid": sid, "machineId": r.machine, "name": r.name, "at": r.at})
}

// ---- the cache file --------------------------------------------------------------------------

fn cache_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(CACHE_FILE)
}

fn load(core: &Core, st: &mut State) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    match load_json(&cache_path(core)) {
        Ok(Some(v)) => st.file = serde_json::from_value(v).unwrap_or_default(),
        Ok(None) => {}
        Err(line) => core.log(&format!("claude: {line}")),
    }
    st.file.v = 1;
}

/// Saves `syncclaude.json` (0600); a failure is logged (the next change saves again).
fn save(core: &Core, f: &CacheFile) {
    let path = cache_path(core);
    let bytes = serde_json::to_vec(f).unwrap_or_default();
    match atomic_write(&path, &bytes) {
        Ok(()) => private(&path),
        Err(e) => {
            let line = format!("claude: could not save {}: {e}", display(&path));
            core.log(&line);
        }
    }
}

#[cfg(unix)]
fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn private(_path: &Path) {}

// ---- the terminals, the relay ----------------------------------------------------------------

/// This computer as a pass sees it (a fake one in the tests).
trait Env {
    /// The live and dormant terminals with a Claude conversation.
    fn terms(&self) -> Vec<Term>;
    fn home(&self) -> PathBuf;
    /// The `claude` daily budget allows `bytes` more (C13).
    fn budget_ok(&self, bytes: u64) -> bool;
    /// The conversations computer `machine`'s shelf lists (None: it could not be read).
    fn shelf_sids(&self, machine: &str) -> Option<Vec<String>>;
    fn emit(&self, ev: &str, payload: Value);
    /// Claude works in a folder it did not work in before (C6.1: a new worktree is looked at).
    fn new_cwd(&self, cwd: &Path);
}

/// The relay's vault and objects as the conversations use them (a fake one in the tests).
trait Vault {
    fn tag(&self, label: &str) -> String;
    fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError>;
    fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError>;
    /// The object id of piece `o` (`len` bytes, one chunk).
    fn obj_id(&self, o: &str, len: u64) -> String;
    fn seal_obj(&self, o: &str, raw: &[u8]) -> Result<Vec<u8>, SvcError>;
    fn open_obj(&self, o: &str, len: u64, sealed: &[u8]) -> Result<Vec<u8>, SvcError>;
    fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError>;
    fn put(&self, tag: &str, expect: u64, body: &[u8], objs: &[String], pins: &[String]) -> Put;
    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError>;
    /// The ids the relay does not have.
    fn missing(&self, ids: &[String]) -> Result<Vec<String>, SvcError>;
    fn put_obj(&self, id: &str, sealed: &[u8]) -> Result<(), SvcError>;
    fn get_obj(&self, id: &str) -> Result<Option<Vec<u8>>, SvcError>;
    fn put_pins(&self, ids: &[String]) -> Result<String, SvcError>;
    fn listing(&self) -> Result<VaultListing, SvcError>;
    fn usage(&self) -> Result<Value, SvcError>;
}

/// This computer through the services.
struct Live<'a>(&'a Arc<Core>);

impl Env for Live<'_> {
    fn terms(&self) -> Vec<Term> {
        terms_of(&ptysess::list(self.0, None))
    }

    fn home(&self) -> PathBuf {
        ptyhost::home_dir()
    }

    fn budget_ok(&self, bytes: u64) -> bool {
        syncpub::budget_ok(self.0, "claude", bytes)
    }

    fn shelf_sids(&self, machine: &str) -> Option<Vec<String>> {
        let p = json!({"machineId": machine});
        let list = syncshelf::list(self.0, &p).ok()?;
        Some(shelf_sids_of(&list))
    }

    fn emit(&self, ev: &str, payload: Value) {
        self.0.emit_all(ev, payload);
    }

    fn new_cwd(&self, cwd: &Path) {
        crate::syncwt::trigger(self.0, cwd, true);
    }
}

/// The relay through the engine, with the sync key.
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

    fn obj_id(&self, o: &str, len: u64) -> String {
        self.key.obj_id(o, len.max(1), 0)
    }

    fn seal_obj(&self, o: &str, raw: &[u8]) -> Result<Vec<u8>, SvcError> {
        let len = raw.len() as u64;
        let plan = syncfmt::plan_blob(&self.key, o, len, len);
        syncfmt::seal_chunk(&self.key, &plan, 0, raw).map_err(|e| SvcError::new("E_IO", e))
    }

    fn open_obj(&self, o: &str, len: u64, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
        let plan = syncfmt::plan_blob(&self.key, o, len, len);
        syncfmt::open_chunk(&self.key, &plan, 0, sealed)
    }

    fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError> {
        syncnet::vault_get(self.core, tag)
    }

    fn put(&self, tag: &str, expect: u64, body: &[u8], objs: &[String], pins: &[String]) -> Put {
        // Conversation and hand-over refs are short refs (relay 1.5, C13).
        syncnet::vault_put_short(self.core, tag, expect, body, objs, pins)
    }

    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
        syncnet::vault_delete(self.core, tag, expect)
    }

    fn missing(&self, ids: &[String]) -> Result<Vec<String>, SvcError> {
        syncnet::have(self.core, ids)
    }

    fn put_obj(&self, id: &str, sealed: &[u8]) -> Result<(), SvcError> {
        syncnet::put_obj(self.core, id, sealed)
    }

    fn get_obj(&self, id: &str) -> Result<Option<Vec<u8>>, SvcError> {
        syncnet::get_obj(self.core, id)
    }

    fn put_pins(&self, ids: &[String]) -> Result<String, SvcError> {
        syncnet::put_pins(self.core, ids)
    }

    fn listing(&self) -> Result<VaultListing, SvcError> {
        syncnet::vault_listing(self.core)
    }

    fn usage(&self) -> Result<Value, SvcError> {
        syncnet::usage(self.core)
    }
}

/// The terminals with a Claude conversation: live (not exited) or dormant (`pty.list`).
fn terms_of(list: &Value) -> Vec<Term> {
    let listed = list.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = Vec::new();
    for s in listed {
        let exited = s.get("exited").and_then(Value::as_bool) == Some(true);
        let dormant = s.get("dormant").is_some_and(Value::is_object);
        if exited && !dormant {
            continue;
        }
        let Some(c) = s.get("claude").filter(|c| c.is_object()) else {
            continue;
        };
        let sid = str_of(c, "sessionId");
        if !valid_sid(sid) {
            continue;
        }
        let running = !dormant && c.get("running").and_then(Value::as_bool) == Some(true);
        let cwd = text(c, "cwd").or_else(|| text(s, "cwdNow"));
        let cwd = cwd.or_else(|| text(s, "cwd")).unwrap_or_default();
        let t = Term {
            id: clean_text(str_of(s, "id"), NAME_MAX),
            title: title_of(s),
            sid: sid.to_string(),
            running,
            cfg: text(c, "configDir").map(PathBuf::from),
            cwd: clean_text(cwd, CWD_MAX),
            created_at: s.get("createdAt").and_then(Value::as_u64).unwrap_or(0),
        };
        out.push(t);
    }
    out
}

/// The name a terminal shows: the user's (`titleSet`), else the program's, else the shell's.
fn title_of(m: &Value) -> String {
    let set = m.get("titleSet").and_then(Value::as_bool) == Some(true);
    let program = if set { None } else { text(m, "programTitle") };
    let named = program.or_else(|| text(m, "title"));
    let title = named.or_else(|| text(m, "shell")).unwrap_or("Terminal");
    clean_text(title, TITLE_MAX)
}

/// A string field, trimmed; None when it is missing or empty.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    let s = v.get(key).and_then(Value::as_str).map(str::trim);
    s.filter(|s| !s.is_empty())
}

/// The conversations a `sync.shelf.list` answer's terminals carry (`claude.sessionId`).
fn shelf_sids_of(list: &Value) -> Vec<String> {
    let terms = list.get("terms").and_then(Value::as_array);
    let mut out = Vec::new();
    for t in terms.into_iter().flatten() {
        let sid = t.pointer("/claude/sessionId").and_then(Value::as_str);
        if let Some(sid) = sid.filter(|s| valid_sid(s)) {
            out.push(sid.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};
    use crate::synckey::test_key;
    use crate::syncnet::{VaultEntry, VaultMachine};
    use std::cell::RefCell;
    use std::fs::OpenOptions;

    const SID: &str = "0123abcd-0000-4000-8000-00000000c1a0";
    const SID2: &str = "0123abcd-0000-4000-8000-00000000c1a2";
    const OTHER: &str = "01OTHERMACHINE000000000000";
    const THIRD: &str = "01THIRDMACHINE000000000000";
    const DEV_ME: &str = "d_me";
    const DEV_OTHER: &str = "d_other";
    const DEV_THIRD: &str = "d_third";
    const CWD: &str = "/work/app";
    /// The relay's versions and the looks' times start here (ms).
    const T0: u64 = 1_700_000_000_000;

    /// A put: the tag, its `expect`, and the answer.
    type Op = (String, u64, Result<u64, u64>);

    /// The relay in memory: refs (compare-and-set), objects and pin sets, with the test key.
    struct Fake {
        key: SyncKey,
        /// Sealing leaves the bytes as they are (sizes a test can count).
        plain: bool,
        refs: RefCell<BTreeMap<String, VaultRef>>,
        objs: RefCell<BTreeMap<String, Vec<u8>>>,
        pins: RefCell<BTreeMap<String, Vec<String>>>,
        /// The length of every piece a stored body lists, by object id.
        lens: RefCell<BTreeMap<String, u64>>,
        puts: RefCell<Vec<Op>>,
        gets: Cell<usize>,
        clock: Cell<u64>,
        /// The device that writes now.
        writer: RefCell<String>,
        machines: Vec<VaultMachine>,
    }

    impl Fake {
        fn new() -> Fake {
            Fake {
                key: test_key(),
                plain: false,
                refs: RefCell::default(),
                objs: RefCell::default(),
                pins: RefCell::default(),
                lens: RefCell::default(),
                puts: RefCell::default(),
                gets: Cell::new(0),
                clock: Cell::new(T0),
                writer: RefCell::new(DEV_ME.to_string()),
                machines: vec![machine(TEST_MACHINE, DEV_ME), machine(OTHER, DEV_OTHER)],
            }
        }

        fn writes_as(&self, dev: &str) {
            *self.writer.borrow_mut() = dev.to_string();
        }

        fn next_ver(&self) -> u64 {
            let ver = self.clock.get() + 1;
            self.clock.set(ver);
            ver
        }

        /// The body of conversation `sid`'s ref.
        fn body(&self, sid: &str) -> Body {
            let tag = self.tag(&conv_label(sid));
            let got = read_ref(self, &tag, sid).unwrap().unwrap();
            got.body.unwrap()
        }

        fn puts_of(&self, tag: &str) -> Vec<Op> {
            let puts = self.puts.borrow();
            puts.iter().filter(|p| p.0 == tag).cloned().collect()
        }

        /// Notes the pieces a stored body lists.
        fn note_lens(&self, tag: &str, sealed: &[u8]) {
            let plain = self.open(tag, sealed).unwrap_or_default();
            let Ok(body) = serde_json::from_slice::<Body>(&plain) else {
                return;
            };
            let files = body.files.iter().flat_map(|f| &f.chunks);
            let pieces = body.tx.chunks.iter().chain(&body.tx.subs).chain(files);
            let mut lens = self.lens.borrow_mut();
            for (o, len) in pieces {
                lens.insert(self.obj_id(o, *len), *len);
            }
        }
    }

    impl Vault for Fake {
        fn tag(&self, label: &str) -> String {
            self.key.vault_tag(label)
        }

        fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
            if self.plain {
                return Ok(plain.to_vec());
            }
            syncfmt::seal_vault(&self.key, tag, plain)
        }

        fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
            if self.plain {
                return Ok(sealed.to_vec());
            }
            syncfmt::open_vault(&self.key, tag, sealed)
        }

        fn obj_id(&self, o: &str, len: u64) -> String {
            self.key.obj_id(o, len.max(1), 0)
        }

        fn seal_obj(&self, o: &str, raw: &[u8]) -> Result<Vec<u8>, SvcError> {
            let len = raw.len() as u64;
            let plan = syncfmt::plan_blob(&self.key, o, len, len);
            syncfmt::seal_chunk(&self.key, &plan, 0, raw).map_err(|e| SvcError::new("E_IO", e))
        }

        fn open_obj(&self, o: &str, len: u64, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
            let plan = syncfmt::plan_blob(&self.key, o, len, len);
            syncfmt::open_chunk(&self.key, &plan, 0, sealed)
        }

        fn get(&self, tag: &str) -> Result<Option<VaultRef>, SvcError> {
            self.gets.set(self.gets.get() + 1);
            Ok(self.refs.borrow().get(tag).cloned())
        }

        fn put(
            &self,
            tag: &str,
            expect: u64,
            body: &[u8],
            objs: &[String],
            pins: &[String],
        ) -> Put {
            let cur = self.refs.borrow().get(tag).map_or(0, |r| r.ver);
            let have = |id: &String| self.objs.borrow().contains_key(id);
            let pinned = |id: &String| self.pins.borrow().contains_key(id);
            let listed = objs.iter().all(have) && pins.iter().all(pinned);
            assert!(listed, "a put lists what the relay does not have");
            assert!(body.len() <= syncfmt::VAULT_BODY_MAX);
            assert!(objs.len() <= OBJS_MAX && pins.len() <= 16);
            let answer = if cur == expect {
                Ok(self.next_ver())
            } else {
                Err(cur)
            };
            let op = (tag.to_string(), expect, answer);
            self.puts.borrow_mut().push(op);
            if let Ok(ver) = answer {
                self.note_lens(tag, body);
                let r = VaultRef {
                    tag: tag.to_string(),
                    ver,
                    at: ver,
                    dev: self.writer.borrow().clone(),
                    body: body.to_vec(),
                    objs: objs.to_vec(),
                    pins: pins.to_vec(),
                };
                self.refs.borrow_mut().insert(tag.to_string(), r);
            }
            Ok(answer)
        }

        fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
            let mut refs = self.refs.borrow_mut();
            let cur = refs.get(tag).map(|r| r.ver);
            if cur.is_some_and(|v| v != expect) {
                return Err(SvcError::new("E_STALE", "changed"));
            }
            refs.remove(tag);
            Ok(())
        }

        fn missing(&self, ids: &[String]) -> Result<Vec<String>, SvcError> {
            let have = self.objs.borrow();
            let lacks = |id: &&String| !have.contains_key(*id);
            Ok(ids.iter().filter(lacks).cloned().collect())
        }

        fn put_obj(&self, id: &str, sealed: &[u8]) -> Result<(), SvcError> {
            let mut objs = self.objs.borrow_mut();
            objs.insert(id.to_string(), sealed.to_vec());
            Ok(())
        }

        fn get_obj(&self, id: &str) -> Result<Option<Vec<u8>>, SvcError> {
            Ok(self.objs.borrow().get(id).cloned())
        }

        fn put_pins(&self, ids: &[String]) -> Result<String, SvcError> {
            let have = self.objs.borrow();
            assert!(ids.iter().all(|id| have.contains_key(id)));
            let id = hex(&sha256(ids.join("\n").as_bytes()));
            self.pins.borrow_mut().insert(id.clone(), ids.to_vec());
            Ok(id)
        }

        fn listing(&self) -> Result<VaultListing, SvcError> {
            let entry = |r: &VaultRef| VaultEntry {
                tag: r.tag.clone(),
                ver: r.ver,
                at: r.at,
                dev: r.dev.clone(),
                bytes: r.body.len() as u64,
            };
            let refs = self.refs.borrow().values().map(entry).collect();
            Ok(VaultListing {
                epoch: "e1".to_string(),
                gen: 1,
                web: true,
                refs,
                machines: self.machines.clone(),
            })
        }

        fn usage(&self) -> Result<Value, SvcError> {
            Ok(json!({"vault": {"used": 0, "quota": 100}}))
        }
    }

    fn machine(id: &str, dev: &str) -> VaultMachine {
        VaultMachine {
            machine_id: id.to_string(),
            online: true,
            last_seen: 0,
            dev: dev.to_string(),
        }
    }

    /// A computer in memory: its terminals, its budget, the other computers' shelves, the events.
    struct Here {
        home: PathBuf,
        terms: RefCell<Vec<Term>>,
        budget: Cell<bool>,
        shelves: RefCell<BTreeMap<String, Vec<String>>>,
        events: RefCell<Vec<(String, Value)>>,
    }

    impl Env for Here {
        fn terms(&self) -> Vec<Term> {
            self.terms.borrow().clone()
        }

        fn home(&self) -> PathBuf {
            self.home.clone()
        }

        fn budget_ok(&self, _bytes: u64) -> bool {
            self.budget.get()
        }

        fn shelf_sids(&self, machine: &str) -> Option<Vec<String>> {
            let shelves = self.shelves.borrow();
            Some(shelves.get(machine).cloned().unwrap_or_default())
        }

        fn emit(&self, ev: &str, payload: Value) {
            self.events.borrow_mut().push((ev.to_string(), payload));
        }

        fn new_cwd(&self, cwd: &Path) {
            let p = json!({"cwd": display(cwd)});
            self.events.borrow_mut().push(("new_cwd".to_string(), p));
        }
    }

    /// One computer: a Core on a temp folder, its conversations and its terminals.
    struct Side {
        core: Arc<Core>,
        base: PathBuf,
        cl: Arc<Claude>,
        env: Here,
        me: &'static str,
        name: &'static str,
        dev: &'static str,
    }

    impl Side {
        fn new(test: &str, me: &'static str, name: &'static str, dev: &'static str) -> Side {
            let (core, base) = test_core(test);
            let cl = claude_of(&core);
            {
                let mut st = lock(&cl.st);
                st.me = me.to_string();
                st.state = "on";
            }
            let env = Here {
                home: base.join("home"),
                terms: RefCell::default(),
                budget: Cell::new(true),
                shelves: RefCell::default(),
                events: RefCell::default(),
            };
            Side {
                core,
                base,
                cl,
                env,
                me,
                name,
                dev,
            }
        }

        fn cx<'a>(&'a self, vault: &'a Fake) -> Ctx<'a> {
            Ctx {
                core: &self.core,
                cl: &self.cl,
                vault,
                env: &self.env,
                me: self.me,
                name: self.name,
                dev: self.dev,
                sent: Cell::new(0),
            }
        }

        fn cfg(&self) -> PathBuf {
            self.env.home.join(".claude")
        }

        /// Terminal `id` with conversation `sid` in `CWD`.
        fn runs(&self, id: &str, sid: &str, running: bool) -> Term {
            Term {
                id: id.to_string(),
                title: "Claude".to_string(),
                sid: sid.to_string(),
                running,
                cfg: Some(self.cfg()),
                cwd: CWD.to_string(),
                created_at: 1,
            }
        }

        fn set_terms(&self, terms: Vec<Term>) {
            *self.env.terms.borrow_mut() = terms;
        }

        fn shelf(&self, machine: &str, sid: &str) {
            let mut shelves = self.env.shelves.borrow_mut();
            shelves.insert(machine.to_string(), vec![sid.to_string()]);
        }

        fn heard(&self, ev: &str) -> bool {
            let events = self.env.events.borrow();
            events.iter().any(|(e, _)| e == ev)
        }
    }

    impl Drop for Side {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    /// `<cfg>/projects/-work-app/<sid>.jsonl`.
    fn tx_path(cfg: &Path, sid: &str) -> PathBuf {
        let dir = project_dir_name(CWD).unwrap();
        cfg.join("projects").join(dir).join(format!("{sid}.jsonl"))
    }

    /// A synthetic transcript line of `len` bytes (at least its head).
    fn line(n: u64, len: usize, cwd: &str) -> Vec<u8> {
        let head = format!("{{\"type\":\"user\",\"n\":{n},\"cwd\":\"{cwd}\",\"text\":\"");
        let mut v = head.into_bytes();
        let pad = len.saturating_sub(v.len() + 3);
        v.resize(v.len() + pad, b'x');
        v.extend_from_slice(b"\"}\n");
        v
    }

    fn lines(from: u64, to: u64, len: usize) -> Vec<u8> {
        (from..to).flat_map(|n| line(n, len, CWD)).collect()
    }

    fn cat(a: &[u8], b: &[u8]) -> Vec<u8> {
        [a, b].concat()
    }

    fn append(path: &Path, bytes: &[u8]) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        let mut opts = OpenOptions::new();
        let mut f = opts.create(true).append(true).open(path).unwrap();
        f.write_all(bytes).unwrap();
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn bytes_of(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    fn len_of(path: &Path) -> u64 {
        std::fs::metadata(path).map_or(0, |m| m.len())
    }

    fn at(base: Instant, secs: u64) -> Look {
        Look {
            now: base + Duration::from_secs(secs),
            ms: T0 + secs * 1000,
            flush: None,
        }
    }

    fn flushed(base: Instant, secs: u64, why: &'static str) -> Look {
        Look {
            flush: Some(why),
            ..at(base, secs)
        }
    }

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:064x}")).collect()
    }

    /// Computer `machine` takes conversation `sid` (as its take would) and runs it.
    fn taken_by(vault: &Fake, sid: &str, machine: &str, dev: &str) {
        let tag = vault.tag(&conv_label(sid));
        let got = read_ref(vault, &tag, sid).unwrap().unwrap();
        let mut body = got.body.unwrap();
        body.n += 1;
        body.holder.machine = machine.to_string();
        body.live = true;
        let sealed = seal_body(vault, &tag, &body).unwrap();
        vault.writes_as(dev);
        let put = put_sealed(vault, &tag, got.ver, &body, &sealed).unwrap();
        vault.writes_as(DEV_ME);
        assert!(put.is_ok());
    }

    /// The other computer runs conversation SID and uploads it; its transcript.
    fn other_runs(other: &Side, vault: &Fake, base: Instant) -> Vec<u8> {
        let data = lines(0, 400, 900);
        append(&tx_path(&other.cfg(), SID), &data);
        other.set_terms(vec![other.runs("t7", SID, true)]);
        vault.writes_as(DEV_OTHER);
        run_pass(&other.cx(vault), at(base, 0)).unwrap();
        vault.writes_as(DEV_ME);
        data
    }

    fn replaced(done: Installed) -> (PathBuf, u32) {
        match done {
            Installed::ReplacedTail { saved, lines } => (saved, lines),
            other => panic!("not a replaced tail: {other:?}"),
        }
    }

    #[test]
    fn project_folder_names_are_claudes() {
        let pc = project_dir_name(r"C:\Users\a\My App");
        assert_eq!(pc.as_deref(), Some("C--Users-a-My-App"));
        let mac = project_dir_name("/Users/a/TermPocket Projects/WINDOWS-PC/app");
        let want = "-Users-a-TermPocket-Projects-WINDOWS-PC-app";
        assert_eq!(mac.as_deref(), Some(want));
        let wide = project_dir_name("/tmp/caf\u{e9}/\u{1f600}");
        assert_eq!(wide.as_deref(), Some("-tmp-caf----"));
        let long = "a".repeat(200);
        assert_eq!(project_dir_name(&long).as_deref(), Some(long.as_str()));
        assert_eq!(project_dir_name(&"a".repeat(201)), None);
        assert_eq!(project_dir_name(""), None);
    }

    #[test]
    fn complete_chunks_never_change_and_a_snapshot_ends_at_a_line_end() {
        let me = Side::new("claude-chunks", TEST_MACHINE, "PC-1", DEV_ME);
        let path = tx_path(&me.cfg(), SID);
        let mut data = Vec::new();
        let mut n = 0;
        while data.len() < 3 * TX_CHUNK as usize + 70_000 {
            data.extend(line(n, 700, CWD));
            n += 1;
        }
        let complete = data.len();
        data.extend_from_slice(b"{\"type\":\"assist");
        write_file(&path, &data);
        let mut inc = Inc::default();
        let (tx, seen) = read_tx(&path, &mut inc).unwrap().unwrap();
        assert_eq!(seen, data.len() as u64);
        assert_eq!(tx.size, complete as u64);
        assert_eq!(tx.sha256, hex(&sha256(&data[..complete])));
        assert_eq!(tx.lines, n);
        assert_eq!((tx.chunks.len(), tx.subs.len()), (3, 2));
        assert!(tx.tail.ends_with('\n'));
        assert!(tx.tail.len() < TX_SUB as usize);
        assert!(valid_tx(&tx));
        data.extend_from_slice(b"\"}\n");
        while data.len() < 4 * TX_CHUNK as usize + 5000 {
            data.extend(line(n, 900, CWD));
            n += 1;
        }
        write_file(&path, &data);
        let (grown, _) = read_tx(&path, &mut inc).unwrap().unwrap();
        assert!(grown.chunks.starts_with(&tx.chunks));
        assert_eq!(grown.chunks.len(), 4);
        assert_eq!(grown.size, data.len() as u64);
        let (again, _) = read_tx(&path, &mut Inc::default()).unwrap().unwrap();
        assert_eq!(again, grown);
    }

    #[test]
    fn an_hour_of_appends_uploads_each_byte_at_most_twice() {
        let me = Side::new("claude-churn", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        let worktree = format!("{CWD}/.claude/worktrees/w1");
        for i in 0..1800 {
            let cwd = if i < 900 { CWD } else { worktree.as_str() };
            let len = 200 + (i as usize * 37) % 1800;
            append(&path, &line(i, len, cwd));
            run_pass(&cx, at(base, i * 2)).unwrap();
        }
        run_pass(&cx, flushed(base, 3600, "quit")).unwrap();
        let data = bytes_of(&path);
        let size = data.len() as u64;
        let body = vault.body(SID);
        assert_eq!((body.tx.size, body.live), (size, false));
        assert_eq!(body.closed.map(|c| c.why).as_deref(), Some("quit"));
        assert_eq!(body.tx.sha256, hex(&sha256(&data)));
        assert_eq!(body.last_cwd.as_deref(), Some(worktree.as_str()));
        assert_eq!(body.cwd, CWD);
        // only complete chunks and sub-chunks became objects, each byte at most twice
        let lens = vault.lens.borrow();
        let mut total = 0;
        for id in vault.objs.borrow().keys() {
            let len = lens[id];
            assert!(len == TX_CHUNK || len == TX_SUB, "{len} bytes");
            total += len;
        }
        assert!(total <= 2 * size + 65_536, "{total} for {size}");
        // every put was a compare-and-set on the version before it
        let tag = vault.tag(&conv_label(SID));
        let puts = vault.puts_of(&tag);
        assert!(puts.len() > 50);
        let mut ver = 0;
        for (_, expect, answer) in puts {
            assert_eq!(expect, ver);
            ver = answer.unwrap();
        }
        assert_eq!(last_cwds(&me.core), [PathBuf::from(worktree)]);
        assert!(me.heard("new_cwd"), "a new folder is looked at (C6.1)");
        // the other computer's download is the same transcript
        let target = me.base.join("other").join(format!("{SID}.jsonl"));
        let f = fetch_in(&cx, SID, &target, at(base, 3601)).unwrap();
        assert_eq!(bytes_of(&f.tmp), data);
        assert_eq!(f.size, size);
        assert_eq!(f.conv.holder.0, TEST_MACHINE);
        assert!(f.conv.trusted && !f.conv.live);
        let events = me.env.events.borrow();
        let done = events.iter().rev().find(|(ev, _)| ev == PROGRESS_EV);
        assert_eq!(done.map(|(_, p)| p["done"].clone()), Some(json!(size)));
    }

    #[test]
    fn a_body_over_60_kib_sends_its_tail_as_a_sub_chunk() {
        let vault = Fake {
            plain: true,
            ..Fake::new()
        };
        let tag = vault.tag(&conv_label(SID));
        let tail = "y".repeat(32_000);
        let file = |i: usize| FileRec {
            rel: format!("subagents/agent-{i:04}-0123456789abcdef.jsonl"),
            size: 2,
            sha256: "a".repeat(64),
            chunks: vec![(format!("tx:{}", "b".repeat(64)), 1); 2],
        };
        let body = |files: usize| Body {
            tx: Tx {
                size: 32_000,
                tail: tail.clone(),
                ..Tx::default()
            },
            files: (0..files).map(file).collect(),
            ..Body::default()
        };
        let mut fits = body(128);
        let sealed = fit(&vault, &tag, &mut fits).unwrap();
        assert!(sealed.len() <= syncfmt::VAULT_BODY_MAX);
        assert!(fits.tx.tail.is_empty());
        let sub = (piece_name(tail.as_bytes()), 32_000);
        assert_eq!(fits.tx.subs, [sub]);
        assert_eq!((fits.files.len(), fits.skipped.len()), (128, 0));
        // still over 64 KiB: the last session files are left out
        let mut over = body(256);
        let sealed = fit(&vault, &tag, &mut over).unwrap();
        assert!(sealed.len() <= syncfmt::VAULT_BODY_MAX);
        assert!(over.files.len() < 256);
        assert_eq!(over.files.len() + over.skipped.len(), 256);
        assert!(over.skipped.iter().all(|s| s.why == "room"));
    }

    #[test]
    fn over_256_objects_the_first_go_in_pin_sets() {
        let (sets, objs) = split_pins(ids(256)).unwrap();
        assert_eq!((sets.len(), objs.len()), (0, 256));
        let (sets, objs) = split_pins(ids(300)).unwrap();
        assert_eq!((sets.len(), objs.len()), (1, 236));
        assert_eq!(sets[0], ids(64));
        let (sets, objs) = split_pins(ids(1216)).unwrap();
        assert_eq!((sets.len(), objs.len()), (15, 256));
        assert!(split_pins(ids(1217)).is_none());
        // a put with 300 objects: 236 ids in the ref, 64 in one pin set
        let vault = Fake::new();
        let piece = |i: u32| (format!("tx:{i:064x}"), TX_CHUNK);
        let chunks = (0..300).map(piece).collect();
        let body = Body {
            tx: Tx {
                chunks,
                ..Tx::default()
            },
            ..Body::default()
        };
        for need in needs_of(&vault, &body) {
            vault.objs.borrow_mut().insert(need.id, vec![0]);
        }
        let tag = vault.tag(&conv_label(SID));
        let put = put_sealed(&vault, &tag, 0, &body, b"body").unwrap();
        let stored = vault.refs.borrow()[&tag].clone();
        assert_eq!(Ok(stored.ver), put);
        assert_eq!((stored.objs.len(), stored.pins.len()), (236, 1));
        let needs = needs_of(&vault, &body);
        let first: Vec<String> = needs.into_iter().take(64).map(|n| n.id).collect();
        assert_eq!(vault.pins.borrow()[&stored.pins[0]], first);
    }

    #[test]
    fn another_holder_stops_the_uploads_until_it_hands_back() {
        let me = Side::new("claude-elsewhere", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 10, 500));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        taken_by(&vault, SID, OTHER, DEV_OTHER);
        let tag = vault.tag(&conv_label(SID));
        let before = vault.puts_of(&tag).len();
        for i in 1..20 {
            append(&path, &line(10 + i, 500, CWD));
            run_pass(&cx, at(base, i * 10)).unwrap();
        }
        // one put on the old version, then none
        let puts = vault.puts_of(&tag);
        assert_eq!(puts.len(), before + 1);
        assert!(puts[before].2.is_err());
        assert_eq!(vault.body(SID).holder.machine, OTHER);
        assert!(lock(&me.cl.st).tracks[SID].elsewhere);
        assert!(me.heard(CHANGED_EV));
        // back here: the uploads go on
        taken_by(&vault, SID, TEST_MACHINE, DEV_ME);
        for i in 20..30 {
            run_pass(&cx, at(base, i * 10)).unwrap();
        }
        let size = len_of(&path);
        let body = vault.body(SID);
        assert_eq!(body.tx.size, size);
        assert_eq!(body.holder.machine, TEST_MACHINE);
    }

    #[test]
    fn a_stale_cache_at_start_reads_the_ref_before_the_first_put() {
        let me = Side::new("claude-stale", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 10, 500));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        let stale = serde_json::to_vec(&lock(&me.cl.st).file).unwrap();
        append(&path, &lines(10, 20, 500));
        run_pass(&cx, at(base, 10)).unwrap();
        run_pass(&cx, at(base, 20)).unwrap();
        let tag = vault.tag(&conv_label(SID));
        let ver = vault.refs.borrow()[&tag].ver;
        assert_eq!(vault.puts_of(&tag).len(), 2);
        // a start with the cache from before the last put
        let restart = || {
            atomic_write(&cache_path(&me.core), &stale).unwrap();
            let mut st = lock(&me.cl.st);
            *st = State {
                me: TEST_MACHINE.to_string(),
                state: "on",
                ..State::default()
            };
            load(&me.core, &mut st);
            vault.gets.set(0);
        };
        restart();
        run_pass(&cx, at(base, 600)).unwrap();
        let puts = vault.puts_of(&tag);
        assert_eq!(puts.len(), 3);
        assert_eq!(puts[2].1, ver);
        assert!(puts[2].2.is_ok());
        assert!(vault.gets.get() > 0);
        // a start after another computer took it: no put at all
        taken_by(&vault, SID, OTHER, DEV_OTHER);
        restart();
        append(&path, &lines(20, 30, 500));
        run_pass(&cx, at(base, 700)).unwrap();
        run_pass(&cx, at(base, 760)).unwrap();
        assert_eq!(vault.puts_of(&tag).len(), 4);
        assert_eq!(vault.body(SID).holder.machine, OTHER);
        assert!(lock(&me.cl.st).tracks[SID].elsewhere);
    }

    #[test]
    fn a_live_conversation_beats_every_five_minutes_and_ends_live_false() {
        let me = Side::new("claude-beat", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        append(&tx_path(&me.cfg(), SID), &lines(0, 5, 300));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        let tag = vault.tag(&conv_label(SID));
        let count = || vault.puts_of(&tag).len();
        run_pass(&cx, at(base, 0)).unwrap();
        assert_eq!(count(), 1);
        run_pass(&cx, at(base, 100)).unwrap();
        run_pass(&cx, at(base, 299)).unwrap();
        assert_eq!(count(), 1);
        run_pass(&cx, at(base, 300)).unwrap();
        assert_eq!(count(), 2);
        let beat = vault.body(SID);
        assert_eq!((beat.beat, beat.live), (T0 + 300_000, true));
        // Claude exits: live:false at the next look, then nothing more
        me.set_terms(vec![me.runs("t1", SID, false)]);
        run_pass(&cx, at(base, 310)).unwrap();
        assert!(!vault.body(SID).live);
        run_pass(&cx, at(base, 320)).unwrap();
        assert_eq!(count(), 3);
        // the quit flush says why
        run_pass(&cx, flushed(base, 330, "quit")).unwrap();
        let quit = vault.body(SID);
        assert_eq!(quit.closed.map(|c| c.why).as_deref(), Some("quit"));
        // a sleep keeps a running Claude live; a hand-over is not a close
        let t = Track {
            running: true,
            ..Track::default()
        };
        assert!(live_of(&t, Some("sleep")));
        assert!(!live_of(&t, Some("exit")));
        assert_eq!(closed_for(Some("give")), None);
    }

    #[test]
    fn forty_conversations_in_a_row_keep_at_most_32_refs() {
        let me = Side::new("claude-forty", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let base = Instant::now();
        let sid = |i: u64| format!("0123abcd-0000-4000-8000-{i:012x}");
        for i in 0..40 {
            append(&tx_path(&me.cfg(), &sid(i)), &line(i, 300, CWD));
            me.set_terms(vec![me.runs("t1", &sid(i), true)]);
            run_pass(&cx, at(base, i * 20)).unwrap();
            run_pass(&cx, at(base, i * 20 + 10)).unwrap();
            assert!(lock(&me.cl.st).file.created.len() <= CREATED_MAX);
        }
        assert_eq!(lock(&me.cl.st).file.created.len(), CREATED_MAX);
        let refs = vault.refs.borrow();
        assert_eq!(refs.len(), CREATED_MAX);
        for i in 0..40 {
            let tag = vault.tag(&conv_label(&sid(i)));
            assert_eq!(refs.contains_key(&tag), i >= 8, "conversation {i}");
        }
    }

    #[test]
    fn no_conversation_ref_is_created_at_208_counted_refs() {
        let me = Side::new("claude-cap", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let mine = |i: u32| VaultRef {
            tag: format!("{i:032x}"),
            ver: 1,
            at: 1,
            dev: DEV_ME.to_string(),
            body: Vec::new(),
            objs: Vec::new(),
            pins: Vec::new(),
        };
        for i in 0..208 {
            let r = mine(i);
            vault.refs.borrow_mut().insert(r.tag.clone(), r);
        }
        append(&tx_path(&me.cfg(), SID), &lines(0, 5, 300));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        let tag = vault.tag(&conv_label(SID));
        assert!(vault.puts_of(&tag).is_empty());
        let status = status_value(&lock(&me.cl.st), T0);
        assert_eq!(status["problems"][0]["text"], TOO_MANY);
        // one fewer: the conversation is carried
        let first = mine(0).tag;
        vault.refs.borrow_mut().remove(&first);
        run_pass(&cx, at(base, 70)).unwrap();
        assert_eq!(vault.puts_of(&tag).len(), 1);
        assert!(lock(&me.cl.st).problems.is_empty());
    }

    #[test]
    fn a_ref_no_terminal_carries_is_deleted_a_day_later() {
        let me = Side::new("claude-prune", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        for sid in [SID, SID2] {
            append(&tx_path(&me.cfg(), sid), &lines(0, 5, 300));
        }
        me.set_terms(vec![me.runs("t1", SID, true), me.runs("t2", SID2, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        // both terminals close; the other computer's shelf still has SID
        me.set_terms(Vec::new());
        me.shelf(OTHER, SID);
        let day = 86_400;
        run_pass(&cx, at(base, 10)).unwrap();
        run_pass(&cx, at(base, 700)).unwrap();
        run_pass(&cx, at(base, 700 + day - 400)).unwrap();
        let tag2 = vault.tag(&conv_label(SID2));
        assert!(vault.refs.borrow().contains_key(&tag2));
        run_pass(&cx, at(base, 1400 + day)).unwrap();
        assert!(!vault.refs.borrow().contains_key(&tag2));
        let tag = vault.tag(&conv_label(SID));
        assert!(vault.refs.borrow().contains_key(&tag));
        assert!(!lock(&me.cl.st).file.convs.contains_key(SID2));
    }

    #[test]
    fn install_rules_busy_write_append_tail_and_diverged() {
        let me = Side::new("claude-install", TEST_MACHINE, "PC-1", DEV_ME);
        let target = tx_path(&me.cfg(), SID);
        let tmp = with_suffix(&target, ".tp-tmp");
        let files = with_suffix(&target, ".tp-files");
        let setup = Setup {
            sid: SID.to_string(),
            home: me.env.home.clone(),
            env_cfg: None,
            running: false,
        };
        let fetched = |bytes: &[u8]| {
            write_file(&tmp, bytes);
            let conv = Conv {
                holder: (OTHER.to_string(), "MACBOOK".to_string()),
                ..Conv::default()
            };
            Fetched {
                tmp: tmp.clone(),
                size: bytes.len() as u64,
                sha: hex(&sha256(bytes)),
                conv,
            }
        };
        let place = |f: &Fetched| install_in(&me.core, &me.cl, f, &target, &setup);
        let a = lines(0, 4, 200);
        let ab = cat(&a, &lines(4, 6, 200));
        // (b) missing: written, with the session folder
        write_file(&files.join("subagents").join("agent-1.jsonl"), b"{}\n");
        assert_eq!(place(&fetched(&a)).unwrap(), Installed::Written);
        assert_eq!(bytes_of(&target), a);
        let session = target.with_file_name(SID).join("subagents");
        assert!(session.join("agent-1.jsonl").is_file());
        assert!(!files.exists());
        let written = lock(&me.cl.st).file.convs[SID].written.clone();
        assert_eq!(written.map(|w| w.size), Some(a.len() as u64));
        // (c) the local file is a prefix: appended; the incoming one is: kept
        assert_eq!(place(&fetched(&ab)).unwrap(), Installed::Appended);
        assert_eq!(place(&fetched(&a)).unwrap(), Installed::Appended);
        assert_eq!(bytes_of(&target), ab);
        assert!(!tmp.exists());
        // (c′) Continue: the lines after the last install never reached the server
        let local = cat(&ab, &lines(6, 9, 200));
        write_file(&target, &local);
        let ac = cat(&a, &lines(9, 10, 400));
        let (saved, n) = replaced(place(&fetched(&ac)).unwrap());
        assert_eq!(n, 5);
        assert_eq!(bytes_of(&saved), local);
        assert_eq!(bytes_of(&target), ac);
        // (c′) Take back: the lines after this computer's last upload
        let acd = cat(&ac, &lines(10, 12, 300));
        let mark = Mark {
            size: acd.len() as u64,
            sha: hex(&sha256(&acd)),
        };
        {
            let mut st = lock(&me.cl.st);
            let rec = st.file.convs.entry(SID.to_string()).or_default();
            rec.uploaded = Some(mark);
        }
        write_file(&target, &cat(&acd, &lines(12, 13, 300)));
        let acdf = cat(&acd, &lines(13, 14, 500));
        let (saved, n) = replaced(place(&fetched(&acdf)).unwrap());
        assert_eq!(n, 1);
        assert_eq!(bytes_of(&target), acdf);
        assert!(saved.starts_with(syncstore::sync_dir(&me.core)));
        // (d) diverged: the local file stays, the incoming one is saved
        let other = lines(20, 22, 250);
        let e = place(&fetched(&other)).unwrap_err();
        assert_eq!(e.code, "E_TX_DIVERGED");
        let saved = PathBuf::from(e.data.unwrap()["saved"].as_str().unwrap());
        assert_eq!(bytes_of(&saved), other);
        assert_eq!(bytes_of(&target), acdf);
        let name = saved.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(OTHER));
        // (a) busy: a TermPocket terminal runs it, or a Claude session file names it
        let busy = Setup {
            sid: SID.to_string(),
            home: me.env.home.clone(),
            env_cfg: None,
            running: true,
        };
        let e = install_in(&me.core, &me.cl, &fetched(&a), &target, &busy).unwrap_err();
        assert_eq!(e.code, "E_TX_BUSY");
        let sessions = me.cfg().join("sessions");
        let live = json!({"pid": std::process::id(), "sessionId": SID}).to_string();
        write_file(&sessions.join("4242.json"), live.as_bytes());
        let dead = json!({"pid": 0, "sessionId": SID2}).to_string();
        write_file(&sessions.join("0.json"), dead.as_bytes());
        let e = place(&fetched(&a)).unwrap_err();
        assert_eq!((e.code, e.message.as_str()), ("E_TX_BUSY", BUSY));
        assert!(sessions_busy(&[me.cfg()], SID));
        assert!(!sessions_busy(&[me.cfg()], SID2));
        assert_eq!(bytes_of(&target), acdf);
    }

    #[test]
    fn the_last_cwd_is_the_last_line_that_has_one() {
        let text = concat!(
            "{\"cwd\":\"/w\"}\n",
            "{\"cwd\":\"/w/.claude/worktrees/x\",\"type\":\"user\"}\n",
            "{\"type\":\"summary\"}\n",
            "{\"cwd\":\"/partial",
        );
        let cwd = last_cwd_of(text.as_bytes());
        assert_eq!(cwd.as_deref(), Some("/w/.claude/worktrees/x"));
        assert_eq!(last_cwd_of(b"{\"type\":\"x\"}\n"), None);
        // only the last 64 KiB are read
        let me = Side::new("claude-cwd", TEST_MACHINE, "PC-1", DEV_ME);
        let path = me.base.join("t.jsonl");
        let mut data = b"{\"cwd\":\"/early\"}\n".to_vec();
        data.extend("{\"type\":\"progress\"}\n".repeat(4000).into_bytes());
        write_file(&path, &data);
        assert_eq!(read_last_cwd(&path), None);
        append(&path, &line(1, 100, "/late"));
        assert_eq!(read_last_cwd(&path).as_deref(), Some("/late"));
    }

    #[test]
    fn over_the_daily_budget_only_the_inline_tail_goes() {
        let me = Side::new("claude-budget", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        let mut n = 0;
        let mut grow = |to: u64| {
            while len_of(&path) < to {
                append(&path, &line(n, 1000, CWD));
                n += 1;
            }
        };
        grow(TX_CHUNK + 2 * TX_SUB + 100);
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        assert_eq!(vault.objs.borrow().len(), 3);
        // the next sub-chunk would be a new object: only the inline tail grows
        me.env.budget.set(false);
        grow(TX_CHUNK + 3 * TX_SUB + 20_000);
        run_pass(&cx, at(base, 40)).unwrap();
        run_pass(&cx, at(base, 50)).unwrap();
        let size = len_of(&path);
        let body = vault.body(SID);
        assert_eq!(vault.objs.borrow().len(), 3);
        assert_eq!(body.tx.subs.len(), 2);
        assert!(body.tx.size < size && valid_tx(&body.tx));
        assert!(body.tx.size >= TX_CHUNK + 3 * TX_SUB - 1000);
        let status = status_value(&lock(&me.cl.st), T0 + 50_000);
        assert_eq!(status["state"], "budget");
        assert_eq!(status["problems"][0]["text"], BUDGET);
        // the budget allows it again: all of it goes
        me.env.budget.set(true);
        run_pass(&cx, at(base, 90)).unwrap();
        let body = vault.body(SID);
        assert_eq!((body.tx.size, body.tx.subs.len()), (size, 3));
        assert_eq!(vault.objs.borrow().len(), 4);
    }

    #[test]
    fn over_the_budget_a_quit_still_ends_the_lease() {
        let me = Side::new("claude-budget-quit", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 300, 1000));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        let first = vault.body(SID);
        assert!(first.live);
        let objs = vault.objs.borrow().len();
        // over the budget, and the growth completes a chunk (no inline tail can carry it)
        me.env.budget.set(false);
        append(&path, &lines(300, 600, 1000));
        // quit: live:false and closed all the same; the transcript stays as it was
        run_pass(&cx, flushed(base, 40, "quit")).unwrap();
        let body = vault.body(SID);
        assert!(!body.live);
        assert_eq!(body.closed.map(|c| c.why).as_deref(), Some("quit"));
        assert_eq!(body.holder.machine, TEST_MACHINE);
        assert_eq!(
            (body.tx.size, body.tx.sha256),
            (first.tx.size, first.tx.sha256)
        );
        assert_eq!(vault.objs.borrow().len(), objs);
        let status = status_value(&lock(&me.cl.st), T0 + 40_000);
        assert_eq!(status["state"], "budget");
        // the budget allows it again: the growth goes
        me.env.budget.set(true);
        run_pass(&cx, flushed(base, 50, "quit")).unwrap();
        assert_eq!(vault.body(SID).tx.size, len_of(&path));
    }

    /// R2C4: over the budget, a hand-over whose last lines cannot go up writes no live:false and
    /// is not handed over (its answer is keep).
    #[test]
    fn over_the_budget_a_hand_over_keeps_the_conversation() {
        let me = Side::new("claude-budget-give", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 300, 1000));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        me.env.budget.set(false);
        append(&path, &lines(300, 600, 1000));
        let err = give_up(&cx, SID, at(base, 40)).unwrap_err();
        assert_eq!(err.code, "E_BUDGET");
        assert!(vault.body(SID).live, "no live:false for a stale copy");
        assert!(!held(&cx, SID, at(base, 41).now));
        // the budget allows it again: handed over with its last lines
        me.env.budget.set(true);
        give_up(&cx, SID, at(base, 50)).unwrap();
        let body = vault.body(SID);
        assert!(!body.live);
        assert_eq!(body.tx.size, len_of(&path));
    }

    /// R3C1: over the budget, growth within the chunk but past the inline tail is not handed
    /// over in part (no live:false on a cut tail), and the look before `/exit` says so.
    #[test]
    fn over_the_budget_a_hand_over_needs_every_line_in_the_tail() {
        let me = Side::new("claude-budget-cut", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 300, 1000));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        me.env.budget.set(false);
        // a few lines: they fit the inline tail with room for `/exit`
        append(&path, &lines(300, 305, 1000));
        assert!(can_give_in(&cx, SID, flushed(base, 20, "give")));
        // past the inline tail
        append(&path, &lines(305, 330, 1000));
        assert!(!can_give_in(&cx, SID, flushed(base, 30, "give")));
        assert!(
            lock(&me.cl.st).tracks.contains_key(SID),
            "the track is put back"
        );
        let err = give_up(&cx, SID, at(base, 40)).unwrap_err();
        assert_eq!(err.code, "E_BUDGET");
        let body = vault.body(SID);
        assert!(body.live, "no live:false for a cut tail");
        assert_eq!(body.tx.size, 300_000);
        // the budget allows it again: all of it can go
        me.env.budget.set(true);
        assert!(can_give_in(&cx, SID, flushed(base, 50, "give")));
    }

    /// R3C2: over the budget, a hand-over whose growth the inline tail carries is handed over,
    /// though the new session file stays back (the snapshot size is not the file's).
    #[test]
    fn over_the_budget_a_hand_over_goes_in_the_inline_tail() {
        let me = Side::new("claude-budget-tail", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 300, 1000));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        me.env.budget.set(false);
        append(&path, &lines(300, 310, 1000));
        // a settled session file: a new object, which the budget does not allow
        let extra = session_dir(&path, SID)
            .join("subagents")
            .join("agent-1.jsonl");
        write_file(&extra, b"{\"n\":1}\n");
        let old = std::time::UNIX_EPOCH + Duration::from_millis(T0 - 120_000);
        let f = OpenOptions::new().write(true).open(&extra).unwrap();
        f.set_modified(old).unwrap();
        drop(f);
        assert!(can_give_in(&cx, SID, flushed(base, 30, "give")));
        give_up(&cx, SID, at(base, 40)).unwrap();
        let body = vault.body(SID);
        assert!(!body.live);
        assert_eq!(body.tx.size, len_of(&path));
        assert!(body.files.is_empty());
        assert!(held(&cx, SID, at(base, 41).now));
    }

    /// R2C2: a flush sends no first upload (there is no time for it): it waits for the next pass.
    #[test]
    fn a_flush_sends_no_first_upload() {
        let me = Side::new("claude-flush-first", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 300, 1000));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        run_pass(&cx, flushed(base, 0, "quit")).unwrap();
        assert!(vault.objs.borrow().is_empty());
        let tag = vault.tag(&conv_label(SID));
        assert!(!vault.refs.borrow().contains_key(&tag));
        run_pass(&cx, at(base, 10)).unwrap();
        assert_eq!(vault.body(SID).tx.size, len_of(&path));
    }

    #[test]
    fn a_flush_or_a_take_waiting_for_the_gate_stops_the_pass() {
        let me = Side::new("claude-preempt", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        let path = tx_path(&me.cfg(), SID);
        append(&path, &lines(0, 400, 900));
        me.set_terms(vec![me.runs("t1", SID, true)]);
        let base = Instant::now();
        // something waits for the gate: the worker's pass puts nothing, and goes on next time
        let flag = Arc::clone(&me.cl.cancel);
        flag.store(true, Ordering::SeqCst);
        syncpace::with_cancel(Arc::clone(&flag), || run_pass(&cx, at(base, 0))).unwrap();
        assert!(vault.objs.borrow().is_empty());
        assert!(vault.refs.borrow().is_empty());
        flag.store(false, Ordering::SeqCst);
        syncpace::with_cancel(Arc::clone(&flag), || run_pass(&cx, at(base, 5))).unwrap();
        assert_eq!(vault.body(SID).tx.size, len_of(&path));
        // a flush, take or install raises the flag while it waits, and lowers it once it is in
        let cl = Arc::clone(&me.cl);
        let gate = lock(&me.cl.gate);
        std::thread::scope(|s| {
            let waiter = s.spawn(move || {
                let _in = gate_now(&cl);
            });
            let raised = (0..500).any(|_| {
                std::thread::sleep(Duration::from_millis(10));
                flag.load(Ordering::SeqCst)
            });
            assert!(raised, "the pass is told to stop");
            drop(gate);
            waiter.join().unwrap();
        });
        assert!(!flag.load(Ordering::SeqCst));
        assert_eq!(lock(&me.cl.st).gate_waiting, 0);
    }

    #[test]
    fn a_look_sends_at_most_4_mib_in_all() {
        let me = Side::new("claude-send-max", TEST_MACHINE, "PC-1", DEV_ME);
        let vault = Fake::new();
        let cx = me.cx(&vault);
        // two first uploads of about 3 MiB each (12 chunks and one sub-chunk)
        append(&tx_path(&me.cfg(), SID), &lines(0, 3200, 1000));
        append(&tx_path(&me.cfg(), SID2), &lines(10_000, 13_200, 1000));
        me.set_terms(vec![me.runs("t1", SID, true), me.runs("t2", SID2, true)]);
        let base = Instant::now();
        run_pass(&cx, at(base, 0)).unwrap();
        // the first one all, the second one up to 4 MiB in all: its ref waits
        let has_ref = |sid: &str| {
            let tag = vault.tag(&conv_label(sid));
            vault.refs.borrow().contains_key(&tag)
        };
        assert!(has_ref(SID) != has_ref(SID2), "one of the two");
        assert_eq!(vault.objs.borrow().len(), 13 + 4);
        run_pass(&cx, at(base, 5)).unwrap();
        assert!(has_ref(SID) && has_ref(SID2));
        assert_eq!(vault.objs.borrow().len(), 26);
    }

    #[test]
    fn fetch_take_and_release_are_compare_and_set() {
        let vault = Fake::new();
        let other = Side::new("claude-take-b", OTHER, "MACBOOK", DEV_OTHER);
        let me = Side::new("claude-take-a", TEST_MACHINE, "PC-1", DEV_ME);
        let base = Instant::now();
        let data = other_runs(&other, &vault, base);
        let cx = me.cx(&vault);
        let conv = read_conv(&cx, SID, at(base, 10)).unwrap().unwrap();
        assert_eq!(conv.holder.0, OTHER);
        assert_eq!(conv.size, data.len() as u64);
        assert!(conv.trusted && conv.live);
        assert!(running_elsewhere(&conv, T0 + 10_000));
        assert!(!running_elsewhere(&conv, T0 + 13 * 60_000));
        // fetch: the transcript, checked, next to the target
        let target = tx_path(&me.cfg(), SID);
        let f = fetch_in(&cx, SID, &target, at(base, 20)).unwrap();
        assert_eq!(bytes_of(&f.tmp), data);
        // take: this computer holds it, n + 1, prev = the other computer
        let taken = take_in(&cx, SID, &conv, "t1", at(base, 30)).unwrap();
        assert_eq!(taken.holder.0, TEST_MACHINE);
        assert!(!taken.live);
        let body = vault.body(SID);
        assert_eq!((body.n, body.term.as_str()), (2, "t1"));
        assert_eq!(body.prev.map(|p| p.machine).as_deref(), Some(OTHER));
        assert!(held(&cx, SID, at(base, 31).now));
        // release: the body from before the take is back
        release_in(&cx, SID, &conv, at(base, 40)).unwrap();
        let body = vault.body(SID);
        assert_eq!(body.holder.machine, OTHER);
        assert_eq!(body.term, "t7");
        assert!(body.live && body.n == 3);
        let ocx = other.cx(&vault);
        let back = read_conv(&ocx, SID, at(base, 50)).unwrap();
        assert!(back.unwrap().trusted);
        // a third computer took it meanwhile: E_LEASE
        taken_by(&vault, SID, THIRD, DEV_THIRD);
        let e = take_in(&cx, SID, &conv, "t1", at(base, 60)).unwrap_err();
        assert_eq!(e.code, "E_LEASE");
        assert_eq!(e.data.unwrap()["holder"], THIRD);
    }

    #[test]
    fn a_take_that_keeps_this_version_uploads_and_a_dropped_fetch_leaves_nothing() {
        let vault = Fake::new();
        let other = Side::new("claude-unhold-b", OTHER, "MACBOOK", DEV_OTHER);
        let me = Side::new("claude-unhold-a", TEST_MACHINE, "PC-1", DEV_ME);
        let base = Instant::now();
        other_runs(&other, &vault, base);
        let cx = me.cx(&vault);
        let conv = read_conv(&cx, SID, at(base, 10)).unwrap().unwrap();
        let target = tx_path(&me.cfg(), SID);
        let f = fetch_in(&cx, SID, &target, at(base, 20)).unwrap();
        let files = with_suffix(&target, ".tp-files");
        write_file(&files.join("subagents").join("a.jsonl"), b"{}\n");
        // the take holds the uploads until the install; keeping this computer's version (no
        // install) lets them go at once
        take_in(&cx, SID, &conv, "t1", at(base, 30)).unwrap();
        assert!(held(&cx, SID, at(base, 31).now));
        unhold(&me.core, SID);
        assert!(!held(&cx, SID, at(base, 31).now));
        // a fetch that is not installed: its download and files go
        assert!(f.tmp.is_file());
        assert!(lock(&me.cl.st).fetched.contains_key(&f.tmp));
        discard(&me.core, &f, &target);
        assert!(!f.tmp.exists() && !files.exists());
        assert!(!lock(&me.cl.st).fetched.contains_key(&f.tmp));
        assert!(!target.exists(), "nothing installed");
    }

    #[test]
    fn a_hand_over_request_is_answered_and_removed() {
        let vault = Fake::new();
        let other = Side::new("claude-ask-b", OTHER, "MACBOOK", DEV_OTHER);
        let me = Side::new("claude-ask-a", TEST_MACHINE, "PC-1", DEV_ME);
        let base = Instant::now();
        other_runs(&other, &vault, base);
        let (cx, ocx) = (me.cx(&vault), other.cx(&vault));
        ask_in(&cx, OTHER, SID, at(base, 10)).unwrap();
        let req = vault.tag(&req_label(SID));
        let push = json!({"op": "sync.vault", "tag": req, "ver": 1});
        on_vault(&other.core, &push);
        poll_requests(&ocx, at(base, 20)).unwrap();
        let asked = lock(&other.cl.st).requests.get(SID).cloned();
        assert_eq!(asked.map(|r| r.machine).as_deref(), Some(TEST_MACHINE));
        assert!(other.heard(CHANGED_EV));
        // the holder gives it: live:false first, then the answer
        vault.writes_as(DEV_OTHER);
        answer_in(&ocx, SID, true, at(base, 30)).unwrap();
        vault.writes_as(DEV_ME);
        let body = vault.body(SID);
        assert!(!body.live && body.holder.machine == OTHER);
        assert!(held(&ocx, SID, at(base, 31).now));
        // the asker sees the answer and deletes the request
        poll_asks(&cx, at(base, 40)).unwrap();
        assert!(!vault.refs.borrow().contains_key(&req));
        let answer = lock(&me.cl.st).asks[SID].answer.clone();
        assert_eq!(answer.map(|a| a.0).as_deref(), Some("give"));
        // a push of a new version: the ref is read again before the next put
        let conv = vault.tag(&conv_label(SID));
        on_vault(&other.core, &json!({"tag": conv, "ver": 99}));
        assert!(lock(&other.cl.st).stale.contains(SID));
    }

    #[test]
    fn terminals_with_a_conversation_come_from_the_pty_list() {
        let claude = json!({"sessionId": SID, "running": true, "cwd": "/a/wt", "configDir": "/c"});
        let list = json!([
            {"id": "t1", "programTitle": "claude", "createdAt": 5, "claude": claude},
            {"id": "t2", "exited": true, "claude": {"sessionId": SID}},
            {"id": "t3", "exited": true, "dormant": {}, "titleSet": true, "title": "Mine",
                "cwdNow": "/b", "claude": {"sessionId": SID2, "running": true}},
            {"id": "t4", "claude": {"sessionId": "../x"}},
            {"id": "t5"}
        ]);
        let terms = terms_of(&list);
        assert_eq!(terms.len(), 2);
        let (live, dormant) = (&terms[0], &terms[1]);
        assert_eq!(live.title, "claude");
        assert_eq!(live.cwd, "/a/wt");
        assert!(live.running);
        assert_eq!(live.cfg, Some(PathBuf::from("/c")));
        assert_eq!(dormant.sid, SID2);
        assert_eq!(dormant.title, "Mine");
        assert_eq!(dormant.cwd, "/b");
        assert!(!dormant.running);
        let shelf = json!({"terms": [{"claude": {"sessionId": SID}}, {"claude": {}}, {}]});
        assert_eq!(shelf_sids_of(&shelf), [SID]);
    }

    #[test]
    fn the_state_says_full_or_budget_and_relay_errors_wait() {
        let mut st = State {
            state: "on",
            ..State::default()
        };
        assert_eq!(status_value(&st, T0)["state"], "on");
        st.full = true;
        assert_eq!(status_value(&st, T0)["state"], "full");
        st.full = false;
        st.budget_day = Some(T0 / DAY_MS);
        let p = Problem {
            kind: "budget",
            text: BUDGET.to_string(),
            at: T0,
        };
        st.problems.insert("budget".to_string(), p);
        let today = status_value(&st, T0);
        assert_eq!(today["state"], "budget");
        assert_eq!(today["problems"][0]["text"], BUDGET);
        let tomorrow = status_value(&st, T0 + DAY_MS);
        assert_eq!(tomorrow["state"], "on");
        assert_eq!(tomorrow["problems"], json!([]));
        assert_eq!(status_value(&State::default(), T0)["state"], "off");
        let wait = |m: u64| Some(Duration::from_secs(m * 60));
        assert_eq!(halt_for("E_SYNC_OFFLINE", 0), ("offline", wait(1)));
        assert_eq!(halt_for("E_SYNC_OFFLINE", 3), ("offline", wait(5)));
        assert_eq!(halt_for("E_IO", 0), ("on", None));
        let usage = |used: u64| json!({"vault": {"used": used, "quota": 100}});
        assert!(vault_full(&usage(86)));
        assert!(!vault_full(&usage(85)));
        assert!(!vault_full(&json!({})));
    }

    #[test]
    fn a_ref_counts_only_when_its_holders_device_wrote_it() {
        let listing = VaultListing {
            web: true,
            machines: vec![machine(OTHER, DEV_OTHER), machine(TEST_MACHINE, DEV_ME)],
            ..VaultListing::default()
        };
        let body = Body {
            holder: Holder {
                machine: OTHER.to_string(),
                name: String::new(),
            },
            ..Body::default()
        };
        let got = |dev: &str, body: &Body| Got {
            ver: 1,
            at: 1,
            dev: dev.to_string(),
            body: Some(body.clone()),
        };
        assert!(trust_of(&listing, &got(DEV_OTHER, &body)));
        assert!(!trust_of(&listing, &got(DEV_ME, &body)));
        assert!(!trust_of(&listing, &got("", &body)));
        // handed back: the computer that wrote the release counts too
        let back = Body {
            prev: Some(Prev {
                machine: TEST_MACHINE.to_string(),
                at: 1,
            }),
            ..body.clone()
        };
        assert!(trust_of(&listing, &got(DEV_ME, &back)));
        // relay 1.3 lists no devices
        let old = VaultListing {
            web: false,
            ..listing
        };
        assert!(trust_of(&old, &got("", &body)));
        assert!(valid_sid(SID));
        assert!(!valid_sid(&SID.to_uppercase()));
        assert!(valid_rel("subagents/agent-1.jsonl"));
        assert!(!valid_rel("a/../b"));
        assert!(!valid_rel("a//b"));
        assert!(!valid_rel("a/b/c/d/e"));
    }
}
