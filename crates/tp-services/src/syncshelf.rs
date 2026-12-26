//! The terminal shelf (PROTOCOL.md §10.15.1): with the sync key, a relay 1.3 and the setting on,
//! the relay's vault holds a sealed copy of the last output of every live or dormant terminal of
//! this computer (at most 32, newest output first), so another computer can read it while this
//! one is off.
//!
//! Terminal `<sid>` has the ref `shelf\n<machine>\n<sid>`; the ref `shelfidx\n<machine>` lists
//! them. A copy is put only when the output moved: after 15 s of quiet, at least 60 s after the
//! last one, at most 5 minutes late while the output goes on, and at once on exit, dormant and app
//! quit. What was put is kept in `<data>/sync/shelf.json`; the thread `tp-shelf` looks every 5 s.
//! The lock `Shelf::st` is a leaf: it is never held while calling the terminal host or the relay.
//!
//! 2.4 (handoff, C7): a copy also names the terminal's Claude conversation, its history lines and
//! whether the computer closed; the full scrollback (3000 lines) goes in relay objects listed by
//! the ref, on exit, dormant, the Quit/Exit flush and at most every 30 minutes. With
//! `handoff.json` the shelf runs only when handoff, its terminals and the consent are on. A reader
//! trusts a copy only when the relay says this computer's TermPocket wrote it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::req_str;
use crate::ptyhost;
use crate::ptysess;
use crate::svccore::Core;
use crate::syncfmt::{self, clean_text, valid_machine, LIVE_CHUNK};
use crate::synckey::SyncKey;
use crate::syncnet::{self, VaultListing};
use crate::syncpub::{self, HandoffFlags};
use crate::syncstore;
use crate::util::{
    atomic_write, display, hex, is_id_byte, is_lower_hex, json_bytes, load_json, lock, now_ms,
    read_json, sha256, str_of,
};
use crate::workspace::valid_ws;

const SHELF_FILE: &str = "shelf.json";
/// The terminals' history switch in config.json: the shelf is off while it is off.
const HISTORY_KEY: &str = "terminalHistoryOnDisk";
/// Terminals on the shelf, newest output first.
const MAX_TERMS: usize = 32;
/// Entries taken from an index (one written by a newer TermPocket may list more).
const INDEX_MAX: usize = 256;
/// The largest sealed body the relay keeps.
const BODY_MAX: usize = 65_536;
/// History lines of a copy, then of the retry when the sealed copy is too large.
const LINES_FULL: u32 = 200;
const LINES_LESS: u32 = 100;
/// From a host without a screen model (raw output): the end of it, then less.
const RAW_FULL: usize = 49_152;
const RAW_LESS: usize = 12_288;
/// A copy once the output has been quiet this long …
const QUIET: Duration = Duration::from_secs(15);
/// … at least this long after the terminal's last copy …
const SPACING: Duration = Duration::from_secs(60);
/// … and at most this late while the output goes on.
const STALE_MAX: Duration = Duration::from_secs(300);
/// A copy (or the index) that did not change is put again after a week.
const KEEPALIVE_MS: u64 = 7 * 24 * 3600 * 1000;
/// The worker checks for work every second and looks at the terminals every 5 s, the first time
/// 30 s after the start.
const SLICE: Duration = Duration::from_secs(1);
const TICK: Duration = Duration::from_secs(5);
const FIRST_LOOK: Duration = Duration::from_secs(30);
/// The index is put at most this often (at once by a flush).
const INDEX_GAP: Duration = Duration::from_secs(15);
/// Copies and deletions per pass (a flush copies all that is due).
const COPIES_PER_PASS: usize = 4;
const DROPS_PER_PASS: usize = 8;
/// A failed copy is tried again after 60 s, the wait doubling up to 30 minutes.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(1800);
/// A failed deletion likewise (ms).
const DROP_RETRY_MS: u64 = 60_000;
const DROP_RETRY_MAX_MS: u64 = 1_800_000;
/// Without a loaded key the keychain is asked at most this often.
const KEY_RETRY: Duration = Duration::from_secs(600);
/// `sync.shelf.list` answers from memory this long, for at most this many computers.
const LIST_TTL: Duration = Duration::from_secs(30);
const LISTS_MAX: usize = 64;
/// Shelf tags remembered for the push events (then forgotten all at once).
const TAGS_MAX: usize = 4096;
/// A terminal host request waits this long.
const HOST_WAIT: Duration = Duration::from_secs(10);
/// `sync.shelf.changed` goes out this long after the first push for a computer.
const EMIT_DELAY: Duration = Duration::from_millis(500);
const TITLE_MAX: usize = 200;
const CWD_MAX: usize = 1024;
const TOO_LARGE: &str = "the copy is larger than 64 KB even with the screen alone";
const STALE: &str = "the copy on your server changed meanwhile";
const DAMAGED: &str = "the shelf copy on your server could not be read";
const NO_KEY: &str = "Upload/Get has no sync key on this computer";
const NO_SCREEN: &str = "the terminal host sent no screen";
/// The detail of a copy (or the index) that could not be put.
const NOTE: &str = "a copy could not be put: ";
/// 2.4 (C7): the full scrollback asks for this many history lines, then for fewer when that is
/// larger than [`FULL_MAX`] (plain bytes; `sync.shelf.get {full}` reads at most that much too).
const FULL_LINES: u32 = 3000;
const FULL_LESS: u32 = 1000;
const FULL_MAX: usize = 2 * 1024 * 1024;
/// While the output moves, a terminal's full scrollback is put at most this often.
const FULL_EVERY_MS: u64 = 30 * 60 * 1000;
const FULL_EVERY: Duration = Duration::from_millis(FULL_EVERY_MS);
/// The relay's listing (who wrote each ref) is read again after this long.
const LISTING_TTL: Duration = Duration::from_secs(60);
/// `sync.shelf.get {tail}` cuts to at most this many lines.
const TAIL_MAX: u64 = 3000;
/// A copy's Claude flags: at most this many, each at most this many characters.
const ARGS_MAX: usize = 32;
const ARG_MAX: usize = 512;
/// A config dir's folder name (`.claude-a`): at most this many characters.
const CFG_NAME_MAX: usize = 64;
/// Why a computer closed (`closed.why`).
const CLOSED_WHY: [&str; 4] = ["shutdown", "sleep", "quit", "exit"];
const OVER_BUDGET: &str = "the full scrollback is over today's budget";
const BASIC_HOST: &str = "the terminal host runs in basic mode";

/// A put's answer: Ok(Ok(ver)) stored, Ok(Err(current)) when `expect` was not the current version.
type Put = Result<Result<u64, u64>, SvcError>;

// ---- state -----------------------------------------------------------------------------------

/// The setting and what this computer put in the vault (`shelf.json`).
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct ShelfFile {
    v: u32,
    /// `sync.shelf.set`; absent: on.
    on: Option<bool>,
    /// The key (kid) and machine id the refs were made with: another one deletes them.
    kid: String,
    machine: String,
    /// The index ref: tag, version (0: none), a hash of what it lists, when it was put (ms).
    idx_tag: String,
    idx: u64,
    idx_sig: String,
    idx_at: u64,
    /// The refs of the terminals on the shelf, by session id.
    refs: BTreeMap<String, RefRec>,
    /// Refs to delete: ended terminals, a shelf turned off, another key or machine id.
    gone: Vec<Gone>,
}

/// One terminal's ref and the copy it holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RefRec {
    tag: String,
    /// The ref's version (0: unknown).
    ver: u64,
    /// The session the copy is of (another session may reuse the id).
    created_at: u64,
    /// The output position the copy shows.
    seq: u64,
    /// When the copy was put (ms; 0: not on the relay).
    put: u64,
    ws: Option<String>,
    title: String,
    cwd: String,
    cols: u64,
    rows: u64,
    /// When the output last moved (ms).
    at: u64,
    /// 2.4: the terminal's Claude conversation, the history lines of the inline copy, the full
    /// scrollback the ref lists, and the closing the copy says (C7).
    claude: Option<ClaudeInfo>,
    lines: u64,
    full: Option<FullRec>,
    closed: Option<Closed>,
}

/// The Claude conversation of a terminal (C7 `claude`), from ptyd's `meta.claude`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(crate) struct ClaudeInfo {
    pub session_id: String,
    pub running: bool,
    pub config_dir: Option<String>,
    /// The config dir's folder name (`.claude-a`); `.claude` without one.
    pub cfg_name: String,
    pub cwd: String,
    pub last_cwd: Option<String>,
    pub args: Vec<String>,
}

impl ClaudeInfo {
    /// As a copy's body has it.
    fn body(&self) -> Value {
        let mut v = json!({
            "sessionId": self.session_id,
            "running": self.running,
            "configDir": self.config_dir,
            "cfgName": self.cfg_name,
            "cwd": self.cwd,
            "args": self.args,
        });
        if let Some(last) = &self.last_cwd {
            v["lastCwd"] = Value::from(last.as_str());
        }
        v
    }

    /// A body's `claude` as read (None when it is not one).
    fn read(v: &Value) -> Option<ClaudeInfo> {
        let sid = text(v, "sessionId").filter(|s| valid_uuid(s))?;
        let config_dir = text(v, "configDir").map(|d| clean_text(d, CWD_MAX));
        let named = text(v, "cfgName").filter(|n| valid_cfg_name(n));
        let derived = config_dir.as_deref().and_then(cfg_name_of);
        let cfg_name = named.map(str::to_string).or(derived);
        Some(ClaudeInfo {
            session_id: sid.to_string(),
            running: v.get("running").and_then(Value::as_bool) == Some(true),
            config_dir,
            cfg_name: cfg_name.unwrap_or_else(|| ".claude".to_string()),
            cwd: clean_text(str_of(v, "cwd"), CWD_MAX),
            last_cwd: text(v, "lastCwd").map(|c| clean_text(c, CWD_MAX)),
            args: args_of(v.get("args")),
        })
    }
}

/// An index's short form of [`ClaudeInfo`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Brief {
    session_id: String,
    running: bool,
    cfg_name: String,
}

impl Brief {
    fn of(c: &ClaudeInfo) -> Brief {
        Brief {
            session_id: c.session_id.clone(),
            running: c.running,
            cfg_name: c.cfg_name.clone(),
        }
    }

    fn read(v: &Value) -> Option<Brief> {
        ClaudeInfo::read(v).map(|c| Brief::of(&c))
    }
}

/// A full scrollback in relay objects (`full:{o, size, chunk, lines, at}`), with the output
/// position it shows and its object ids.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct FullRec {
    o: String,
    size: u64,
    chunk: u64,
    lines: u64,
    at: u64,
    seq: u64,
    ids: Vec<String>,
}

/// `closed:{at, why}`: the computer closed then (shutdown, sleep, quit, exit).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Closed {
    pub at: u64,
    pub why: String,
}

impl Closed {
    fn read(v: &Value) -> Option<Closed> {
        let why = str_of(v, "why");
        if !CLOSED_WHY.contains(&why) {
            return None;
        }
        Some(Closed {
            at: num(v, "at"),
            why: why.to_string(),
        })
    }
}

/// A ref to delete.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct Gone {
    tag: String,
    /// Its version when known (0: it is asked for first).
    ver: u64,
    tries: u32,
    /// Not before this time (ms).
    next: u64,
}

/// A live or dormant terminal as a pass sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    id: String,
    created_at: u64,
    /// The newest output position (the host's: the services see only attached terminals').
    seq: u64,
    /// Exited or dormant.
    ended: bool,
    ws: Option<String>,
    title: String,
    cwd: String,
    /// The host's folder name of the session (`<data>/sessions/<uid>`), and its Claude.
    uid: String,
    claude: Option<ClaudeInfo>,
}

/// What the terminal host drew.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snap {
    vt: String,
    cols: u64,
    rows: u64,
    /// No screen model: `vt` is the end of the raw output.
    raw: bool,
    seq: Option<u64>,
    /// History lines above the screen.
    lines: u64,
}

/// A terminal's output and copies while the app runs.
#[derive(Debug, Clone)]
struct Track {
    created_at: u64,
    seq: u64,
    /// When the output was last seen moving (the first look counts), and in ms.
    out: Instant,
    out_ms: u64,
    /// Since when the output moved without a copy (None: the last copy is current).
    dirty: Option<Instant>,
    /// Exited or dormant.
    ended: bool,
    /// Exit, dormant or quit: the copy does not wait.
    urgent: bool,
    copied: Option<Instant>,
    /// A failed copy: the next try and the wait that led to it.
    retry: Option<(Instant, Duration)>,
    /// Exit or dormant: the full scrollback is put with the next copy (2.4).
    full_wanted: bool,
    /// A full scrollback was last tried then (over the budget it waits 30 minutes).
    full_try: Option<Instant>,
}

impl Track {
    /// A terminal seen for the first time this run; `rec` is its last copy.
    fn new(t: &Term, rec: Option<&RefRec>, now: Instant, ms: u64) -> Track {
        let current = rec.is_some_and(|r| r.put > 0 && r.created_at == t.created_at);
        let current = current && rec.is_some_and(|r| r.seq == t.seq);
        let out_ms = match rec {
            Some(r) if current => r.at,
            _ => ms,
        };
        Track {
            created_at: t.created_at,
            seq: t.seq,
            out: now,
            out_ms,
            dirty: (!current).then_some(now),
            ended: t.ended,
            urgent: false,
            copied: None,
            retry: None,
            full_wanted: false,
            full_try: None,
        }
    }

    /// The terminal as it is listed now.
    fn look(&mut self, t: &Term, now: Instant, ms: u64) {
        if t.seq != self.seq {
            self.seq = t.seq;
            self.out = now;
            self.out_ms = ms;
            if self.dirty.is_none() {
                self.dirty = Some(now);
            }
        }
        if t.ended && !self.ended {
            // The last output is copied at once (a copy that is current stays).
            self.urgent = self.dirty.is_some();
            self.full_wanted = true;
        }
        self.ended = t.ended;
    }

    /// A copy is due: the output moved since the last one, and it has been quiet for 15 s or has
    /// gone on for 5 minutes, 60 s after the last copy (at once when urgent, unless a failed copy
    /// waits; a flush takes every one).
    fn due(&self, now: Instant, flush: bool) -> bool {
        let Some(since) = self.dirty else {
            return false;
        };
        if flush {
            return true;
        }
        if self.retry.is_some_and(|(at, _)| now < at) {
            return false;
        }
        if self.urgent {
            return true;
        }
        let spaced = self.copied.is_none_or(|c| now.duration_since(c) >= SPACING);
        let quiet = now.duration_since(self.out) >= QUIET;
        let stale = now.duration_since(since) >= STALE_MAX;
        spaced && (quiet || stale)
    }
}

/// One copy to take.
#[derive(Debug, Clone)]
struct Job {
    term: Term,
    tag: String,
    /// The ref's version to replace (0: none).
    expect: u64,
    /// When the output last moved (ms).
    at: u64,
    /// 2.4: a new full scrollback is taken with this copy; the one the ref lists now; the
    /// closing the copy says.
    full: bool,
    old_full: Option<FullRec>,
    closed: Option<Closed>,
}

/// What a pass is for: a look (`flush` false), a flush, a closing flush (`closing`: why), or the
/// full scrollback of Quit/Exit (`full`).
#[derive(Debug, Clone, Copy, Default)]
struct Mode {
    flush: bool,
    closing: Option<&'static str>,
    full: bool,
}

/// When a pass looks and what it may do.
#[derive(Debug, Clone, Copy)]
struct Look {
    now: Instant,
    ms: u64,
    flush: bool,
    /// Copies this pass may take.
    limit: usize,
    closing: Option<&'static str>,
    full_all: bool,
}

/// One terminal of an index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Entry {
    id: String,
    tag: String,
    ws: Option<String>,
    title: String,
    cwd: String,
    cols: u64,
    rows: u64,
    at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    claude: Option<Brief>,
    lines: u64,
    #[serde(rename = "hasFull")]
    has_full: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    closed: Option<Closed>,
}

impl Entry {
    /// As `sync.shelf.list` shows it (without the tag).
    fn listed(&self) -> Value {
        let mut v = json!({
            "id": self.id,
            "ws": self.ws,
            "title": self.title,
            "cwd": self.cwd,
            "cols": self.cols,
            "rows": self.rows,
            "at": self.at,
            "lines": self.lines,
            "hasFull": self.has_full,
        });
        if let Some(c) = &self.claude {
            v["claude"] = json!(c);
        }
        if let Some(c) = &self.closed {
            v["closed"] = json!(c);
        }
        v
    }
}

/// An index body as read.
#[derive(Debug, Default)]
struct Index {
    at: u64,
    terms: Vec<Entry>,
}

/// The shelf's state, for `sync.shelf.set` and the log.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Status {
    /// "" until the first look.
    state: &'static str,
    detail: String,
}

/// What the shelf knows while the app runs.
#[derive(Default)]
struct State {
    started: bool,
    loaded: bool,
    file: ShelfFile,
    track: HashMap<String, Track>,
    /// `sync.shelf.set` asked for a look now.
    wake: bool,
    status: Status,
    /// The relay is left alone until then.
    halt: Option<Instant>,
    /// Looks in a row that found the relay unreachable.
    offline: u32,
    /// The keychain was last asked then (no key loaded).
    key_try: Option<Instant>,
    /// This run read its own index (again after the relay's hello).
    adopted: bool,
    /// The index was last put then.
    idx_put: Option<Instant>,
    /// `sync.shelf.list` answers by machine id.
    lists: HashMap<String, (Instant, Value)>,
    /// The shelf tags read from the relay, and whose they are.
    tags: HashMap<String, String>,
    /// The vault generation of the relay's last hello.
    vault_gen: Option<u64>,
    /// Machines with a `sync.shelf.changed` on its way.
    emits: HashSet<String>,
    /// 2.4: the last full scrollback was over the `fullvt` budget; the relay's listing.
    over_budget: bool,
    listing: Option<(Instant, Arc<VaultListing>)>,
}

#[derive(Default)]
struct Shelf {
    st: Mutex<State>,
    wake: Condvar,
    /// One pass at a time (the worker's or a flush's).
    gate: Mutex<()>,
}

type Slot = (Weak<Core>, Arc<Shelf>);

/// The shelf of every Core (Core has no field for it), found by the Core's address: an entry's
/// `Weak` keeps the allocation, so no other Core can have that address while the entry is here.
static SHELVES: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn shelf_of(core: &Arc<Core>) -> Arc<Shelf> {
    let mut all = lock(&SHELVES);
    all.retain(|(w, _)| w.strong_count() > 0);
    let me = Arc::as_ptr(core);
    if let Some((_, sh)) = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me)) {
        return Arc::clone(sh);
    }
    let sh = Arc::new(Shelf::default());
    all.push((Arc::downgrade(core), Arc::clone(&sh)));
    sh
}

// ---- methods ---------------------------------------------------------------------------------

/// `sync.shelf.list {machineId}` → `{machineId, at, terms:[{id, ws, title, cwd, cols, rows,
/// at, lines, hasFull, claude?, closed?, trusted, conv?}]}`: the computer's shelf as its index on
/// the relay lists it (kept in memory 30 s). `trusted` (2.4): the relay says that computer's
/// TermPocket wrote the copy (null on relay 1.3); `conv`: the conversation's holder and lease.
pub(crate) fn list(core: &Arc<Core>, p: &Value) -> SvcResult {
    let machine = machine_param(p)?;
    let sh = shelf_of(core);
    if let Some(answer) = cached(&sh, machine) {
        return Ok(answer);
    }
    let vault = keyed(core)?;
    let conv = |sid: &str| conv_brief(core, sid);
    read_list(&sh, &vault, machine, &conv)
}

/// `sync.shelf.get {machineId, id, full?, tail?}` → `{id, ws, title, cwd, cols, rows, at, vt,
/// lines, hasFull, full, claude?, closed?, trusted}`: one terminal's copy (E_NOTFOUND when it is
/// not on that computer's shelf). `full:true`: the full scrollback when the ref has one (`full`
/// says whether `vt` is it); `tail:n`: only the last n lines.
pub(crate) fn get(core: &Arc<Core>, p: &Value) -> SvcResult {
    let machine = machine_param(p)?;
    let id = req_str(p, "id")?;
    if !valid_sid(id) {
        return Err(SvcError::bad_param("id"));
    }
    let tail = match p.get("tail") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64() {
            Some(n) if (1..=TAIL_MAX).contains(&n) => Some(n),
            _ => return Err(SvcError::bad_param("tail")),
        },
    };
    let opts = GetOpts {
        full: p.get("full").and_then(Value::as_bool) == Some(true),
        tail,
    };
    let sh = shelf_of(core);
    let vault = keyed(core)?;
    read_term(&sh, &vault, machine, id, opts)
}

/// What `sync.shelf.get` reads.
#[derive(Debug, Clone, Copy, Default)]
struct GetOpts {
    full: bool,
    tail: Option<u64>,
}

/// `conv` of a listed Claude terminal: the conversation ref's holder and lease (T2's cache).
fn conv_brief(core: &Arc<Core>, sid: &str) -> Option<Value> {
    let conv = crate::syncclaude::conv_of(core, sid, false).ok()??;
    let (holder, name) = &conv.holder;
    if holder.is_empty() {
        return None;
    }
    let brief = json!({"holder": holder, "name": name, "live": conv.live, "beat": conv.beat,
        "at": conv.beat});
    Some(brief)
}

/// `sync.shelf.set {on}` → `{on, state, detail?}`: the setting (default on). Off deletes the
/// shelf from the relay.
pub(crate) fn set(core: &Arc<Core>, p: &Value) -> SvcResult {
    let Some(on) = p.get("on").and_then(Value::as_bool) else {
        return Err(SvcError::bad_param("on"));
    };
    let history = ptyhost::config_flag(core, HISTORY_KEY);
    let sh = shelf_of(core);
    let mut st = lock(&sh.st);
    load(core, &mut st);
    st.file.on = Some(on);
    if let Err(e) = write_file(core, &st.file) {
        let path = display(&file_path(core));
        return Err(SvcError::io("write", &path, &e));
    }
    st.wake = true;
    st.halt = None;
    sh.wake.notify_all();
    Ok(status_value(&st, history))
}

/// `{"op":"sync.vault","tag","ver","dev"}` from the engine (the relay's `{t:"vault"}` push), or
/// `{"op":"sync.vault","gen"}` (the vault generation of its hello). A shelf this computer read
/// changed: it is read again and `sync.shelf.changed {machineId}` tells the clients (500 ms
/// coalesced per computer). Runs on the link's reader. 2.4: the handoff's lease watch sees every
/// push too.
pub(crate) fn on_vault(core: &Arc<Core>, msg: &Value) {
    crate::synchandoff::on_vault(core, msg);
    let sh = shelf_of(core);
    if let Some(generation) = msg.get("gen").and_then(Value::as_u64) {
        let mut st = lock(&sh.st);
        if st.vault_gen != Some(generation) {
            st.vault_gen = Some(generation);
            st.lists.clear();
            st.adopted = false;
        }
        return;
    }
    let tag = str_of(msg, "tag");
    let machine = {
        let mut st = lock(&sh.st);
        let Some(machine) = st.tags.get(tag).cloned() else {
            return;
        };
        // A shelf ref changed: who wrote it is read again (C7 trust).
        st.listing = None;
        st.lists.remove(&machine);
        if !st.emits.insert(machine.clone()) {
            return;
        }
        machine
    };
    let weak = Arc::downgrade(core);
    let shelf = Arc::clone(&sh);
    let target = machine.clone();
    let spawned = std::thread::Builder::new()
        .name("tp-shelf-emit".to_string())
        .spawn(move || {
            std::thread::sleep(EMIT_DELAY);
            if let Some(core) = weak.upgrade() {
                emit_changed(&core, &shelf, &target);
            }
        });
    if spawned.is_err() {
        emit_changed(core, &sh, &machine);
    }
}

fn emit_changed(core: &Core, sh: &Shelf, machine: &str) {
    if lock(&sh.st).emits.remove(machine) {
        core.emit_all("sync.shelf.changed", json!({"machineId": machine}));
    }
}

/// App quit: a last copy of every terminal whose output moved, waiting at most `budget` for it
/// (it goes on in the background while the process lives). Call it while the engine link is up.
/// 2.4: the copies say `closed:{at, why:"quit"}` (see [`flush_closing`]).
pub(crate) fn flush(core: &Arc<Core>, budget: Duration) {
    flush_closing(core, budget, "quit");
}

/// [`flush`] for a computer that closes for `why` ("shutdown", "sleep", "quit" or "exit"): every
/// copy on the shelf says so (C7 `closed`; the next normal copy clears it).
pub(crate) fn flush_closing(core: &Arc<Core>, budget: Duration, why: &str) {
    let mode = Mode {
        flush: true,
        closing: Some(closed_why(why)),
        full: false,
    };
    run_flush(core, budget, mode);
}

/// One of [`CLOSED_WHY`] ("quit" for anything else).
fn closed_why(why: &str) -> &'static str {
    match why {
        "shutdown" => "shutdown",
        "sleep" => "sleep",
        "exit" => "exit",
        _ => "quit",
    }
}

/// Quit/Exit only, after [`flush`]: the full scrollback of every terminal whose full copy is not
/// current (2.4, C4.4, C7), waiting at most `budget`.
pub(crate) fn flush_full(core: &Arc<Core>, budget: Duration) {
    let mode = Mode {
        flush: true,
        closing: None,
        full: true,
    };
    run_flush(core, budget, mode);
}

fn run_flush(core: &Arc<Core>, budget: Duration, mode: Mode) {
    if core.is_stopping() {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let target = Arc::clone(core);
    let sh = shelf_of(core);
    let spawned = std::thread::Builder::new()
        .name("tp-shelf-flush".to_string())
        .spawn(move || {
            tick(&target, &sh, mode);
            let _ = tx.send(());
        });
    if spawned.is_ok() {
        let _ = rx.recv_timeout(budget);
    }
}

/// `sync.shelf.status {}` → `{state:"on"|"off"|"consent"|"nokey"|"noserver"|"old"|"nohistory"|
/// "budget", copies, at, error?}`: the shelf's state now (2.4, C7). `copies`: the terminals on the
/// relay; `at`: the last copy (ms).
pub(crate) fn status(core: &Core) -> Value {
    let found = {
        let all = lock(&SHELVES);
        let me: *const Core = core;
        let slot = all.iter().find(|(w, _)| std::ptr::eq(w.as_ptr(), me));
        slot.map(|(_, sh)| Arc::clone(sh))
    };
    let flags = syncpub::flags(core);
    let history = ptyhost::config_flag(core, HISTORY_KEY);
    match found {
        Some(sh) => {
            let mut st = lock(&sh.st);
            load(core, &mut st);
            status_of(&st, &flags, history)
        }
        None => {
            let mut st = State::default();
            load(core, &mut st);
            status_of(&st, &flags, history)
        }
    }
}

/// [`status`] from the shelf's state.
fn status_of(st: &State, flags: &HandoffFlags, history: bool) -> Value {
    let copies = st.file.refs.values().filter(|r| r.put > 0).count();
    let at = st.file.refs.values().map(|r| r.put).max();
    let at = at.filter(|t| *t > 0);
    let (state, error) = match gate(flags, st.file.on) {
        Err(state) => (state, String::new()),
        Ok(()) if !history => ("nohistory", String::new()),
        Ok(()) => shown_state(&st.status, st.over_budget),
    };
    let mut out = json!({"state": state, "copies": copies, "at": at});
    if !error.is_empty() {
        out["error"] = Value::from(error);
    }
    out
}

/// A running shelf's state as `sync.shelf.status` names it, with the error to show.
fn shown_state(s: &Status, over_budget: bool) -> (&'static str, String) {
    let detail = s.detail.clone();
    match s.state {
        "nokey" | "noserver" | "old" | "off" | "consent" | "nohistory" => (s.state, String::new()),
        "offline" => ("noserver", detail),
        "nohost" => ("off", BASIC_HOST.to_string()),
        _ if over_budget => ("budget", detail),
        _ => ("on", detail),
    }
}

/// Whether the shelf runs (C7): with `handoff.json`, only when handoff, its terminals and the
/// consent are on; without it, as 2.3 (the shelf setting, default on). Err: the state it is in.
fn gate(flags: &HandoffFlags, file_on: Option<bool>) -> Result<(), &'static str> {
    if !flags.configured {
        return match file_on {
            Some(false) => Err("off"),
            _ => Ok(()),
        };
    }
    if !flags.on || !flags.terminals {
        return Err("off");
    }
    if flags.consent_at.is_none() {
        return Err("consent");
    }
    Ok(())
}

/// The last `n` lines of a snapshot's `vt` (the cut is after the `n`-th line end from the end),
/// with the pen and link of the dropped part carried over; all of it when it has fewer lines.
pub(crate) fn tail_lines(vt: &str, n: u64) -> String {
    let n = usize::try_from(n).unwrap_or(usize::MAX);
    last_lines(vt, n).unwrap_or_else(|| vt.to_string())
}

/// [`tail_lines`]; None when `vt` has no more than `n` lines.
fn last_lines(vt: &str, n: usize) -> Option<String> {
    let mut cut = vt.len();
    for _ in 0..n.max(1) {
        cut = vt.get(..cut)?.rfind("\r\n")?;
    }
    let mut out = carried(vt.get(..cut)?);
    out.push_str(vt.get(cut + 2..)?);
    Some(out)
}

fn machine_param(p: &Value) -> Result<&str, SvcError> {
    let machine = req_str(p, "machineId")?;
    if !valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    Ok(machine)
}

fn cached(sh: &Shelf, machine: &str) -> Option<Value> {
    let st = lock(&sh.st);
    let (at, answer) = st.lists.get(machine)?;
    (at.elapsed() < LIST_TTL).then(|| answer.clone())
}

/// The list of `machine`'s shelf; `conv` gives a Claude terminal's conversation lease.
fn read_list(
    sh: &Shelf,
    vault: &dyn Vault,
    machine: &str,
    conv: &dyn Fn(&str) -> Option<Value>,
) -> SvcResult {
    let tag = vault.tag(&index_label(machine));
    let index = match vault.get(&tag)? {
        Some((_, sealed)) => {
            let plain = vault.open(&tag, &sealed)?;
            parse_index(&plain, machine).ok_or_else(unreadable)?
        }
        None => Index::default(),
    };
    let tags: Vec<&str> = index.terms.iter().map(|e| e.tag.as_str()).collect();
    let listing = if tags.is_empty() {
        None
    } else {
        listing_for(sh, vault, &tags)
    };
    let mut terms = Vec::with_capacity(index.terms.len());
    for e in &index.terms {
        let mut item = e.listed();
        item["trusted"] = json!(trusted(listing.as_deref(), &e.tag, None, machine));
        if let Some(c) = e.claude.as_ref().and_then(|c| conv(&c.session_id)) {
            item["conv"] = c;
        }
        terms.push(item);
    }
    let at = (index.at > 0).then_some(index.at);
    let answer = json!({"machineId": machine, "at": at, "terms": terms});
    let mut st = lock(&sh.st);
    remember(&mut st, &tag, machine);
    for e in &index.terms {
        remember(&mut st, &e.tag, machine);
    }
    if st.lists.len() >= LISTS_MAX {
        st.lists.clear();
    }
    let entry = (Instant::now(), answer.clone());
    st.lists.insert(machine.to_string(), entry);
    Ok(answer)
}

fn read_term(sh: &Shelf, vault: &dyn Vault, machine: &str, id: &str, opts: GetOpts) -> SvcResult {
    let tag = vault.tag(&shelf_label(machine, id));
    let Some((ver, sealed)) = vault.get(&tag)? else {
        let message = format!("terminal {id} is not on that computer's shelf");
        return Err(SvcError::new("E_NOTFOUND", message));
    };
    let plain = vault.open(&tag, &sealed)?;
    let mut term = parse_term(&plain, id).ok_or_else(unreadable)?;
    let full = term.as_object_mut().and_then(|m| m.remove("full"));
    let mut whole = false;
    if opts.full {
        if let Some((text, lines)) = full.as_ref().and_then(|f| full_text(vault, f)) {
            term["vt"] = Value::from(text);
            term["lines"] = Value::from(lines);
            whole = true;
        }
    }
    term["full"] = Value::Bool(whole);
    if let Some(n) = opts.tail {
        let cut = tail_lines(str_of(&term, "vt"), n);
        term["vt"] = Value::from(cut);
        term["lines"] = Value::from(num(&term, "lines").min(n));
    }
    // Continue starts from this copy (C16): who wrote this very version, read now. A listing
    // that cannot be read fails the call (try again) instead of leaving the trust open.
    let listing = Arc::new(vault.listing()?);
    lock(&sh.st).listing = Some((Instant::now(), Arc::clone(&listing)));
    term["trusted"] = json!(trusted(Some(&*listing), &tag, Some(ver), machine));
    remember(&mut lock(&sh.st), &tag, machine);
    Ok(term)
}

/// The full scrollback a copy names, downloaded and checked; None when it is too large, gone or
/// damaged (the inline copy is shown then).
fn full_text(vault: &dyn Vault, f: &Value) -> Option<(String, u64)> {
    let o = str_of(f, "o");
    let size = num(f, "size");
    let chunk = num(f, "chunk");
    if size > FULL_MAX as u64 || chunk == 0 || !valid_full_o(o) {
        return None;
    }
    let bytes = vault.get_blob(o, size, chunk).ok()??;
    if full_o(&bytes) != o {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    Some((text, num(f, "lines")))
}

/// The object name of a full scrollback: `vt:` + the sha256 hex of its text.
fn full_o(plain: &[u8]) -> String {
    format!("vt:{}", hex(&sha256(plain)))
}

fn valid_full_o(o: &str) -> bool {
    let hash = o.strip_prefix("vt:").unwrap_or_default();
    hash.len() == 64 && hash.bytes().all(is_lower_hex)
}

/// The relay's listing (who wrote each ref), read again after 60 s or when it does not list one
/// of `tags`; None when it cannot be read.
fn listing_for(sh: &Shelf, vault: &dyn Vault, tags: &[&str]) -> Option<Arc<VaultListing>> {
    {
        let st = lock(&sh.st);
        if let Some((at, listing)) = &st.listing {
            let fresh = at.elapsed() < LISTING_TTL;
            let listed = |t: &&str| listing.refs.iter().any(|r| r.tag == *t);
            let knows = tags.iter().all(listed);
            if fresh && knows {
                return Some(Arc::clone(listing));
            }
        }
    }
    let listing = Arc::new(vault.listing().ok()?);
    lock(&sh.st).listing = Some((Instant::now(), Arc::clone(&listing)));
    Some(listing)
}

/// Whether computer `machine`'s TermPocket wrote ref `tag` (C7 trust): the ref's `dev` is the one
/// the relay lists for that computer (`ver`: for that version of the ref). None on relay 1.3
/// (no device ids: `web` missing) or without a listing; on relay 1.4 a ref or computer listed
/// without a device id, or another version, is not trusted.
fn trusted(
    listing: Option<&VaultListing>,
    tag: &str,
    ver: Option<u64>,
    machine: &str,
) -> Option<bool> {
    let listing = listing.filter(|l| l.web)?;
    let found = listing.refs.iter().find(|r| r.tag == tag);
    let found = found.filter(|r| ver.is_none_or(|v| r.ver == v));
    let dev = found.map_or("", |r| r.dev.as_str());
    Some(!dev.is_empty() && listing.dev_of(machine) == Some(dev))
}

/// Notes whose shelf a tag is (for the push events).
fn remember(st: &mut State, tag: &str, machine: &str) {
    if st.tags.len() >= TAGS_MAX {
        st.tags.clear();
    }
    st.tags.insert(tag.to_string(), machine.to_string());
}

/// `{on, state, detail?}`.
fn status_value(st: &State, history: bool) -> Value {
    let on = st.file.on.unwrap_or(true);
    let state = match st.status.state {
        _ if !on => "off",
        _ if !history => "nohistory",
        "" | "off" | "nohistory" => "starting",
        s => s,
    };
    let mut out = json!({"on": on, "state": state});
    if state == st.status.state && !st.status.detail.is_empty() {
        out["detail"] = json!(st.status.detail);
    }
    out
}

fn unreadable() -> SvcError {
    SvcError::new("E_SYNC_DAMAGED", DAMAGED)
}

// ---- the worker ------------------------------------------------------------------------------

/// Starts the thread `tp-shelf` once.
pub(crate) fn start(core: &Arc<Core>) {
    let sh = shelf_of(core);
    {
        let mut st = lock(&sh.st);
        if st.started {
            return;
        }
        st.started = true;
    }
    let weak = Arc::downgrade(core);
    let shelf = Arc::clone(&sh);
    let spawned = std::thread::Builder::new()
        .name("tp-shelf".to_string())
        .spawn(move || worker(&weak, &shelf));
    if let Err(e) = spawned {
        lock(&sh.st).started = false;
        core.log(&format!("shelf: could not start: {e}"));
    }
}

fn worker(weak: &Weak<Core>, sh: &Shelf) {
    let begun = Instant::now();
    let mut last: Option<Instant> = None;
    loop {
        let woke = wait_slice(sh);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        let due = last.is_none_or(|t| t.elapsed() >= TICK);
        if woke || (due && begun.elapsed() >= FIRST_LOOK) {
            last = Some(Instant::now());
            tick(&core, sh, Mode::default());
        }
    }
}

/// Sleeps up to a second, or until woken; true when woken.
fn wait_slice(sh: &Shelf) -> bool {
    let mut st = lock(&sh.st);
    if !st.wake {
        let waited = sh.wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    std::mem::take(&mut st.wake)
}

/// One look: the gates, then a pass (turned off: the deletions).
fn tick(arc: &Arc<Core>, sh: &Shelf, mode: Mode) {
    let core: &Core = arc;
    let _gate = lock(&sh.gate);
    let now = Instant::now();
    let flags = syncpub::flags(core);
    let (gated, halted) = {
        let mut st = lock(&sh.st);
        load(core, &mut st);
        // Turning handoff off turns the shelf off (C7).
        if flags.configured && !flags.on && st.file.on != Some(false) {
            st.file.on = Some(false);
            save(core, &st.file);
        }
        (gate(&flags, st.file.on), st.halt.is_some_and(|t| now < t))
    };
    if halted && !mode.flush {
        return;
    }
    let history = ptyhost::config_flag(core, HISTORY_KEY);
    let net = syncnet::net_state(core);
    let off = match gated {
        Err(state) => Some(state),
        Ok(()) if !history => Some("nohistory"),
        Ok(()) => None,
    };
    if let Some(state) = off {
        set_status(core, sh, state, "");
        let vault = Relay { core, key: None };
        let result = clear(core, sh, &vault, net.state == "ok");
        settle(core, sh, result, false);
        return;
    }
    if !ptysess::is_v2(core) {
        set_status(core, sh, "nohost", "");
        return;
    }
    // The relay before the key: without a relay the keychain is not asked.
    if net.state != "ok" {
        let state = match net.state.as_str() {
            "unreachable" => "offline",
            "old" => "old",
            _ => "noserver",
        };
        set_status(core, sh, state, "");
        return;
    }
    let Some(key) = key_for(core, sh, now) else {
        set_status(core, sh, "nokey", "");
        return;
    };
    let machine = match core.machine_id() {
        Ok(m) => m,
        Err(e) => {
            set_status(core, sh, "error", &e.message);
            return;
        }
    };
    let kid = key.kid_hex();
    let vault = Relay {
        core,
        key: Some(key),
    };
    let host = PtyHost(arc);
    let full_ok = |bytes: u64| syncpub::budget_ok(core, "fullvt", bytes);
    let cx = Ctx {
        core,
        shelf: sh,
        host: &host,
        vault: &vault,
        machine: &machine,
        kid: &kid,
        full_ok: &full_ok,
    };
    let result = run_pass(&cx, now, mode);
    settle(core, sh, result, true);
}

/// The loaded key; without one the keychain is asked at most every 10 minutes (a key that is
/// set while the app runs is loaded at once).
fn key_for(core: &Core, sh: &Shelf, now: Instant) -> Option<Arc<SyncKey>> {
    if let Some(key) = syncstore::loaded_key(core) {
        return Some(key);
    }
    {
        let mut st = lock(&sh.st);
        if st
            .key_try
            .is_some_and(|t| now.duration_since(t) < KEY_RETRY)
        {
            return None;
        }
        st.key_try = Some(now);
    }
    syncstore::key(core).ok()
}

/// After a look: an error with the relay leaves it alone a while; while the shelf is on, the
/// result is its state.
fn settle(core: &Core, sh: &Shelf, result: Result<(), SvcError>, on: bool) {
    let mut st = lock(&sh.st);
    let Err(e) = result else {
        st.offline = 0;
        st.halt = None;
        if on {
            // A copy's failure is still said; the error of an earlier look is over.
            let mut detail = st.status.detail.clone();
            if !detail.starts_with(NOTE) {
                detail.clear();
            }
            status_to(core, &mut st, "on", &detail);
        }
        return;
    };
    let (state, wait) = halt_for(e.code, st.offline);
    if let Some(wait) = wait {
        st.halt = Some(Instant::now() + wait);
        if state == "offline" {
            st.offline += 1;
        }
    }
    if on {
        status_to(core, &mut st, state, &e.message);
    }
}

/// The state after an error, and how long the relay is left alone (None: not the relay's).
fn halt_for(code: &str, offline: u32) -> (&'static str, Option<Duration>) {
    let mins = |m: u64| Some(Duration::from_secs(m * 60));
    match code {
        "E_RELAY_OLD" => ("old", mins(30)),
        "E_SYNC_OFFLINE" if offline == 0 => ("offline", mins(1)),
        "E_SYNC_OFFLINE" => ("offline", mins(5)),
        "E_SYNC_NOSERVER" => ("noserver", mins(5)),
        "E_SYNC_FULL" => ("full", mins(10)),
        "E_SYNC_NOKEY" => ("nokey", mins(10)),
        _ => ("error", None),
    }
}

/// The relay as a whole cannot be used now (the pass stops).
fn relay_wide(e: &SvcError) -> bool {
    halt_for(e.code, 0).1.is_some()
}

fn set_status(core: &Core, sh: &Shelf, state: &'static str, detail: &str) {
    status_to(core, &mut lock(&sh.st), state, detail);
}

/// Sets the state; a change is logged.
fn status_to(core: &Core, st: &mut State, state: &'static str, detail: &str) {
    if st.status.state == state && st.status.detail == detail {
        return;
    }
    st.status = Status {
        state,
        detail: detail.to_string(),
    };
    if detail.is_empty() {
        core.log(&format!("shelf: {state}"));
    } else {
        core.log(&format!("shelf: {state}: {detail}"));
    }
}

/// A copy (or the index) could not be put: the shelf works on, the detail says why.
fn note(core: &Core, st: &mut State, why: &str) {
    let detail = format!("{NOTE}{why}");
    let state = match st.status.state {
        "" => "on",
        s => s,
    };
    status_to(core, st, state, &detail);
}

// ---- a pass ----------------------------------------------------------------------------------

/// What a pass works with.
struct Ctx<'a> {
    core: &'a Core,
    shelf: &'a Shelf,
    host: &'a dyn Host,
    vault: &'a dyn Vault,
    machine: &'a str,
    kid: &'a str,
    /// Whether this many more bytes of full scrollback fit today's `fullvt` budget.
    full_ok: &'a dyn Fn(u64) -> bool,
}

/// One pass: the own index (once), the terminals, the copies due, the index, the deletions.
/// Err: the relay cannot be used now; anything else is one terminal's (tried again later).
fn run_pass(cx: &Ctx, now: Instant, mode: Mode) -> Result<(), SvcError> {
    let flush = mode.flush;
    {
        let mut st = lock(&cx.shelf.st);
        if rebase(&mut st, cx.kid, cx.machine) {
            save(cx.core, &st.file);
        }
    }
    adopt(cx)?;
    let terms = cx.host.terms()?;
    let tag_of = |sid: &str| cx.vault.tag(&shelf_label(cx.machine, sid));
    let look = Look {
        now,
        ms: now_ms(),
        flush,
        limit: if flush { usize::MAX } else { COPIES_PER_PASS },
        closing: mode.closing,
        full_all: mode.full,
    };
    let jobs = {
        let mut st = lock(&cx.shelf.st);
        let (jobs, changed) = observe(&mut st, &terms, &tag_of, look);
        if changed {
            save(cx.core, &st.file);
        }
        jobs
    };
    for job in &jobs {
        copy_one(cx, job, now)?;
    }
    put_index(cx, now, flush)?;
    drop_gone(cx.core, cx.shelf, cx.vault, DROPS_PER_PASS)
}

/// Another key or machine id: the refs made with the old one are deleted, the shelf starts over.
fn rebase(st: &mut State, kid: &str, machine: &str) -> bool {
    let f = &mut st.file;
    if f.kid == kid && f.machine == machine {
        return false;
    }
    retire_all(f);
    f.kid = kid.to_string();
    f.machine = machine.to_string();
    st.adopted = false;
    true
}

/// Once a run (and after the relay's hello): this computer's index on the relay. Its version is
/// the one to replace and the refs it lists that `shelf.json` does not know are deleted; no index
/// where one was put means the relay lost the shelf, and every copy is put again.
fn adopt(cx: &Ctx) -> Result<(), SvcError> {
    if lock(&cx.shelf.st).adopted {
        return Ok(());
    }
    let vault = cx.vault;
    let tag = vault.tag(&index_label(cx.machine));
    let found = vault.get(&tag)?;
    let index = found.as_ref().and_then(|(_, sealed)| {
        let plain = vault.open(&tag, sealed).ok()?;
        parse_index(&plain, cx.machine)
    });
    // An index that lists what this computer would list is not put again (a hello comes after
    // every reconnect).
    let (listed, sig) = match index {
        Some(i) => {
            let sig = entries_sig(&i.terms);
            (i.terms, sig)
        }
        None => (Vec::new(), String::new()),
    };
    let mut st = lock(&cx.shelf.st);
    let f = &mut st.file;
    match found {
        Some((ver, _)) => f.idx = ver,
        None if f.idx > 0 => {
            for rec in f.refs.values_mut() {
                rec.ver = 0;
                rec.put = 0;
            }
            f.idx = 0;
        }
        None => {}
    }
    f.idx_tag = tag;
    f.idx_sig = sig;
    let known: HashSet<String> = f.refs.values().map(|r| r.tag.clone()).collect();
    for e in listed {
        if !known.contains(&e.tag) {
            add_gone(f, e.tag, 0);
        }
    }
    st.adopted = true;
    save(cx.core, &st.file);
    Ok(())
}

/// Brings the trackers and refs up to date with the listed terminals: the 32 with the newest
/// output stay on the shelf, the others' refs are to be deleted. Returns the copies due (newest
/// output first) and whether `shelf.json` changed.
fn observe(
    st: &mut State,
    terms: &[Term],
    tag_of: &dyn Fn(&str) -> String,
    look: Look,
) -> (Vec<Job>, bool) {
    let listed: HashSet<&str> = terms.iter().map(|t| t.id.as_str()).collect();
    st.track.retain(|id, _| listed.contains(id.as_str()));
    for t in terms {
        let known = st.track.get(&t.id).map(|tr| tr.created_at);
        if known == Some(t.created_at) {
            if let Some(tr) = st.track.get_mut(&t.id) {
                tr.look(t, look.now, look.ms);
            }
        } else {
            let tr = Track::new(t, st.file.refs.get(&t.id), look.now, look.ms);
            st.track.insert(t.id.clone(), tr);
        }
    }
    let mut order: Vec<(u64, &Term)> = Vec::with_capacity(terms.len());
    for t in terms {
        let out = st.track.get(&t.id).map_or(0, |tr| tr.out_ms);
        order.push((out, t));
    }
    order.sort_by(|a, b| {
        let by_id = a.1.id.cmp(&b.1.id);
        let by_age = b.1.created_at.cmp(&a.1.created_at);
        b.0.cmp(&a.0).then(by_age).then(by_id)
    });
    let chosen: Vec<&Term> = order.iter().take(MAX_TERMS).map(|o| o.1).collect();
    let keep: HashSet<&str> = chosen.iter().map(|t| t.id.as_str()).collect();
    let mut off = Vec::new();
    st.file.refs.retain(|id, rec| {
        let kept = keep.contains(id.as_str());
        if !kept {
            off.push((rec.tag.clone(), rec.ver));
        }
        kept
    });
    let mut changed = !off.is_empty();
    for (tag, ver) in off {
        add_gone(&mut st.file, tag, ver);
    }
    let mut jobs = Vec::new();
    for t in chosen {
        let rec = st.file.refs.get(&t.id);
        let stored = rec.is_some_and(|r| r.put > 0 && r.created_at == t.created_at);
        let refresh = rec.is_some_and(|r| look.ms.saturating_sub(r.put) >= KEEPALIVE_MS);
        let full_cur = rec.is_some_and(|r| full_current(r, t));
        // What the ref says of this session (another one may reuse the id).
        let same = rec.filter(|r| r.created_at == t.created_at);
        let old_full = same.and_then(|r| r.full.clone());
        let old_closed = same.and_then(|r| r.closed.clone());
        // A closing flush: every copy says so.
        let closes = match look.closing {
            Some(why) => old_closed.as_ref().is_none_or(|c| c.why != why),
            None => false,
        };
        let Some(tr) = st.track.get_mut(&t.id) else {
            continue;
        };
        // The full scrollback: on exit and dormant, and at Quit/Exit (`flush_full`).
        let wanted = !full_cur && (look.full_all || tr.full_wanted);
        if (!stored || refresh || wanted || closes) && tr.dirty.is_none() {
            tr.dirty = Some(look.now);
        }
        if wanted && tr.full_wanted {
            tr.urgent = true;
        }
        if jobs.len() >= look.limit || !tr.due(look.now, look.flush) {
            continue;
        }
        // … and with a copy at most every 30 minutes while the output moves.
        let since_try = tr.full_try.map(|at| look.now.duration_since(at));
        let tried = since_try.is_some_and(|d| d < FULL_EVERY);
        let last_full = old_full.as_ref().map_or(0, |f| f.at);
        let spaced = look.ms.saturating_sub(last_full) >= FULL_EVERY_MS;
        let full = wanted || (!full_cur && !tried && spaced);
        if full {
            tr.full_try = Some(look.now);
            tr.full_wanted = false;
        }
        let closed = match look.closing {
            Some(why) => Some(Closed {
                at: look.ms,
                why: why.to_string(),
            }),
            // The full scrollback after a closing flush keeps what that one said.
            None if look.full_all => old_closed,
            None => None,
        };
        let at = tr.out_ms;
        // The ref is known before it is put: an app that stops in between finds it again.
        let fresh = || RefRec {
            tag: tag_of(t.id.as_str()),
            ..RefRec::default()
        };
        let refs = &mut st.file.refs;
        changed |= !refs.contains_key(&t.id);
        let rec = refs.entry(t.id.clone()).or_insert_with(fresh);
        // A ref waiting for deletion that is wanted again is replaced instead.
        if let Some(i) = st.file.gone.iter().position(|g| g.tag == rec.tag) {
            rec.ver = rec.ver.max(st.file.gone.remove(i).ver);
            changed = true;
        }
        let job = Job {
            term: t.clone(),
            tag: rec.tag.clone(),
            expect: rec.ver,
            at,
            full,
            old_full,
            closed,
        };
        jobs.push(job);
    }
    (jobs, changed)
}

/// Whether `r`'s full scrollback shows terminal `t`'s newest output.
fn full_current(r: &RefRec, t: &Term) -> bool {
    let same = r.created_at == t.created_at;
    same && r.full.as_ref().is_some_and(|f| f.seq >= t.seq)
}

/// Takes, seals and puts one copy. Err only when the relay cannot be used now.
fn copy_one(cx: &Ctx, job: &Job, now: Instant) -> Result<(), SvcError> {
    let (host, vault) = (cx.host, cx.vault);
    let full = full_of(cx, job)?;
    let taken = now_ms();
    let at = |snap: &Snap| match snap.seq {
        Some(seq) if seq > job.term.seq => taken,
        _ => job.at,
    };
    let made = fitted(
        |lines| host.snapshot(&job.term.id, lines),
        |snap| vault.seal(&job.tag, &body_of(job, snap, at(snap), full.as_ref())),
    );
    let (sealed, snap) = match made {
        Ok(Some(made)) => made,
        Ok(None) => {
            failed(cx, job, now, TOO_LARGE);
            return Ok(());
        }
        Err(e) => {
            failed(cx, job, now, &e.message);
            return Ok(());
        }
    };
    let objs = full.as_ref().map(|f| f.ids.clone()).unwrap_or_default();
    match put_cas(vault, &job.tag, job.expect, &sealed, &objs) {
        Ok(ver) => {
            stored(cx, job, &snap, ver, at(&snap), full, now);
            Ok(())
        }
        Err(e) if relay_wide(&e) => Err(e),
        Err(e) => {
            failed(cx, job, now, &e.message);
            Ok(())
        }
    }
}

/// The full scrollback a copy lists: a new one when the job takes one and it changed (its objects
/// are put first), else the one the ref lists already. Over the `fullvt` budget, too large or not
/// put, the old one stays. Err only when the relay cannot be used now.
fn full_of(cx: &Ctx, job: &Job) -> Result<Option<FullRec>, SvcError> {
    let old = job.old_full.clone();
    if !job.full {
        return Ok(old);
    }
    let snap = match take_full(cx.host, &job.term.id) {
        Ok(Some(snap)) => snap,
        Ok(None) => return Ok(old),
        Err(e) => {
            note(cx.core, &mut lock(&cx.shelf.st), &e.message);
            return Ok(old);
        }
    };
    let plain = snap.vt.as_bytes();
    let o = full_o(plain);
    let seq = snap.seq.unwrap_or(job.term.seq).max(job.term.seq);
    if let Some(same) = old.as_ref().filter(|f| f.o == o) {
        // An unchanged snapshot keeps its objects.
        let kept = FullRec {
            seq,
            ..same.clone()
        };
        return Ok(Some(kept));
    }
    let size = plain.len() as u64;
    if !(cx.full_ok)(size) {
        let mut st = lock(&cx.shelf.st);
        st.over_budget = true;
        note(cx.core, &mut st, OVER_BUDGET);
        return Ok(old);
    }
    match cx.vault.put_blob(&o, plain) {
        Ok(ids) => {
            lock(&cx.shelf.st).over_budget = false;
            let full = FullRec {
                o,
                size,
                chunk: LIVE_CHUNK,
                lines: snap.lines,
                at: now_ms(),
                seq,
                ids,
            };
            Ok(Some(full))
        }
        Err(e) if relay_wide(&e) => Err(e),
        Err(e) => {
            note(cx.core, &mut lock(&cx.shelf.st), &e.message);
            Ok(old)
        }
    }
}

/// 3000 history lines, else 1000 when that is too large; None when even those are.
fn take_full(host: &dyn Host, id: &str) -> Result<Option<Snap>, SvcError> {
    let snap = host.snapshot(id, FULL_LINES)?;
    if snap.vt.len() <= FULL_MAX {
        return Ok(Some(snap));
    }
    let less = host.snapshot(id, FULL_LESS)?;
    Ok((less.vt.len() <= FULL_MAX).then_some(less))
}

/// A copy is on the relay.
fn stored(
    cx: &Ctx,
    job: &Job,
    snap: &Snap,
    ver: u64,
    at: u64,
    full: Option<FullRec>,
    now: Instant,
) {
    let t = &job.term;
    let seq = snap.seq.unwrap_or(t.seq).max(t.seq);
    let rec = RefRec {
        tag: job.tag.clone(),
        ver,
        created_at: t.created_at,
        seq,
        put: now_ms(),
        ws: t.ws.clone(),
        title: t.title.clone(),
        cwd: t.cwd.clone(),
        cols: snap.cols,
        rows: snap.rows,
        at,
        claude: t.claude.clone(),
        lines: snap.lines,
        full,
        closed: job.closed.clone(),
    };
    let mut st = lock(&cx.shelf.st);
    st.file.refs.insert(t.id.clone(), rec);
    if let Some(tr) = st.track.get_mut(&t.id) {
        if tr.created_at == t.created_at {
            if seq > tr.seq {
                tr.seq = seq;
                tr.out = now;
                tr.out_ms = at;
            }
            tr.dirty = None;
            tr.urgent = false;
            tr.retry = None;
            tr.copied = Some(now);
        }
    }
    st.status.detail.clear();
    save(cx.core, &st.file);
}

/// A copy failed: the terminal is tried again later (after 60 s, doubling up to 30 minutes).
fn failed(cx: &Ctx, job: &Job, now: Instant, why: &str) {
    let mut st = lock(&cx.shelf.st);
    if let Some(tr) = st.track.get_mut(&job.term.id) {
        let wait = match tr.retry {
            Some((_, w)) => (w * 2).min(RETRY_MAX),
            None => RETRY_FIRST,
        };
        tr.retry = Some((now + wait, wait));
    }
    note(cx.core, &mut st, why);
}

/// A put (listing `objs`) that takes the relay's version once when `expect` was stale.
fn put_cas(
    vault: &dyn Vault,
    tag: &str,
    expect: u64,
    sealed: &[u8],
    objs: &[String],
) -> Result<u64, SvcError> {
    let mut expect = expect;
    for _ in 0..2 {
        match vault.put_objs(tag, expect, sealed, objs)? {
            Ok(ver) => return Ok(ver),
            Err(current) => expect = current,
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

/// Puts the index when what it lists changed (at most every 15 s; a flush at once), and a week
/// after the last put. An empty index is put only to replace one.
fn put_index(cx: &Ctx, now: Instant, flush: bool) -> Result<(), SvcError> {
    let ms = now_ms();
    let (body, sig, expect) = {
        let st = lock(&cx.shelf.st);
        let f = &st.file;
        let entries = index_entries(&f.refs);
        let sig = entries_sig(&entries);
        let refresh = f.idx > 0 && ms.saturating_sub(f.idx_at) >= KEEPALIVE_MS;
        if (sig == f.idx_sig && !refresh) || (f.idx == 0 && entries.is_empty()) {
            return Ok(());
        }
        let last = st.idx_put;
        if !flush && last.is_some_and(|t| now.duration_since(t) < INDEX_GAP) {
            return Ok(());
        }
        let body = json!({"v": 1, "machine": cx.machine, "at": ms, "terms": entries});
        (json_bytes(&body), sig, f.idx)
    };
    let vault = cx.vault;
    let tag = vault.tag(&index_label(cx.machine));
    let sealed = vault.seal(&tag, &body);
    let put = sealed.and_then(|sealed| put_cas(vault, &tag, expect, &sealed, &[]));
    let mut st = lock(&cx.shelf.st);
    st.idx_put = Some(now);
    match put {
        Ok(ver) => {
            let f = &mut st.file;
            f.idx = ver;
            f.idx_tag = tag;
            f.idx_sig = sig;
            f.idx_at = ms;
            save(cx.core, &st.file);
            Ok(())
        }
        Err(e) if relay_wide(&e) => Err(e),
        Err(e) => {
            note(cx.core, &mut st, &e.message);
            Ok(())
        }
    }
}

/// The index's terminals: those with a copy on the relay, newest output first.
fn index_entries(refs: &BTreeMap<String, RefRec>) -> Vec<Entry> {
    let mut list = Vec::new();
    for (id, r) in refs {
        if r.put == 0 {
            continue;
        }
        let e = Entry {
            id: id.clone(),
            tag: r.tag.clone(),
            ws: r.ws.clone(),
            title: r.title.clone(),
            cwd: r.cwd.clone(),
            cols: r.cols,
            rows: r.rows,
            at: r.at,
            claude: r.claude.as_ref().map(Brief::of),
            lines: r.lines,
            has_full: r.full.is_some(),
            closed: r.closed.clone(),
        };
        list.push(e);
    }
    list.sort_by(|a, b| b.at.cmp(&a.at).then_with(|| a.id.cmp(&b.id)));
    list
}

/// A hash of what an index lists.
fn entries_sig(entries: &[Entry]) -> String {
    hex(&sha256(&json_bytes(&json!(entries))))
}

/// Turned off: the index and every terminal's ref are deleted (a few per look).
fn clear(core: &Core, sh: &Shelf, vault: &dyn Vault, net_ok: bool) -> Result<(), SvcError> {
    let pending = {
        let mut st = lock(&sh.st);
        st.adopted = false;
        if retire_all(&mut st.file) {
            save(core, &st.file);
        }
        !st.file.gone.is_empty()
    };
    if !pending || !net_ok {
        return Ok(());
    }
    drop_gone(core, sh, vault, DROPS_PER_PASS)
}

/// Every ref (the index first) is to be deleted; true when there was one.
fn retire_all(f: &mut ShelfFile) -> bool {
    let mut moved = false;
    if f.idx > 0 && !f.idx_tag.is_empty() {
        let tag = std::mem::take(&mut f.idx_tag);
        f.gone.retain(|g| g.tag != tag);
        let first = Gone {
            tag,
            ver: f.idx,
            ..Gone::default()
        };
        f.gone.insert(0, first);
        moved = true;
    }
    f.idx_tag.clear();
    f.idx = 0;
    f.idx_sig.clear();
    f.idx_at = 0;
    for rec in std::mem::take(&mut f.refs).into_values() {
        add_gone(f, rec.tag, rec.ver);
        moved = true;
    }
    moved
}

fn add_gone(f: &mut ShelfFile, tag: String, ver: u64) {
    if tag.is_empty() {
        return;
    }
    if let Some(g) = f.gone.iter_mut().find(|g| g.tag == tag) {
        g.ver = g.ver.max(ver);
        return;
    }
    let g = Gone {
        tag,
        ver,
        ..Gone::default()
    };
    f.gone.push(g);
}

/// Deletes refs that are to go (at most `limit`); a failed deletion waits 60 s, doubling up to
/// 30 minutes.
fn drop_gone(core: &Core, sh: &Shelf, vault: &dyn Vault, limit: usize) -> Result<(), SvcError> {
    let ms = now_ms();
    let todo: Vec<Gone> = {
        let st = lock(&sh.st);
        let due = st.file.gone.iter().filter(|g| g.next <= ms);
        due.take(limit).cloned().collect()
    };
    for g in todo {
        let done = match delete_ref(vault, &g) {
            Ok(()) => true,
            Err(e) if relay_wide(&e) => return Err(e),
            Err(_) => false,
        };
        let mut st = lock(&sh.st);
        let gone = &mut st.file.gone;
        if done {
            gone.retain(|x| x.tag != g.tag);
        } else if let Some(x) = gone.iter_mut().find(|x| x.tag == g.tag) {
            x.tries += 1;
            x.next = ms + drop_wait(x.tries);
        }
        save(core, &st.file);
    }
    Ok(())
}

fn drop_wait(tries: u32) -> u64 {
    (DROP_RETRY_MS << tries.min(5)).min(DROP_RETRY_MAX_MS)
}

/// Deletes one ref; one that is gone already counts as deleted.
fn delete_ref(vault: &dyn Vault, g: &Gone) -> Result<(), SvcError> {
    let mut expect = g.ver;
    for _ in 0..3 {
        if expect == 0 {
            match vault.get(&g.tag)? {
                Some((ver, _)) => expect = ver,
                None => return Ok(()),
            }
        }
        match vault.delete(&g.tag, expect) {
            Ok(()) => return Ok(()),
            Err(e) if matches!(e.code, "E_NOREF" | "E_NOTFOUND") => return Ok(()),
            Err(e) if e.code == "E_STALE" => expect = 0,
            Err(e) => return Err(e),
        }
    }
    Err(SvcError::new("E_STALE", STALE))
}

// ---- the copy --------------------------------------------------------------------------------

/// The sealed copy: 200 history lines, then 100, then the screen alone (from raw output: its
/// end, then less of it), the first that seals to at most 64 KiB; None when none does.
fn fitted<T, S>(mut take: T, seal: S) -> Result<Option<(Vec<u8>, Snap)>, SvcError>
where
    T: FnMut(u32) -> Result<Snap, SvcError>,
    S: Fn(&Snap) -> Result<Vec<u8>, SvcError>,
{
    let mut snap = take(LINES_FULL)?;
    let sealed = seal(&snap)?;
    if sealed.len() <= BODY_MAX {
        return Ok(Some((sealed, snap)));
    }
    if !snap.raw {
        snap = take(LINES_LESS)?;
        let sealed = seal(&snap)?;
        if sealed.len() <= BODY_MAX {
            return Ok(Some((sealed, snap)));
        }
    }
    let smaller = if snap.raw {
        raw_less(&snap)
    } else {
        screen_only(&snap)
    };
    let Some(smaller) = smaller else {
        return Ok(None);
    };
    let sealed = seal(&smaller)?;
    Ok((sealed.len() <= BODY_MAX).then_some((sealed, smaller)))
}

/// The plain body of a copy: `{v:1, id, ws, title, cwd, cols, rows, at, vt}`, and (2.4) `lines`,
/// `claude?`, `full?` and `closed?`.
fn body_of(job: &Job, snap: &Snap, at: u64, full: Option<&FullRec>) -> Vec<u8> {
    let t = &job.term;
    let mut body = json!({
        "v": 1,
        "id": t.id,
        "ws": t.ws,
        "title": t.title,
        "cwd": t.cwd,
        "cols": snap.cols,
        "rows": snap.rows,
        "at": at,
        "vt": snap.vt,
        "lines": snap.lines,
    });
    if let Some(c) = &t.claude {
        body["claude"] = c.body();
    }
    if let Some(f) = full {
        body["full"] = json!({"o": f.o, "size": f.size, "chunk": f.chunk, "lines": f.lines,
            "at": f.at});
    }
    if let Some(c) = &job.closed {
        body["closed"] = json!({"at": c.at, "why": c.why});
    }
    json_bytes(&body)
}

/// The screen alone: the history rows dropped (the cut is after the `rows`-th line end from the
/// end) and the pen and link of the dropped part carried over. None without history to drop.
fn screen_only(snap: &Snap) -> Option<Snap> {
    let rows = usize::try_from(snap.rows).ok()?.max(1);
    let cut = last_lines(&snap.vt, rows)?;
    Some(Snap {
        vt: cut,
        ..snap.clone()
    })
}

/// Less of a raw copy (None when it is short already).
fn raw_less(snap: &Snap) -> Option<Snap> {
    if snap.vt.len() <= RAW_LESS {
        return None;
    }
    Some(Snap {
        vt: tail(&snap.vt, RAW_LESS).to_string(),
        ..snap.clone()
    })
}

/// The end of `text`, at most `max` bytes, from a line start when there is one in it.
fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let end = text.get(start..).unwrap_or_default();
    match end.find('\n') {
        Some(i) if i + 1 < end.len() => end.get(i + 1..).unwrap_or(end),
        _ => end,
    }
}

/// The pen and hyperlink in effect at the end of `vt` (a snapshot's dropped history), as the
/// sequences that set them on a reset terminal. The snapshot changes the pen with SGR diffs (a
/// reset, `0`, to switch anything off) and links with OSC 8.
fn carried(vt: &str) -> String {
    let mut pen = Pen::default();
    let mut link = "";
    let mut rest = vt;
    while let Some(i) = rest.find('\x1b') {
        let after = rest.get(i + 1..).unwrap_or_default();
        if let Some(csi) = after.strip_prefix('[') {
            let Some(end) = csi.find(|c: char| ('@'..='~').contains(&c)) else {
                break;
            };
            if csi.get(end..=end) == Some("m") {
                pen.apply(csi.get(..end).unwrap_or_default());
            }
            rest = csi.get(end + 1..).unwrap_or_default();
        } else if let Some(osc) = after.strip_prefix("]8;") {
            let Some(end) = osc.find("\x1b\\") else {
                break;
            };
            let params = osc.get(..end).unwrap_or_default();
            let uri = params.split_once(';').map_or("", |(_, u)| u);
            link = if uri.is_empty() { "" } else { params };
            rest = osc.get(end + 2..).unwrap_or_default();
        } else {
            rest = after;
        }
    }
    let mut out = pen.sgr();
    if !link.is_empty() {
        out.push_str(&format!("\x1b]8;{link}\x1b\\"));
    }
    out
}

/// A pen as SGR diffs leave it: attributes, colours, underline colour (each as its parameters).
#[derive(Debug, Default)]
struct Pen {
    flags: BTreeSet<String>,
    fg: Option<String>,
    bg: Option<String>,
    ul: Option<String>,
}

impl Pen {
    /// One SGR parameter list (`1;38;5;3`, `0;4:3`, `58:2::1:2:3`).
    fn apply(&mut self, params: &str) {
        let parts: Vec<&str> = params.split(';').collect();
        let mut i = 0;
        while let Some(&p) = parts.get(i) {
            i += 1;
            match p {
                "" | "0" => *self = Pen::default(),
                "39" => self.fg = None,
                "49" => self.bg = None,
                "59" => self.ul = None,
                "38" | "48" => {
                    let n = match parts.get(i) {
                        Some(&"5") => 2,
                        Some(&"2") => 4,
                        _ => 0,
                    };
                    let end = (i + n).min(parts.len());
                    let color = parts.get(i - 1..end).unwrap_or_default().join(";");
                    i = end;
                    if p == "38" {
                        self.fg = Some(color);
                    } else {
                        self.bg = Some(color);
                    }
                }
                _ if p.starts_with("58") => self.ul = Some(p.to_string()),
                _ => match p.parse::<u16>() {
                    Ok(30..=37 | 90..=97) => self.fg = Some(p.to_string()),
                    Ok(40..=47 | 100..=107) => self.bg = Some(p.to_string()),
                    _ => {
                        self.flags.insert(p.to_string());
                    }
                },
            }
        }
    }

    /// The SGR that sets this pen on a reset terminal ("" for the plain pen).
    fn sgr(&self) -> String {
        let mut codes: Vec<&str> = self.flags.iter().map(String::as_str).collect();
        codes.extend(self.fg.as_deref());
        codes.extend(self.bg.as_deref());
        codes.extend(self.ul.as_deref());
        if codes.is_empty() {
            return String::new();
        }
        format!("\x1b[0;{}m", codes.join(";"))
    }
}

// ---- the terminal host and the relay ---------------------------------------------------------

/// The terminal host as a pass uses it (a fake one in the tests).
trait Host {
    /// The terminals both the services and the host list, with the host's newest `seq`.
    fn terms(&self) -> Result<Vec<Term>, SvcError>;
    /// `snapshot {sid, lines}`.
    fn snapshot(&self, id: &str, lines: u32) -> Result<Snap, SvcError>;
}

/// The relay's vault as the shelf uses it (a fake one in the tests).
trait Vault {
    /// The tag of a label ("" without the key).
    fn tag(&self, label: &str) -> String;
    fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError>;
    fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError>;
    /// The ref's version and sealed body; None when there is no such ref.
    fn get(&self, tag: &str) -> Result<Option<(u64, Vec<u8>)>, SvcError>;
    /// A put whose ref lists the objects `objs` (they are on the relay already).
    fn put_objs(&self, tag: &str, expect: u64, sealed: &[u8], objs: &[String]) -> Put;
    #[cfg(test)]
    fn put(&self, tag: &str, expect: u64, sealed: &[u8]) -> Put {
        self.put_objs(tag, expect, sealed, &[])
    }
    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError>;
    /// Puts the objects of blob `o` (those the relay lacks); returns their ids.
    fn put_blob(&self, o: &str, plain: &[u8]) -> Result<Vec<String>, SvcError>;
    /// Blob `o` from its objects; None when one is gone.
    fn get_blob(&self, o: &str, size: u64, chunk: u64) -> Result<Option<Vec<u8>>, SvcError>;
    /// `GET /sync/v1/vault`: who wrote each ref, and each computer's device.
    fn listing(&self) -> Result<VaultListing, SvcError>;
}

/// termpocket-ptyd through the services' host link.
struct PtyHost<'a>(&'a Arc<Core>);

impl Host for PtyHost<'_> {
    fn terms(&self) -> Result<Vec<Term>, SvcError> {
        let core = self.0;
        let fresh = core.host.call("list", Map::new(), HOST_WAIT, None);
        let fresh = fresh.map_err(|e| e.svc())?;
        let sessions = ptysess::list(core, None);
        let mut terms = terms_of(&sessions, &fresh);
        for t in &mut terms {
            enrich(core, t);
        }
        Ok(terms)
    }

    fn snapshot(&self, id: &str, lines: u32) -> Result<Snap, SvcError> {
        let args = ptyhost::args(json!({"sid": id, "lines": lines}));
        let r = self.0.host.call("snapshot", args, HOST_WAIT, None);
        let r = r.map_err(|e| e.svc())?;
        snap_of(&r).ok_or_else(|| SvcError::new("E_PTY", NO_SCREEN))
    }
}

/// A terminal's Claude with what only ptyd's `<data>/sessions/<uid>/meta.json` has (the flags,
/// the folder), and the folder Claude last worked in (C10.6).
fn enrich(core: &Arc<Core>, t: &mut Term) {
    let Some(c) = t.claude.as_mut() else {
        return;
    };
    if valid_sid(&t.uid) {
        let dir = core.data_dir.join("sessions").join(&t.uid);
        let meta = read_json(&dir.join("meta.json"));
        let ours = meta.as_ref().filter(|m| str_of(m, "uid") == t.uid);
        merge_disk(c, ours.and_then(|m| m.get("claude")));
    }
    if let Ok(Some(conv)) = crate::syncclaude::conv_of(core, &c.session_id, false) {
        if let Some(last) = conv.last_cwd {
            c.last_cwd = Some(clean_text(&last, CWD_MAX));
        }
    }
}

/// The relay through the engine (PROTOCOL.md §10.16), with the sync key (deleting needs none).
struct Relay<'a> {
    core: &'a Core,
    key: Option<Arc<SyncKey>>,
}

/// The relay with the sync key (E_SYNC_NOKEY without it).
fn keyed(core: &Core) -> Result<Relay<'_>, SvcError> {
    let key = syncstore::key(core)?;
    Ok(Relay {
        core,
        key: Some(key),
    })
}

impl Relay<'_> {
    fn sync_key(&self) -> Result<&SyncKey, SvcError> {
        let key = self.key.as_deref();
        key.ok_or_else(|| SvcError::new("E_SYNC_NOKEY", NO_KEY))
    }
}

impl Vault for Relay<'_> {
    fn tag(&self, label: &str) -> String {
        match &self.key {
            Some(key) => key.vault_tag(label),
            None => String::new(),
        }
    }

    fn seal(&self, tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
        syncfmt::seal_vault(self.sync_key()?, tag, plain)
    }

    fn open(&self, tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
        syncfmt::open_vault(self.sync_key()?, tag, sealed)
    }

    fn get(&self, tag: &str) -> Result<Option<(u64, Vec<u8>)>, SvcError> {
        let found = syncnet::vault_get(self.core, tag)?;
        Ok(found.map(|r| (r.ver, r.body)))
    }

    fn put_objs(&self, tag: &str, expect: u64, sealed: &[u8], objs: &[String]) -> Put {
        // The terminal shelf's refs are short refs (relay 1.5, C13).
        syncnet::vault_put_short(self.core, tag, expect, sealed, objs, &[])
    }

    fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
        syncnet::vault_delete(self.core, tag, expect)
    }

    fn put_blob(&self, o: &str, plain: &[u8]) -> Result<Vec<String>, SvcError> {
        let key = self.sync_key()?;
        let plan = syncfmt::plan_blob(key, o, plain.len() as u64, LIVE_CHUNK);
        let missing = syncnet::have(self.core, &plan.ids)?;
        for (i, id) in plan.ids.iter().enumerate() {
            if !missing.contains(id) {
                continue;
            }
            let i = u32::try_from(i).unwrap_or(u32::MAX);
            let raw = crate::syncup::chunk_of(plain, plan.chunk, i);
            let sealed = syncfmt::seal_chunk(key, &plan, i, raw);
            let sealed = sealed.map_err(|e| SvcError::new("E_IO", e))?;
            syncnet::put_obj(self.core, id, &sealed)?;
        }
        Ok(plan.ids)
    }

    fn get_blob(&self, o: &str, size: u64, chunk: u64) -> Result<Option<Vec<u8>>, SvcError> {
        let key = self.sync_key()?;
        let plan = syncfmt::plan_blob(key, o, size, chunk);
        crate::syncget::download(self.core, key, o, size, chunk, &plan.ids)
    }

    fn listing(&self) -> Result<VaultListing, SvcError> {
        syncnet::vault_listing(self.core)
    }
}

// ---- reading -----------------------------------------------------------------------------------

/// The terminals both the services and the host list: the services know the workspace, the host
/// the newest output position (it sends data only for attached terminals).
fn terms_of(sessions: &Value, fresh: &Value) -> Vec<Term> {
    let metas = fresh.get("sessions").unwrap_or(fresh);
    let metas = metas.as_array().map(Vec::as_slice).unwrap_or_default();
    let by_id: HashMap<&str, &Value> = metas.iter().map(|m| (str_of(m, "id"), m)).collect();
    let listed = sessions.as_array().map(Vec::as_slice).unwrap_or_default();
    let mut out = Vec::new();
    for s in listed {
        let id = str_of(s, "id");
        if !valid_sid(id) {
            continue;
        }
        let Some(meta) = by_id.get(id).copied() else {
            continue;
        };
        let exited = meta.get("exited").and_then(Value::as_bool) == Some(true);
        let dormant = meta.get("dormant").is_some_and(Value::is_object);
        let t = Term {
            id: id.to_string(),
            created_at: num(meta, "createdAt"),
            seq: num(meta, "seq").max(num(s, "seq")),
            ended: exited || dormant,
            ws: ws_of(s),
            title: title_of(meta),
            cwd: cwd_of(meta),
            uid: str_of(meta, "uid").to_string(),
            claude: meta.get("claude").and_then(ClaudeInfo::read),
        };
        out.push(t);
    }
    out
}

/// What only `meta.json` knows of a terminal's Claude (the flags, its folder), for the same
/// conversation.
fn merge_disk(c: &mut ClaudeInfo, disk: Option<&Value>) {
    let Some(d) = disk.filter(|d| str_of(d, "sessionId") == c.session_id) else {
        return;
    };
    if c.cwd.is_empty() {
        c.cwd = clean_text(str_of(d, "cwd"), CWD_MAX);
    }
    if c.config_dir.is_none() {
        if let Some(dir) = text(d, "configDir") {
            let dir = clean_text(dir, CWD_MAX);
            if let Some(name) = cfg_name_of(&dir) {
                c.cfg_name = name;
            }
            c.config_dir = Some(dir);
        }
    }
    if c.args.is_empty() {
        c.args = args_of(d.get("args"));
    }
}

/// Claude's carried flags: strings of at most 512 characters, at most 32.
fn args_of(v: Option<&Value>) -> Vec<String> {
    let list = v.and_then(Value::as_array).map(Vec::as_slice);
    let strings = list.unwrap_or_default().iter().filter_map(Value::as_str);
    let fit = strings.filter(|a| a.chars().count() <= ARG_MAX);
    fit.take(ARGS_MAX).map(str::to_string).collect()
}

/// A config dir's folder name (`.claude-a` of `/Users/me/.claude-a`).
fn cfg_name_of(dir: &str) -> Option<String> {
    let trimmed = dir.trim_end_matches(['/', '\\']);
    let name = trimmed.rsplit(['/', '\\']).next()?;
    valid_cfg_name(name).then(|| name.to_string())
}

fn valid_cfg_name(name: &str) -> bool {
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');
    (1..=CFG_NAME_MAX).contains(&name.len()) && name.bytes().all(ok)
}

/// Claude's session id: `^[0-9a-f-]{36}$`.
pub(crate) fn valid_uuid(id: &str) -> bool {
    let ok = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-');
    id.len() == 36 && id.bytes().all(ok)
}

/// The name a terminal shows: the user's (`titleSet`), else the program's, else the shell's.
fn title_of(m: &Value) -> String {
    let set = m.get("titleSet").and_then(Value::as_bool) == Some(true);
    let program = if set { None } else { text(m, "programTitle") };
    let named = program.or_else(|| text(m, "title"));
    let title = named.or_else(|| text(m, "shell")).unwrap_or("Terminal");
    clean_text(title, TITLE_MAX)
}

fn cwd_of(m: &Value) -> String {
    let cwd = text(m, "cwdNow").or_else(|| text(m, "cwd"));
    clean_text(cwd.unwrap_or_default(), CWD_MAX)
}

/// A string field, trimmed; None when it is missing or empty.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    let s = v.get(key).and_then(Value::as_str).map(str::trim);
    s.filter(|s| !s.is_empty())
}

/// A workspace id field (None when it is missing or not one).
fn ws_of(v: &Value) -> Option<String> {
    let ws = v.get("ws").and_then(Value::as_str);
    ws.filter(|w| valid_ws(w)).map(str::to_string)
}

/// An unsigned field, 0 when it is missing.
fn num(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

/// A `snapshot` answer: `{mode:"snapshot", snapshot:{vt, cols, rows}}` or `{mode:"raw", d}`.
fn snap_of(r: &Value) -> Option<Snap> {
    let seq = r.get("seq").and_then(Value::as_u64);
    match str_of(r, "mode") {
        "snapshot" => {
            let s = r.get("snapshot")?;
            Some(Snap {
                vt: s.get("vt")?.as_str()?.to_string(),
                cols: dim(Some(s), "cols", 80),
                rows: dim(Some(s), "rows", 24),
                raw: false,
                seq,
                lines: num(s, "lines"),
            })
        }
        "raw" => {
            let d = r.get("d")?.as_str()?;
            let session = r.get("session");
            Some(Snap {
                vt: tail(d, RAW_FULL).to_string(),
                cols: dim(session, "cols", 80),
                rows: dim(session, "rows", 24),
                raw: true,
                seq,
                lines: 0,
            })
        }
        _ => None,
    }
}

/// A terminal size field; `or` when it is missing or 0.
fn dim(v: Option<&Value>, key: &str, or: u64) -> u64 {
    let n = v.and_then(|v| v.get(key)).and_then(Value::as_u64);
    n.filter(|n| *n > 0).unwrap_or(or)
}

/// One terminal of an index or a copy (`tag` is checked only for an index).
fn entry_of(v: &Value, with_tag: bool) -> Option<Entry> {
    let id = str_of(v, "id");
    let tag = str_of(v, "tag");
    if !valid_sid(id) || (with_tag && !valid_tag(tag)) {
        return None;
    }
    Some(Entry {
        id: id.to_string(),
        tag: tag.to_string(),
        ws: ws_of(v),
        title: clean_text(str_of(v, "title"), TITLE_MAX),
        cwd: clean_text(str_of(v, "cwd"), CWD_MAX),
        cols: num(v, "cols").min(1000),
        rows: num(v, "rows").min(500),
        at: num(v, "at"),
        claude: v.get("claude").and_then(Brief::read),
        lines: num(v, "lines"),
        has_full: v.get("hasFull") == Some(&Value::Bool(true)) || v.get("full").is_some(),
        closed: v.get("closed").and_then(Closed::read),
    })
}

/// An index body of `machine` (None when it is not one).
fn parse_index(plain: &[u8], machine: &str) -> Option<Index> {
    let v: Value = serde_json::from_slice(plain).ok()?;
    if v.get("v").and_then(Value::as_u64) != Some(1) || str_of(&v, "machine") != machine {
        return None;
    }
    let list = v.get("terms").and_then(Value::as_array)?;
    let found = list.iter().filter_map(|t| entry_of(t, true));
    let terms = found.take(INDEX_MAX).collect();
    Some(Index {
        at: num(&v, "at"),
        terms,
    })
}

/// The body of terminal `id`'s copy, as `sync.shelf.get` answers it.
fn parse_term(plain: &[u8], id: &str) -> Option<Value> {
    let v: Value = serde_json::from_slice(plain).ok()?;
    if v.get("v").and_then(Value::as_u64) != Some(1) || str_of(&v, "id") != id {
        return None;
    }
    let vt = v.get("vt").and_then(Value::as_str)?;
    let mut out = entry_of(&v, false)?.listed();
    out["vt"] = Value::from(vt);
    if let Some(c) = v.get("claude").and_then(ClaudeInfo::read) {
        out["claude"] = c.body();
    }
    // Kept for `read_term` only (it answers `full` as a flag).
    if let Some(f) = v.get("full").filter(|f| valid_full_o(str_of(f, "o"))) {
        out["full"] = json!({"o": str_of(f, "o"), "size": num(f, "size"),
            "chunk": num(f, "chunk"), "lines": num(f, "lines"), "at": num(f, "at")});
    }
    Some(out)
}

fn shelf_label(machine: &str, sid: &str) -> String {
    format!("shelf\n{machine}\n{sid}")
}

fn index_label(machine: &str) -> String {
    format!("shelfidx\n{machine}")
}

/// A session id: `^[A-Za-z0-9_-]{1,64}$`.
fn valid_sid(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.bytes().all(is_id_byte)
}

/// A vault tag: 32 lowercase hex.
fn valid_tag(tag: &str) -> bool {
    tag.len() == 32 && tag.bytes().all(is_lower_hex)
}

// ---- shelf.json --------------------------------------------------------------------------------

fn file_path(core: &Core) -> PathBuf {
    syncstore::sync_dir(core).join(SHELF_FILE)
}

/// Reads `shelf.json` once.
fn load(core: &Core, st: &mut State) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    match load_json(&file_path(core)) {
        Ok(Some(v)) => st.file = serde_json::from_value(v).unwrap_or_default(),
        Ok(None) => {}
        Err(line) => core.log(&format!("shelf: {line}")),
    }
    st.file.v = 1;
}

fn write_file(core: &Core, f: &ShelfFile) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(f).unwrap_or_default();
    atomic_write(&file_path(core), &bytes)
}

/// Saves `shelf.json`; a failure is logged (the next change saves again).
fn save(core: &Core, f: &ShelfFile) {
    if let Err(e) = write_file(core, f) {
        let path = display(&file_path(core));
        core.log(&format!("shelf: could not save {path}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::{test_core, TEST_MACHINE};
    use crate::syncnet::{VaultEntry, VaultMachine};
    use tokio::sync::mpsc::unbounded_channel;

    const WS: &str = "0123456789abcdef";
    const PEER: &str = "01PEERMACHINE0000000000000";
    const OTHER: &str = "01OTHERMACHINE000000000000";
    const TAG: &str = "0123456789abcdef0123456789abcdef";
    const SID: &str = "0123abcd-0000-4000-8000-0123456789ab";

    fn term(id: &str, created_at: u64, seq: u64) -> Term {
        Term {
            id: id.to_string(),
            created_at,
            seq,
            ended: false,
            ws: Some(WS.to_string()),
            title: format!("title {id}"),
            cwd: "/work".to_string(),
            uid: format!("u{id}"),
            claude: None,
        }
    }

    /// Terminals, each drawing "screen of <id>" (with the line count asked for, from 1000 on).
    #[derive(Default)]
    struct FakeHost {
        terms: Mutex<Vec<Term>>,
        /// The line counts asked for.
        asked: Mutex<Vec<u32>>,
    }

    impl Host for FakeHost {
        fn terms(&self) -> Result<Vec<Term>, SvcError> {
            Ok(self.terms.lock().unwrap().clone())
        }

        fn snapshot(&self, id: &str, lines: u32) -> Result<Snap, SvcError> {
            self.asked.lock().unwrap().push(lines);
            let terms = self.terms.lock().unwrap();
            let seq = terms.iter().find(|t| t.id == id).map(|t| t.seq);
            let vt = if lines >= FULL_LESS {
                format!("{lines} lines of {id} at {}", seq.unwrap_or(0))
            } else {
                format!("screen of {id}")
            };
            Ok(Snap {
                vt,
                cols: 80,
                rows: 24,
                raw: false,
                seq,
                lines: u64::from(lines.min(120)),
            })
        }
    }

    /// A vault in memory: a tag is a hash of its label, sealing changes nothing.
    #[derive(Default)]
    struct FakeVault {
        refs: Mutex<HashMap<String, (u64, Vec<u8>)>>,
        last_ver: Mutex<u64>,
        /// Every put fails with this code.
        fail: Mutex<Option<&'static str>>,
        /// The objects each ref lists, the blobs (by name) and how many were put.
        objs: Mutex<HashMap<String, Vec<String>>>,
        blobs: Mutex<HashMap<String, Vec<u8>>>,
        blob_puts: Mutex<u32>,
        listing: Mutex<VaultListing>,
        /// The listing cannot be read.
        listing_down: Mutex<bool>,
    }

    impl FakeVault {
        fn body(&self, tag: &str) -> Option<Value> {
            let refs = self.refs.lock().unwrap();
            let (_, body) = refs.get(tag)?;
            serde_json::from_slice(body).ok()
        }

        fn count(&self) -> usize {
            self.refs.lock().unwrap().len()
        }
    }

    impl Vault for FakeVault {
        fn tag(&self, label: &str) -> String {
            hex(&sha256(label.as_bytes())).chars().take(32).collect()
        }

        fn seal(&self, _tag: &str, plain: &[u8]) -> Result<Vec<u8>, SvcError> {
            Ok(plain.to_vec())
        }

        fn open(&self, _tag: &str, sealed: &[u8]) -> Result<Vec<u8>, SvcError> {
            Ok(sealed.to_vec())
        }

        fn get(&self, tag: &str) -> Result<Option<(u64, Vec<u8>)>, SvcError> {
            Ok(self.refs.lock().unwrap().get(tag).cloned())
        }

        fn put_objs(&self, tag: &str, expect: u64, sealed: &[u8], objs: &[String]) -> Put {
            if let Some(code) = *self.fail.lock().unwrap() {
                return Err(SvcError::new(code, "refused"));
            }
            let mut refs = self.refs.lock().unwrap();
            let current = refs.get(tag).map_or(0, |r| r.0);
            if current != expect {
                return Ok(Err(current));
            }
            let mut last = self.last_ver.lock().unwrap();
            *last += 1;
            refs.insert(tag.to_string(), (*last, sealed.to_vec()));
            let listed = objs.to_vec();
            self.objs.lock().unwrap().insert(tag.to_string(), listed);
            Ok(Ok(*last))
        }

        fn put_blob(&self, o: &str, plain: &[u8]) -> Result<Vec<String>, SvcError> {
            *self.blob_puts.lock().unwrap() += 1;
            let plain = plain.to_vec();
            self.blobs.lock().unwrap().insert(o.to_string(), plain);
            Ok(vec![hex(&sha256(o.as_bytes()))])
        }

        fn get_blob(&self, o: &str, _size: u64, _chunk: u64) -> Result<Option<Vec<u8>>, SvcError> {
            Ok(self.blobs.lock().unwrap().get(o).cloned())
        }

        fn listing(&self) -> Result<VaultListing, SvcError> {
            if *self.listing_down.lock().unwrap() {
                return Err(SvcError::new("E_NET", "relay unreachable"));
            }
            Ok(self.listing.lock().unwrap().clone())
        }

        fn delete(&self, tag: &str, expect: u64) -> Result<(), SvcError> {
            let mut refs = self.refs.lock().unwrap();
            match refs.get(tag).map(|r| r.0) {
                None => Err(SvcError::new("E_NOREF", "no such ref")),
                Some(ver) if ver != expect => Err(SvcError::new("E_STALE", "stale")),
                Some(_) => {
                    refs.remove(tag);
                    Ok(())
                }
            }
        }
    }

    struct Rig {
        core: Arc<Core>,
        base: PathBuf,
        sh: Shelf,
        host: FakeHost,
        vault: FakeVault,
    }

    fn rig(name: &str, terms: Vec<Term>) -> Rig {
        let (core, base) = test_core(name);
        let host = FakeHost {
            terms: Mutex::new(terms),
            ..FakeHost::default()
        };
        Rig {
            core,
            base,
            sh: Shelf::default(),
            host,
            vault: FakeVault::default(),
        }
    }

    /// One pass with the fakes.
    fn pass(t: &Rig, now: Instant, flush: bool) -> Result<(), SvcError> {
        let mode = Mode {
            flush,
            ..Mode::default()
        };
        pass_mode(t, now, mode, true)
    }

    /// One pass for `mode`; `budget`: the full scrollback fits today's budget.
    fn pass_mode(t: &Rig, now: Instant, mode: Mode, budget: bool) -> Result<(), SvcError> {
        let full_ok = move |_: u64| budget;
        let cx = Ctx {
            core: &t.core,
            shelf: &t.sh,
            host: &t.host,
            vault: &t.vault,
            machine: TEST_MACHINE,
            kid: "kid1",
            full_ok: &full_ok,
        };
        run_pass(&cx, now, mode)
    }

    fn no_conv(_: &str) -> Option<Value> {
        None
    }

    fn shelf_tag(t: &Rig, sid: &str) -> String {
        t.vault.tag(&shelf_label(TEST_MACHINE, sid))
    }

    fn index_body(t: &Rig) -> Value {
        let tag = t.vault.tag(&index_label(TEST_MACHINE));
        t.vault.body(&tag).unwrap()
    }

    fn ids(index: &Value) -> Vec<String> {
        let terms = index["terms"].as_array().unwrap();
        terms.iter().map(|e| str_of(e, "id").to_string()).collect()
    }

    fn ver_of(t: &Rig, sid: &str) -> u64 {
        let refs = t.vault.refs.lock().unwrap();
        refs[&shelf_tag(t, sid)].0
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn copies_follow_the_cadence() {
        let t0 = Instant::now();
        let mut tr = Track::new(&term("p1", 1, 1), None, t0, 0);
        assert!(!tr.due(t0 + secs(14), false), "not quiet yet");
        assert!(tr.due(t0 + secs(15), false), "15 s of quiet");
        // Copied at 15 s; output at 20 s, then quiet: the copy waits for the spacing.
        tr.dirty = None;
        tr.copied = Some(t0 + secs(15));
        tr.look(&term("p1", 1, 2), t0 + secs(20), 0);
        assert!(!tr.due(t0 + secs(40), false), "quiet, but not 60 s apart");
        assert!(tr.due(t0 + secs(75), false));
        // Output every 5 s from 105 s on: never quiet, the copy comes 5 minutes after it began.
        tr.dirty = None;
        tr.copied = Some(t0 + secs(100));
        for n in 0..=60 {
            let at = t0 + secs(105 + 5 * n);
            tr.look(&term("p1", 1, 100 + n), at, 0);
            assert_eq!(tr.due(at, false), n == 60, "{n}");
        }
        // An exit: at once, unless a failed copy waits (a flush does not wait).
        tr.dirty = None;
        tr.copied = Some(t0 + secs(405));
        let mut ended = term("p1", 1, 200);
        ended.ended = true;
        tr.look(&ended, t0 + secs(406), 0);
        assert!(tr.urgent);
        assert!(tr.due(t0 + secs(406), false));
        tr.retry = Some((t0 + secs(500), RETRY_FIRST));
        assert!(!tr.due(t0 + secs(406), false));
        assert!(tr.due(t0 + secs(406), true));
        // Nothing moved since the last copy: nothing is due, not even on quit.
        tr.dirty = None;
        assert!(!tr.due(t0 + secs(999), true));
    }

    #[test]
    fn a_copy_on_the_relay_is_current_until_the_output_moves() {
        let t0 = Instant::now();
        let rec = RefRec {
            created_at: 1,
            seq: 5,
            put: 9,
            at: 7,
            ..RefRec::default()
        };
        let tr = Track::new(&term("p1", 1, 5), Some(&rec), t0, 1000);
        assert!(tr.dirty.is_none());
        assert_eq!(tr.out_ms, 7, "its output time is the copy's");
        let tr = Track::new(&term("p1", 1, 6), Some(&rec), t0, 1000);
        assert!(tr.dirty.is_some(), "new output");
        assert_eq!(tr.out_ms, 1000);
        let tr = Track::new(&term("p1", 2, 5), Some(&rec), t0, 1000);
        assert!(tr.dirty.is_some(), "another session under the id");
    }

    /// What `fitted` makes when the 200-line snapshot is `full` and the 100-line one `less`
    /// (sealing is `vt` as is), and the line counts it asked for.
    fn fit(full: &Snap, less: &Snap) -> (Option<Snap>, Vec<u32>) {
        let mut asked = Vec::new();
        let take = |n: u32| {
            asked.push(n);
            let s = if n == LINES_FULL { full } else { less };
            Ok(s.clone())
        };
        let seal = |s: &Snap| Ok(s.vt.as_bytes().to_vec());
        let made = fitted(take, seal).unwrap();
        (made.map(|(_, s)| s), asked)
    }

    fn snap(vt: &str, raw: bool) -> Snap {
        Snap {
            vt: vt.to_string(),
            cols: 80,
            rows: 2,
            raw,
            seq: Some(1),
            lines: 0,
        }
    }

    #[test]
    fn a_large_copy_falls_back_to_fewer_lines_then_the_screen() {
        let big = "y".repeat(BODY_MAX + 1);
        let small = snap("small", false);
        let (made, asked) = fit(&small, &small);
        assert_eq!(made, Some(small.clone()), "200 lines fit");
        assert_eq!(asked, [LINES_FULL]);
        let (made, asked) = fit(&snap(&big, false), &small);
        assert_eq!(made, Some(small), "100 lines fit");
        assert_eq!(asked, [LINES_FULL, LINES_LESS]);
        // Still too large: the screen alone (2 rows), with the pen of the history.
        let both = snap(&format!("{big}\r\n\x1b[1mold\r\nrow 1\r\nrow 2"), false);
        let (made, asked) = fit(&snap(&big, false), &both);
        assert_eq!(made.unwrap().vt, "\x1b[0;1mrow 1\r\nrow 2");
        assert_eq!(asked, [LINES_FULL, LINES_LESS]);
        // A screen too large by itself: no copy.
        let wide = snap(&format!("a\r\n{big}\r\nb"), false);
        assert_eq!(fit(&wide, &wide).0, None);
        // Raw output: no 100 lines to ask for, then less of its end.
        let raw = snap(&format!("{big}\nlast line"), true);
        let (made, asked) = fit(&raw, &raw);
        assert_eq!(made.unwrap().vt, "last line");
        assert_eq!(asked, [LINES_FULL]);
    }

    #[test]
    fn the_screen_alone_keeps_the_pen_and_the_link() {
        let vt = "a\r\n\x1b[1;31mb\x1b]8;id=1;https://x/\x1b\\c\r\nd\r\ne";
        let cut = screen_only(&snap(vt, false)).unwrap();
        let want = "\x1b[0;1;31m\x1b]8;id=1;https://x/\x1b\\d\r\ne";
        assert_eq!(cut.vt, want);
        assert_eq!(cut.rows, 2);
        assert_eq!(carried("\x1b[1m\x1b[0;32mx"), "\x1b[0;32m", "a reset");
        assert_eq!(carried("\x1b[38;5;208;4:3mx\x1b[39m"), "\x1b[0;4:3m");
        let closed = "\x1b[48;2;1;2;3m\x1b]8;id=2;u\x1b\\x\x1b]8;;\x1b\\";
        assert_eq!(carried(closed), "\x1b[0;48;2;1;2;3m");
        assert_eq!(carried("\x1b[7m\x1b[mplain\x1b[?25h"), "");
        assert_eq!(screen_only(&snap("x\r\ny", false)), None, "no history");
    }

    #[test]
    fn a_pass_copies_indexes_and_removes() {
        let t = rig("shelf-pass", vec![term("p1", 10, 5), term("p2", 20, 7)]);
        let t0 = Instant::now();
        pass(&t, t0, true).unwrap();
        assert_eq!(t.vault.count(), 3, "two copies and the index");
        let copy = t.vault.body(&shelf_tag(&t, "p2")).unwrap();
        assert_eq!(copy["v"], 1);
        assert_eq!(copy["id"], "p2");
        assert_eq!(copy["ws"], WS);
        assert_eq!(copy["vt"], "screen of p2");
        let index = index_body(&t);
        assert_eq!(index["machine"], TEST_MACHINE);
        assert_eq!(ids(&index), ["p1", "p2"]);
        assert_eq!(index["terms"][0]["tag"], shelf_tag(&t, "p1"));
        let saved = read_json(&file_path(&t.core)).unwrap();
        assert_eq!(saved["refs"]["p1"]["tag"], shelf_tag(&t, "p1"));
        // What another computer reads.
        let answer = read_list(&t.sh, &t.vault, TEST_MACHINE, &no_conv).unwrap();
        assert_eq!(answer["machineId"], TEST_MACHINE);
        assert_eq!(answer["terms"][1]["title"], "title p2");
        assert!(answer["terms"][1].get("tag").is_none());
        let opts = GetOpts::default();
        let one = read_term(&t.sh, &t.vault, TEST_MACHINE, "p2", opts).unwrap();
        assert_eq!(one["vt"], "screen of p2");
        let e = read_term(&t.sh, &t.vault, TEST_MACHINE, "p9", opts).unwrap_err();
        assert_eq!(e.code, "E_NOTFOUND");
        let none = read_list(&t.sh, &t.vault, OTHER, &no_conv).unwrap();
        assert_eq!(none["terms"], json!([]));
        assert_eq!(none["at"], Value::Null);
        // p2 ends: its copy and its index entry go.
        t.host.terms.lock().unwrap().retain(|x| x.id == "p1");
        pass(&t, t0, true).unwrap();
        assert_eq!(t.vault.count(), 2, "p2's copy is deleted");
        assert!(t.vault.body(&shelf_tag(&t, "p2")).is_none());
        assert_eq!(ids(&index_body(&t)), ["p1"]);
        assert!(lock(&t.sh.st).file.gone.is_empty());
        // New output: copied once it has been quiet for 15 s, 60 s after the last copy.
        let v1 = ver_of(&t, "p1");
        t.host.terms.lock().unwrap()[0].seq = 9;
        pass(&t, t0 + secs(1), false).unwrap();
        assert_eq!(ver_of(&t, "p1"), v1, "not quiet yet");
        pass(&t, t0 + secs(70), false).unwrap();
        assert!(ver_of(&t, "p1") > v1);
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn only_the_32_newest_terminals_are_kept() {
        let mut many = Vec::new();
        for i in 0..33 {
            many.push(term(&format!("p{i}"), 100 + i, 1));
        }
        let t = rig("shelf-32", many);
        pass(&t, Instant::now(), true).unwrap();
        assert_eq!(t.vault.count(), 33, "32 copies and the index");
        assert_eq!(index_body(&t)["terms"].as_array().unwrap().len(), 32);
        assert!(t.vault.body(&shelf_tag(&t, "p0")).is_none(), "the oldest");
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn a_relay_that_lost_the_shelf_gets_it_again() {
        let t = rig("shelf-lost", vec![term("p1", 10, 5)]);
        let t0 = Instant::now();
        pass(&t, t0, true).unwrap();
        assert_eq!(t.vault.count(), 2);
        t.vault.refs.lock().unwrap().clear();
        lock(&t.sh.st).adopted = false;
        pass(&t, t0, true).unwrap();
        assert_eq!(t.vault.count(), 2, "the copy and the index again");
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn a_new_hello_reads_the_index_without_putting_it_again() {
        let t = rig("shelf-hello", vec![term("p1", 10, 5)]);
        let t0 = Instant::now();
        pass(&t, t0, true).unwrap();
        let tag = t.vault.tag(&index_label(TEST_MACHINE));
        let ver = t.vault.refs.lock().unwrap()[&tag].0;
        lock(&t.sh.st).adopted = false;
        pass(&t, t0, true).unwrap();
        assert_eq!(t.vault.refs.lock().unwrap()[&tag].0, ver, "the same list");
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn an_error_is_not_kept_once_the_shelf_works_again() {
        let (core, base) = test_core("shelf-settle");
        let sh = Shelf::default();
        let off = SvcError::new("E_SYNC_OFFLINE", "your server cannot be reached");
        settle(&core, &sh, Err(off), true);
        assert_eq!(lock(&sh.st).status.state, "offline");
        settle(&core, &sh, Ok(()), true);
        let on = Status {
            state: "on",
            detail: String::new(),
        };
        assert_eq!(lock(&sh.st).status, on);
        note(&core, &mut lock(&sh.st), "refused");
        settle(&core, &sh, Ok(()), true);
        let detail = lock(&sh.st).status.detail.clone();
        assert!(detail.ends_with("refused"), "a copy's failure stays");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_stale_version_is_replaced_and_unknown_refs_go() {
        let t = rig("shelf-stale", vec![term("p1", 10, 5)]);
        let tag = shelf_tag(&t, "p1");
        assert_eq!(t.vault.put(&tag, 0, b"old").unwrap(), Ok(1));
        // An index from a lost shelf.json lists a terminal that is gone.
        let gone = shelf_tag(&t, "p7");
        assert_eq!(t.vault.put(&gone, 0, b"old").unwrap(), Ok(2));
        let entry = json!({"id": "p7", "tag": gone});
        let index = json!({"v": 1, "machine": TEST_MACHINE, "terms": [entry]});
        let index_tag = t.vault.tag(&index_label(TEST_MACHINE));
        let body = json_bytes(&index);
        assert_eq!(t.vault.put(&index_tag, 0, &body).unwrap(), Ok(3));
        pass(&t, Instant::now(), true).unwrap();
        assert_eq!(t.vault.body(&tag).unwrap()["vt"], "screen of p1");
        assert!(t.vault.body(&gone).is_none());
        assert_eq!(ids(&index_body(&t)), ["p1"]);
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn failures_wait_or_stop_the_pass() {
        let t = rig("shelf-fail", vec![term("p1", 10, 5)]);
        *t.vault.fail.lock().unwrap() = Some("E_TOOBIG");
        let t0 = Instant::now();
        pass(&t, t0, false).unwrap();
        pass(&t, t0 + secs(20), false).unwrap();
        {
            let st = lock(&t.sh.st);
            assert_eq!(st.track["p1"].retry.unwrap().1, RETRY_FIRST);
            assert!(st.status.detail.ends_with("refused"));
        }
        *t.vault.fail.lock().unwrap() = Some("E_SYNC_OFFLINE");
        let e = pass(&t, t0 + secs(90), false).unwrap_err();
        assert_eq!(halt_for(e.code, 0), ("offline", Some(secs(60))));
        assert_eq!(halt_for(e.code, 1), ("offline", Some(secs(300))));
        assert_eq!(halt_for("E_RELAY_OLD", 0).0, "old");
        assert!(!relay_wide(&SvcError::new("E_TOOBIG", "x")));
        assert_eq!(t.vault.count(), 0);
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn turning_the_shelf_off_deletes_every_ref() {
        let t = rig("shelf-off", vec![term("p1", 10, 5), term("p2", 20, 5)]);
        pass(&t, Instant::now(), true).unwrap();
        assert_eq!(t.vault.count(), 3);
        clear(&t.core, &t.sh, &t.vault, true).unwrap();
        assert_eq!(t.vault.count(), 0);
        {
            let st = lock(&t.sh.st);
            assert!(st.file.refs.is_empty() && st.file.gone.is_empty());
            assert_eq!(st.file.idx, 0);
        }
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn terminals_take_the_host_seq_and_the_shown_title() {
        let sessions = json!([
            {"id": "p1", "ws": WS, "seq": 9, "createdAt": 5},
            {"id": "p2", "ws": "nope", "seq": 1, "createdAt": 6},
            {"id": "p3", "ws": null, "seq": 1, "createdAt": 7}
        ]);
        let fresh = json!({"sessions": [
            {"id": "p1", "seq": 12, "createdAt": 5, "title": "zsh", "titleSet": true,
             "programTitle": "vim", "cwd": "/a", "cwdNow": "/b"},
            {"id": "p2", "seq": 1, "createdAt": 6, "title": "", "shell": "bash",
             "dormant": {"endedAt": 1}},
            {"id": "p4", "seq": 1, "createdAt": 8, "title": "x"}
        ], "nextId": 5});
        let terms = terms_of(&sessions, &fresh);
        let listed: Vec<&str> = terms.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(
            listed,
            ["p1", "p2"],
            "p3 is not in the host, p4 not in the services"
        );
        assert_eq!(terms[0].seq, 12);
        assert_eq!(terms[0].title, "zsh", "the user's name");
        assert_eq!(terms[0].cwd, "/b");
        assert_eq!(terms[0].ws.as_deref(), Some(WS));
        assert!(!terms[0].ended);
        assert_eq!(terms[1].title, "bash");
        assert!(terms[1].ended, "dormant");
        assert_eq!(terms[1].ws, None);
        let meta = json!({"title": "zsh", "programTitle": "vim"});
        assert_eq!(title_of(&meta), "vim", "the program's title");
        let answer = json!({"seq": 4, "mode": "snapshot",
            "snapshot": {"vt": "hi", "cols": 100, "rows": 30}});
        let got = snap_of(&answer).unwrap();
        assert_eq!((got.cols, got.rows, got.seq), (100, 30, Some(4)));
    }

    #[test]
    fn bodies_that_do_not_fit_are_refused() {
        let index = json!({"v": 1, "machine": TEST_MACHINE, "at": 5, "terms": [
            {"id": "p1", "tag": TAG, "ws": WS, "title": "t\u{7}x", "cwd": "/w", "cols": 80,
             "rows": 24, "at": 4},
            {"id": "p2", "tag": "short"},
            {"id": "../x", "tag": TAG}
        ]});
        let got = parse_index(&json_bytes(&index), TEST_MACHINE).unwrap();
        assert_eq!(got.at, 5);
        assert_eq!(got.terms.len(), 1, "bad tags and ids are left out");
        assert_eq!(got.terms[0].title, "tx", "no control characters");
        assert!(parse_index(&json_bytes(&index), OTHER).is_none());
        let newer = json!({"v": 2, "machine": TEST_MACHINE, "terms": []});
        assert!(parse_index(&json_bytes(&newer), TEST_MACHINE).is_none());
        let copy = json!({"v": 1, "id": "p1", "ws": null, "title": "t", "cwd": "/w",
            "cols": 80, "rows": 24, "at": 4, "vt": "hello"});
        let got = parse_term(&json_bytes(&copy), "p1").unwrap();
        assert_eq!(got["vt"], "hello");
        assert_eq!(got["ws"], Value::Null);
        assert!(got.get("tag").is_none());
        assert!(parse_term(&json_bytes(&copy), "p2").is_none());
    }

    #[test]
    fn a_push_for_a_shelf_read_here_is_told_once() {
        let (core, base) = test_core("shelf-push");
        let (tx, mut rx) = unbounded_channel::<String>();
        core.add_link(tx);
        let sh = shelf_of(&core);
        {
            let mut st = lock(&sh.st);
            remember(&mut st, TAG, PEER);
            st.lists
                .insert(PEER.to_string(), (Instant::now(), json!({})));
            st.listing = Some((Instant::now(), Arc::new(VaultListing::default())));
        }
        let push = json!({"op": "sync.vault", "tag": TAG, "ver": 3, "dev": "s_0"});
        let other = json!({"op": "sync.vault", "tag": "f".repeat(32), "ver": 1});
        on_vault(&core, &other);
        assert!(lock(&sh.st).listing.is_some(), "not a shelf ref read here");
        on_vault(&core, &push);
        on_vault(&core, &push);
        assert!(lock(&sh.st).lists.is_empty(), "the list is read again");
        assert!(lock(&sh.st).listing.is_none(), "and who wrote its refs");
        std::thread::sleep(Duration::from_millis(900));
        let line: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(line["ev"], "sync.shelf.changed");
        assert_eq!(line["p"]["machineId"], PEER);
        assert!(rx.try_recv().is_err(), "one event for both pushes");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_setting_is_kept_and_answered() {
        let (core, base) = test_core("shelf-set");
        assert_eq!(set(&core, &json!({})).unwrap_err().code, "E_BADPARAM");
        let off = set(&core, &json!({"on": false})).unwrap();
        assert_eq!(off, json!({"on": false, "state": "off"}));
        let saved = read_json(&file_path(&core)).unwrap();
        assert_eq!(saved["on"], false);
        let on = set(&core, &json!({"on": true})).unwrap();
        assert_eq!(on, json!({"on": true, "state": "starting"}));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn every_core_has_its_own_shelf() {
        let (a, base_a) = test_core("shelf-reg-a");
        let (b, base_b) = test_core("shelf-reg-b");
        assert!(Arc::ptr_eq(&shelf_of(&a), &shelf_of(&a)));
        assert!(!Arc::ptr_eq(&shelf_of(&a), &shelf_of(&b)));
        let _ = std::fs::remove_dir_all(&base_a);
        let _ = std::fs::remove_dir_all(&base_b);
    }

    fn claude_term(id: &str) -> Term {
        let mut t = term(id, 10, 5);
        t.claude = Some(ClaudeInfo {
            session_id: SID.to_string(),
            running: true,
            config_dir: Some("/home/me/.claude-a".to_string()),
            cfg_name: ".claude-a".to_string(),
            cwd: "/work".to_string(),
            last_cwd: Some("/work/wt".to_string()),
            args: vec!["--model".to_string(), "opus".to_string()],
        });
        t
    }

    fn full_mode() -> Mode {
        Mode {
            flush: true,
            closing: None,
            full: true,
        }
    }

    #[test]
    fn a_copy_carries_claude_lines_full_and_closed() {
        let t = rig("shelf-c7", vec![claude_term("p1")]);
        let t0 = Instant::now();
        pass(&t, t0, true).unwrap();
        let tag = shelf_tag(&t, "p1");
        let copy = t.vault.body(&tag).unwrap();
        assert_eq!(copy["v"], 1);
        // The inline copy keeps the 2.3 fit.
        assert_eq!(copy["vt"], "screen of p1");
        assert_eq!(copy["lines"], 120);
        assert_eq!(copy["claude"]["sessionId"], SID);
        assert_eq!(copy["claude"]["cfgName"], ".claude-a");
        assert_eq!(copy["claude"]["configDir"], "/home/me/.claude-a");
        assert_eq!(copy["claude"]["lastCwd"], "/work/wt");
        assert_eq!(copy["claude"]["args"], json!(["--model", "opus"]));
        let o = full_o(b"3000 lines of p1 at 5");
        assert_eq!(copy["full"]["o"], o.as_str());
        assert_eq!(copy["full"]["lines"], 120);
        assert_eq!(copy["full"]["chunk"], LIVE_CHUNK);
        assert!(copy.get("closed").is_none());
        // The ref lists its objects.
        let objs = t.vault.objs.lock().unwrap()[&tag].len();
        assert_eq!(objs, 1);
        let entry = &index_body(&t)["terms"][0];
        let brief = json!({"sessionId": SID, "running": true, "cfgName": ".claude-a"});
        assert_eq!(entry["claude"], brief);
        assert_eq!(entry["hasFull"], true);
        assert_eq!(entry["lines"], 120);
        // A closing flush: every copy says so, with the same full scrollback.
        let closing = Mode {
            flush: true,
            closing: Some("sleep"),
            full: false,
        };
        pass_mode(&t, t0, closing, true).unwrap();
        let copy = t.vault.body(&tag).unwrap();
        assert_eq!(copy["closed"]["why"], "sleep");
        assert_eq!(copy["full"]["o"], o.as_str());
        assert_eq!(*t.vault.blob_puts.lock().unwrap(), 1);
        assert_eq!(index_body(&t)["terms"][0]["closed"]["why"], "sleep");
        // The next normal copy clears it.
        t.host.terms.lock().unwrap()[0].seq = 6;
        pass(&t, t0 + secs(100), false).unwrap();
        pass(&t, t0 + secs(200), false).unwrap();
        let copy = t.vault.body(&tag).unwrap();
        assert!(copy.get("closed").is_none());
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn the_full_scrollback_follows_exit_quit_and_the_budget() {
        let t = rig("shelf-full", vec![term("p1", 10, 5)]);
        let t0 = Instant::now();
        let tag = shelf_tag(&t, "p1");
        let puts = || *t.vault.blob_puts.lock().unwrap();
        // Over the budget: the copy goes without it.
        let flush = Mode {
            flush: true,
            ..Mode::default()
        };
        pass_mode(&t, t0, flush, false).unwrap();
        assert!(t.vault.body(&tag).unwrap().get("full").is_none());
        assert_eq!(puts(), 0);
        assert!(lock(&t.sh.st).over_budget);
        // Quit/Exit: every full scrollback that is not current, once.
        pass_mode(&t, t0, full_mode(), true).unwrap();
        let o = full_o(b"3000 lines of p1 at 5");
        assert_eq!(t.vault.body(&tag).unwrap()["full"]["o"], o.as_str());
        assert_eq!(puts(), 1);
        assert!(!lock(&t.sh.st).over_budget);
        pass_mode(&t, t0, full_mode(), true).unwrap();
        assert_eq!(puts(), 1, "current");
        // New output: the copy keeps the old one within 30 minutes …
        t.host.terms.lock().unwrap()[0].seq = 6;
        pass(&t, t0 + secs(100), false).unwrap();
        pass(&t, t0 + secs(200), false).unwrap();
        assert_eq!(t.vault.body(&tag).unwrap()["full"]["o"], o.as_str());
        assert_eq!(puts(), 1);
        // … and takes a new one at the exit.
        t.host.terms.lock().unwrap()[0].ended = true;
        pass(&t, t0 + secs(201), false).unwrap();
        let o6 = full_o(b"3000 lines of p1 at 6");
        assert_eq!(t.vault.body(&tag).unwrap()["full"]["o"], o6.as_str());
        assert_eq!(puts(), 2);
        // Asked 3000 lines for it, 200 for the inline copy.
        let asked = t.host.asked.lock().unwrap().clone();
        assert_eq!(asked.iter().filter(|n| **n == FULL_LINES).count(), 3);
        assert!(asked.contains(&LINES_FULL));
        // The reader: the full one with `full:true`.
        let opts = GetOpts {
            full: true,
            tail: None,
        };
        let one = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts).unwrap();
        assert_eq!(one["vt"], "3000 lines of p1 at 6");
        assert_eq!(one["full"], true);
        assert_eq!(one["hasFull"], true);
        let inline = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", GetOpts::default());
        let inline = inline.unwrap();
        assert_eq!(inline["vt"], "screen of p1");
        assert_eq!(inline["full"], false);
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn a_tail_keeps_the_last_lines_and_the_pen() {
        let vt = "a\r\nb\r\n\x1b[1mc\r\nd";
        assert_eq!(tail_lines(vt, 2), "\x1b[1mc\r\nd");
        assert_eq!(tail_lines(vt, 1), "\x1b[0;1md");
        assert_eq!(tail_lines(vt, 4), vt, "no more lines than that");
        assert_eq!(tail_lines(vt, 200), vt);
    }

    #[test]
    fn the_gate_follows_the_handoff_settings() {
        let none = HandoffFlags::default();
        assert_eq!(gate(&none, None), Ok(()), "no handoff.json: 2.3's default");
        assert_eq!(gate(&none, Some(false)), Err("off"));
        let all = HandoffFlags {
            configured: true,
            on: true,
            terminals: true,
            claude: true,
            consent_at: Some(5),
            copy_all: false,
        };
        // The shelf setting no longer decides.
        assert_eq!(gate(&all, Some(false)), Ok(()));
        let files_only = HandoffFlags {
            terminals: false,
            ..all
        };
        assert_eq!(gate(&files_only, None), Err("off"));
        let no_consent = HandoffFlags {
            consent_at: None,
            ..all
        };
        // Setup failed after the key.
        assert_eq!(gate(&no_consent, None), Err("consent"));
        let turned_off = HandoffFlags { on: false, ..all };
        assert_eq!(gate(&turned_off, None), Err("off"));
    }

    #[test]
    fn the_status_names_the_state() {
        let mut st = State::default();
        let none = HandoffFlags::default();
        let v = status_of(&st, &none, true);
        assert_eq!(v, json!({"state": "on", "copies": 0, "at": null}));
        assert_eq!(status_of(&st, &none, false)["state"], "nohistory");
        st.file.on = Some(false);
        assert_eq!(status_of(&st, &none, true)["state"], "off");
        st.file.on = None;
        let consent = HandoffFlags {
            configured: true,
            on: true,
            terminals: true,
            ..none
        };
        assert_eq!(status_of(&st, &consent, true)["state"], "consent");
        let shown = [
            ("nokey", "nokey"),
            ("noserver", "noserver"),
            ("offline", "noserver"),
            ("old", "old"),
            ("nohost", "off"),
            ("on", "on"),
            ("error", "on"),
        ];
        for (state, want) in shown {
            st.status = Status {
                state,
                detail: "why".to_string(),
            };
            assert_eq!(status_of(&st, &none, true)["state"], want, "{state}");
        }
        assert_eq!(status_of(&st, &none, true)["error"], "why");
        st.over_budget = true;
        assert_eq!(status_of(&st, &none, true)["state"], "budget");
        let stored = RefRec {
            put: 7,
            ..RefRec::default()
        };
        st.file.refs.insert("p1".to_string(), stored);
        st.file.refs.insert("p2".to_string(), RefRec::default());
        let v = status_of(&st, &none, true);
        assert_eq!((&v["copies"], &v["at"]), (&json!(1), &json!(7)));
    }

    #[test]
    fn lists_and_copies_say_whom_to_trust() {
        let t = rig("shelf-trust", vec![claude_term("p1"), term("p2", 20, 7)]);
        pass(&t, Instant::now(), true).unwrap();
        let (p1, p2) = (shelf_tag(&t, "p1"), shelf_tag(&t, "p2"));
        let ver = |tag: &str| t.vault.refs.lock().unwrap()[tag].0;
        let entry = |tag: &str, dev: &str| VaultEntry {
            tag: tag.to_string(),
            ver: ver(tag),
            dev: dev.to_string(),
            ..VaultEntry::default()
        };
        let me = VaultMachine {
            machine_id: TEST_MACHINE.to_string(),
            dev: "s_mine".to_string(),
            ..VaultMachine::default()
        };
        // Relay 1.4 (`web`): device ids.
        let listing = |refs: Vec<VaultEntry>, machines: Vec<VaultMachine>| VaultListing {
            web: true,
            refs,
            machines,
            ..VaultListing::default()
        };
        let mine = vec![me];
        let refs = vec![entry(&p1, "s_mine"), entry(&p2, "s_other")];
        *t.vault.listing.lock().unwrap() = listing(refs, mine.clone());
        let conv = |sid: &str| (sid == SID).then(|| json!({"holder": PEER, "name": "MACBOOK"}));
        let answer = read_list(&t.sh, &t.vault, TEST_MACHINE, &conv).unwrap();
        let terms = answer["terms"].as_array().unwrap();
        let item = |id: &str| terms.iter().find(|x| x["id"] == id).unwrap().clone();
        assert_eq!(item("p1")["trusted"], true);
        assert_eq!(item("p1")["conv"]["name"], "MACBOOK");
        assert_eq!(item("p1")["claude"]["sessionId"], SID);
        assert_eq!(item("p1")["hasFull"], true);
        assert_eq!(item("p2")["trusted"], false, "written by another device");
        assert!(item("p2").get("conv").is_none());
        assert!(item("p2").get("claude").is_none());
        let opts = GetOpts {
            full: false,
            tail: Some(200),
        };
        let one = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts).unwrap();
        assert_eq!(one["trusted"], true);
        assert_eq!(one["claude"]["args"], json!(["--model", "opus"]));
        assert_eq!(one["claude"]["lastCwd"], "/work/wt");
        assert_eq!(one["vt"], "screen of p1");
        let two = read_term(&t.sh, &t.vault, TEST_MACHINE, "p2", opts).unwrap();
        assert_eq!(two["trusted"], false);
        // Rewritten by another device within the cached listing's minute: the copy Continue
        // reads is checked against who wrote that version, read now.
        let mut refs = t.vault.refs.lock().unwrap();
        let body = refs[&p1].1.clone();
        refs.insert(p1.clone(), (99, body));
        drop(refs);
        *t.vault.listing.lock().unwrap() = listing(vec![entry(&p1, "s_other")], mine.clone());
        let forged = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts).unwrap();
        assert_eq!(forged["trusted"], false);
        // The listing names an older version of the ref.
        let older = VaultEntry {
            ver: 98,
            ..entry(&p1, "s_mine")
        };
        *t.vault.listing.lock().unwrap() = listing(vec![older], mine.clone());
        let stale = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts).unwrap();
        assert_eq!(stale["trusted"], false);
        // Relay 1.4 without a device id for the ref or the computer: not trusted.
        *t.vault.listing.lock().unwrap() = listing(vec![entry(&p1, "")], Vec::new());
        let bare = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts).unwrap();
        assert_eq!(bare["trusted"], false);
        // A listing that cannot be read: the copy is not given out (try again), never as
        // unchecked; the list still answers.
        *t.vault.listing_down.lock().unwrap() = true;
        let down = read_term(&t.sh, &t.vault, TEST_MACHINE, "p1", opts);
        assert_eq!(down.unwrap_err().code, "E_NET");
        lock(&t.sh.st).listing = None;
        lock(&t.sh.st).lists.clear();
        assert!(read_list(&t.sh, &t.vault, TEST_MACHINE, &conv).is_ok());
        *t.vault.listing_down.lock().unwrap() = false;
        // Relay 1.3: no device ids, nothing to check.
        let mut old = listing(vec![entry(&p1, "s_mine")], mine);
        old.web = false;
        *t.vault.listing.lock().unwrap() = old;
        let old = read_term(&t.sh, &t.vault, TEST_MACHINE, "p2", opts).unwrap();
        assert_eq!(old["trusted"], Value::Null);
        assert_eq!(trusted(None, &p1, None, TEST_MACHINE), None);
        let _ = std::fs::remove_dir_all(&t.base);
    }

    #[test]
    fn a_terminal_names_its_claude() {
        let live = json!({"running": true, "sessionId": SID, "source": "hook",
            "configDir": "C:\\Users\\me\\.claude-a"});
        let mut c = ClaudeInfo::read(&live).unwrap();
        assert_eq!(c.cfg_name, ".claude-a");
        assert!(c.running);
        let disk = json!({"running": false, "sessionId": SID, "args": ["--model", "opus", 7],
            "cwd": "/w"});
        merge_disk(&mut c, Some(&disk));
        assert_eq!(c.args, ["--model", "opus"]);
        assert_eq!(c.cwd, "/w");
        let other = json!({"sessionId": "ffffffff-ffff-ffff-ffff-ffffffffffff", "cwd": "/x"});
        let mut d = ClaudeInfo::read(&json!({"sessionId": SID})).unwrap();
        merge_disk(&mut d, Some(&other));
        assert_eq!(d.cwd, "", "another conversation's facts are not taken");
        assert_eq!(d.cfg_name, ".claude");
        assert!(ClaudeInfo::read(&json!({"sessionId": "not-a-uuid"})).is_none());
        assert_eq!(cfg_name_of("/home/me/.claude/").as_deref(), Some(".claude"));
        assert_eq!(cfg_name_of("/"), None);
        let sessions = json!([{"id": "p1", "seq": 1}]);
        let fresh = json!([{"id": "p1", "uid": "u1", "createdAt": 1, "claude": live}]);
        let terms = terms_of(&sessions, &fresh);
        assert_eq!(terms[0].uid, "u1");
        assert_eq!(terms[0].claude.as_ref().unwrap().session_id, SID);
    }
}
