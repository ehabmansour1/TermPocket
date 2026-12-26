//! Keep working when a computer is off (2.4, feature `handoff`; PROTOCOL.md §10.15.3): the
//! settings in `<data>/sync/handoff.json` (C2), what is published (discovery, privacy, priority
//! and caps, C3), a peer's folder mapped to one here (C11.1), "While you were away" and the
//! problem rows (C12), the relay's usage and the daily budgets (C13), and the seeding gate.
//!
//! The thread `tp-pub` looks every 2 s. It writes `lastRun` every 60 s, opens the away journal
//! after a start or a wake, and refreshes the usage (at most every 10 minutes) and the relay's
//! machines (every 60 s while a window asks). With handoff on and the sync key loaded it finds
//! the checkouts to publish: on key load, on `sync.handoff.set {on:true}`, every 10 minutes, and
//! when the terminal folders, Claude's last folders or the open windows change (compared every
//! 60 s; git runs only for folders not seen in the last 10 minutes). The lock `Pub::st` is a
//! leaf: it is never held while calling git, the relay or another module.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::fs::set_field;
use crate::git::{RepoLoc, RepoProbe};
use crate::params::{clamp_int, opt_bool, opt_str, req_str};
use crate::svccore::{Caller, Core};
use crate::syncauto::LinkView;
use crate::synckey::SyncKey;
use crate::syncwt::CheckoutEntry;
use crate::util::{
    atomic_write, display, json_bytes, load_json, lock, mtime_ms, now_ms, path_starts_with,
    same_path, str_of,
};

const FILE: &str = "handoff.json";
/// Upload and download speed limits (KiB/s): the defaults and the range.
const KIBPS: u32 = 150;
const DL_KIBPS: u32 = 300;
const SPEED_MIN: u32 = 16;
const SPEED_MAX: u32 = 10240;
/// `claudeLaunch` entries at most.
const LAUNCH_MAX: usize = 32;
/// Checkouts published at most, and linked worktrees per repository (plus its main checkout).
const PUBLISH_MAX: usize = 96;
const WT_PER_REPO: usize = 8;
/// Linked worktrees looked at per repository, newest activity first.
const WT_LOOK: usize = 16;
/// Published checkouts with a file watcher at most (the others keep the link tick).
const WATCH_MAX: usize = 64;
/// `sync.handoff.flush`: the budget at most and by default (ms).
const FLUSH_MAX_MS: i64 = 15_000;
const FLUSH_MS: i64 = 5_000;
const PATH_MAX: usize = 4096;
const SLICE: Duration = Duration::from_secs(2);
const LAST_RUN_EVERY: Duration = Duration::from_secs(60);
const DISCOVER_EVERY: Duration = Duration::from_secs(600);
const COMPARE_EVERY: Duration = Duration::from_secs(60);
/// A source folder's repository is looked up again after this long.
const RESOLVE_TTL: Duration = Duration::from_secs(600);
const RESOLVE_MAX: usize = 2048;
/// A published checkout is set up again (scan, checkout entry, link) after this long.
const REPUBLISH: Duration = Duration::from_secs(1800);
const MINUTE_MS: u64 = 60_000;
const DAY_MS: u64 = 86_400_000;
/// The usage is read again after this long (and a minute after the relay said full).
const USAGE_MS: u64 = 10 * MINUTE_MS;
/// The relay's machines: read again after a minute while a window asks (for 2 minutes after
/// `sync.handoff.get`), else every 10 minutes.
const MACHINES_MS: u64 = MINUTE_MS;
const ASKED_MS: u64 = 2 * MINUTE_MS;
/// A wall-clock gap this long between two looks is a sleep or a power off.
const GAP_MS: u64 = 10 * MINUTE_MS;
/// After a start or a wake, the links' Gets go into the away journal for this long.
const AWAY_SCAN_MS: u64 = 30 * MINUTE_MS;
/// Away items are kept this long (or until dismissed).
const AWAY_KEEP_MS: u64 = 7 * DAY_MS;
const AWAY_ITEMS_MAX: usize = 200;
/// A publish link goes when its folder has been gone this long, or when its checkout left every
/// source this long ago with no changes and nothing unpushed.
const GONE_MS: u64 = DAY_MS;
const LEFT_MS: u64 = 7 * DAY_MS;
/// Transcripts changed in the last day are read for Claude's folder (their last 64 KiB).
const TX_RECENT_MS: u64 = DAY_MS;
const TX_TAIL: u64 = 64 * 1024;
const TX_MAX: usize = 64;
/// A linked worktree made this recently is published even when it is clean.
const WT_NEW_MS: u64 = DAY_MS;
const MIB: u64 = 1024 * 1024;
/// Shares of the relay quota by class, in percent (C13).
const FILES_PCT: u64 = 40;
const CLAUDE_PCT: u64 = 35;
const FULLVT_PCT: u64 = 5;
/// Days of `files` bytes kept for the 7-day average.
const FILES_DAYS: u64 = 7;

const NO_KEY: &str = "Set up the sync key first.";
const NO_CONSENT: &str = "Turn on copies of terminals and Claude on this computer first.";
const REMOTE_CONSENT: &str = "Set this up on that computer first (its Welcome).";
const LOCAL_ONLY: &str = "Only this computer's own windows can change this.";
/// The buttons of the mirror's problem rows (`sync.handoff.fix`).
const FIX_ACTIONS: [&str; 3] = ["copy", "retry", "remove"];
/// The longest `entry` of `sync.handoff.fix` (a folder path or a worktree id), in bytes.
const ENTRY_MAX: usize = 4096;
/// A pick counts as active (`publish.active`) when it was used this recently.
const ACTIVE_MS: u64 = 14 * DAY_MS;
const NOT_KEPT: &str = "some changes were not kept today.";

/// The problem kinds of C2.
const KINDS: [&str; 16] = [
    "paused",
    "conflict",
    "error",
    "clone",
    "token",
    "noremote",
    "worktree",
    "full",
    "old",
    "nokey",
    "shelf",
    "claude",
    "secret",
    "frombranch",
    "budget",
    "notcopied",
];

// ---- the API other modules use ---------------------------------------------------------------

/// `handoff.json` as the services read it; `configured` = the file exists. `terminals` and
/// `claude` are on only while handoff is on and the consent is stored.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct HandoffFlags {
    pub configured: bool,
    pub on: bool,
    pub terminals: bool,
    pub claude: bool,
    pub consent_at: Option<u64>,
    pub copy_all: bool,
}

/// The handoff settings now.
pub(crate) fn flags(core: &Core) -> HandoffFlags {
    let p = pub_of(core);
    let mut st = lock(&p.st);
    load(core, &mut st);
    let Some(s) = &st.file else {
        return HandoffFlags::default();
    };
    let consent = s.consent_at.is_some();
    HandoffFlags {
        configured: true,
        on: s.on,
        terminals: s.on && consent && s.terminals,
        claude: s.on && consent && s.claude,
        consent_at: s.consent_at,
        copy_all: s.copy_all,
    }
}

/// A peer's folder mapped to a checkout here (C11.1): `how` is "exact", "repo", "worktree" or
/// "none".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Mapped {
    pub ws: String,
    pub path: PathBuf,
    pub top: PathBuf,
    pub wt: String,
    pub how: &'static str,
    pub caught_up: bool,
}

/// The checkout here of folder `path` on computer `machine`: the link to that computer whose
/// peer top holds `path` (deepest first), and the deepest existing folder here (C11.1). It works
/// with the other computer off: the peer tops are stored with the links.
pub(crate) fn map_path(core: &Arc<Core>, machine: &str, path: &str) -> Option<Mapped> {
    let mut links = Vec::new();
    for v in crate::syncauto::link_views(core) {
        if v.peer_machine != machine {
            continue;
        }
        let Some(peer_top) = v.peer_top else {
            continue;
        };
        let ck = crate::syncwt::checkout(core, &v.wt);
        let top = match &ck {
            Some(c) => Some(PathBuf::from(&c.top)),
            None => ws_root(core, &v.ws),
        };
        let Some(top) = top else {
            continue;
        };
        let caught_up = crate::syncauto::caught_up(core, &v.ws).unwrap_or(v.caught_up);
        links.push(MapLink {
            ws: v.ws,
            wt: v.wt,
            peer_top,
            top,
            worktree: ck.is_some_and(|c| !c.main),
            caught_up,
        });
    }
    map_in(&links, path, &|p: &Path| p.is_dir())
}

/// An item of "While you were away" (C12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AwayItem {
    Conversation {
        sid: String,
        title: String,
        holder: String,
        name: String,
        live: bool,
    },
    /// A Get from computer `machine` (`name`) into folder `ws`: `batch` is its apply-log batch.
    Got {
        machine: String,
        name: String,
        project: String,
        ws: String,
        files: u32,
        commits: u32,
        branch: Option<String>,
        from_branch: Option<String>,
        batch: String,
    },
    /// A link that stopped (problem kind `paused` or `conflict`) with its text.
    Paused {
        machine: String,
        name: String,
        project: String,
        ws: String,
        kind: String,
        text: String,
    },
}

/// Notes an item for "While you were away" (nothing without handoff.json).
pub(crate) fn away_note(core: &Core, item: AwayItem) {
    let now = now_ms();
    let value = item_value(&item, now);
    let p = pub_of(core);
    let Some(s) = settings(core, &p) else {
        return;
    };
    if s.away.items.iter().any(|old| same_item(old, &value)) {
        return;
    }
    let noted = edit(core, &p, false, |s| {
        note_item(&mut s.away, value, now);
        Ok(())
    });
    if matches!(noted, Ok(Some(_))) {
        core.emit_all("sync.handoff.changed", json!({}));
    }
}

/// The paired computers: (machineId, name, online, lastSeen). The relay's machines are read
/// again when they are more than a minute old.
pub(crate) fn peers_online(core: &Arc<Core>) -> Vec<(String, String, bool, u64)> {
    let p = pub_of(core);
    let now = now_ms();
    let stale = {
        let mut st = lock(&p.st);
        st.asked = now;
        now.saturating_sub(st.listing_at) >= MACHINES_MS
    };
    if stale && crate::syncnet::net_state(core).state == "ok" {
        refresh_listing(core, &p, now);
    }
    let listing = lock(&p.st).listing.clone();
    let machines = machines_of(listing.as_ref());
    let links = crate::syncauto::links_snapshot(core);
    let me = core.machine_id().unwrap_or_default();
    let rows = peer_rows(&mirror_now(core), &machines, &links, &me);
    let mut out = Vec::new();
    for r in rows {
        out.push((r.machine, r.name, r.online, r.last_seen));
    }
    out
}

/// The command that starts Claude for config dir `cfg_name` here (`claudeLaunch`).
pub(crate) fn launch_cmd(core: &Core, cfg_name: &str) -> Option<String> {
    if !valid_cfg_name(cfg_name) {
        return None;
    }
    let p = pub_of(core);
    let mut st = lock(&p.st);
    load(core, &mut st);
    let cmd = st.file.as_ref()?.claude_launch.get(cfg_name)?;
    valid_cmd(cmd).then(|| cmd.clone())
}

/// Lets one unseeded checkout upload; dropping it lets the next one go (C3).
#[derive(Debug)]
pub(crate) struct SeedTicket {
    flag: Arc<AtomicBool>,
}

impl Drop for SeedTicket {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// A seeding turn, or `None` while another checkout seeds (one at a time, C3).
pub(crate) fn seed_gate(core: &Arc<Core>) -> Option<SeedTicket> {
    let flag = Arc::clone(&pub_of(core).seeding);
    let taken = flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst);
    taken.ok().map(|_| SeedTicket { flag })
}

/// Whether `bytes` more of `class` ("claude" or "fullvt"; "files" is only counted) fit today's
/// budget (C13); they are counted when they fit. Without handoff.json, or before the usage is
/// known, everything fits.
pub(crate) fn budget_ok(core: &Core, class: &str, bytes: u64) -> bool {
    let p = pub_of(core);
    let mut st = lock(&p.st);
    load(core, &mut st);
    let short = st.listing.as_ref().and_then(short_of);
    let facts = UsageFacts::of(st.usage.as_ref(), short);
    let pinned = st.claude_bytes;
    let Some(s) = st.file.as_mut() else {
        return true;
    };
    let allow = match class {
        "claude" => allowance(facts, CLAUDE_PCT, pinned),
        "fullvt" => allowance(facts, FULLVT_PCT, 0),
        _ => None,
    };
    charge(&mut s.budget, class, bytes, allow, now_ms() / DAY_MS)
}

/// Unseeded checkouts plus links with changes not uploaded yet (`Services::handoff_pending`); 0
/// while handoff is off.
pub(crate) fn pending(core: &Core) -> u32 {
    if !flags(core).on {
        return 0;
    }
    let p = pub_of(core);
    let picks: Vec<String> = lock(&p.st).picks.iter().map(|i| i.wt.clone()).collect();
    count_pending(&crate::syncauto::link_views(core), &picks)
}

/// The upload and download limits (KiB/s) for the pacer (C4.1).
pub(crate) fn speed(core: &Core) -> (u32, u32) {
    let p = pub_of(core);
    let mut st = lock(&p.st);
    load(core, &mut st);
    let Some(s) = &st.file else {
        return (KIBPS, DL_KIBPS);
    };
    (s.kibps, s.dl_kibps)
}

/// Whether the discovery keeps a watcher on hidden workspace `ws` (the maintenance tick must not
/// stop it).
pub(crate) fn keep_watching(core: &Core, ws: &str) -> bool {
    lock(&pub_of(core).st).watched.contains(ws)
}

/// Relay 1.5 keeps short refs: its `GET /vault` (read for `sync.handoff.get`) said `short: 1`.
pub(crate) fn relay_short(core: &Core) -> bool {
    let p = pub_of(core);
    let st = lock(&p.st);
    st.listing.as_ref().and_then(short_of) == Some(true)
}

/// Asks for a discovery now (handoff turned on, a room join, a worktree trigger; C3).
pub(crate) fn kick(core: &Core) {
    let p = pub_of(core);
    {
        let mut st = lock(&p.st);
        st.discover = true;
        st.wake = true;
    }
    p.wake.notify_all();
}

// ---- state -----------------------------------------------------------------------------------

/// `handoff.json`.
#[derive(Clone, Debug)]
struct Settings {
    on: bool,
    terminals: bool,
    claude: bool,
    consent_at: Option<u64>,
    kibps: u32,
    dl_kibps: u32,
    copy_all: bool,
    claude_launch: BTreeMap<String, String>,
    last_run: u64,
    away: Away,
    budget: Budget,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            on: false,
            terminals: false,
            claude: false,
            consent_at: None,
            kibps: KIBPS,
            dl_kibps: DL_KIBPS,
            copy_all: false,
            claude_launch: BTreeMap::new(),
            last_run: 0,
            away: Away::default(),
            budget: Budget::default(),
        }
    }
}

/// "While you were away": from `since` (this computer went away) to `until` (it came back).
#[derive(Clone, Debug, Default)]
struct Away {
    since: u64,
    until: u64,
    items: Vec<Value>,
}

/// Today's bytes by class (`day` = days since the epoch, UTC).
#[derive(Clone, Debug, Default)]
struct Budget {
    day: u64,
    claude: u64,
    fullvt: u64,
    /// The classes refused today.
    over: BTreeSet<String>,
    /// `(day, bytes)` of the `files` class, the last 7 days.
    files: Vec<(u64, u64)>,
}

/// The handoff state of one Core.
#[derive(Default)]
struct Pub {
    st: Mutex<PubState>,
    wake: Condvar,
    /// Serialises the writes of handoff.json (taken before `st`).
    file_gate: Mutex<()>,
    /// Serialises `sync.handoff.set`.
    set_gate: Mutex<()>,
    /// An unseeded checkout is uploading ([`seed_gate`]).
    seeding: Arc<AtomicBool>,
}

#[derive(Default)]
struct PubState {
    /// handoff.json was read; `file` is `None` when there is none (not configured).
    loaded: bool,
    file: Option<Settings>,
    started: bool,
    wake: bool,
    /// A discovery is wanted now ([`kick`]).
    discover: bool,
    /// Handoff was turned off: the worker forgets what it published.
    reset: bool,
    /// Counts the times handoff was turned off: a discovery that began before stops
    /// ([`still_on`]).
    gen: u64,
    /// The published checkouts in priority order, and how many the cap left out.
    picks: Vec<PickInfo>,
    over: usize,
    /// The hidden workspaces the discovery keeps a watcher on.
    watched: BTreeSet<String>,
    /// `GET /usage` and when it was asked (ms).
    usage: Option<Value>,
    usage_at: u64,
    /// `GET /vault` and when it was asked (ms); `vault_old`: the relay is older than 1.3.
    listing: Option<Value>,
    listing_at: u64,
    vault_old: bool,
    /// When `sync.handoff.get` was last asked (ms).
    asked: u64,
    /// The conversations' pinned bytes (`syncclaude::status().bytes`).
    claude_bytes: u64,
}

/// One published checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PickInfo {
    wt: String,
    ws: String,
    name: String,
    /// A live terminal or open window is in it, or it was used in the last 14 days.
    active: bool,
}

type Slot = (PathBuf, Arc<Pub>);

/// The handoff state of each Core, by its data folder.
static PUBS: Mutex<Vec<Slot>> = Mutex::new(Vec::new());

fn pub_of(core: &Core) -> Arc<Pub> {
    let mut all = lock(&PUBS);
    if let Some((_, p)) = all.iter().find(|(dir, _)| *dir == core.data_dir) {
        return Arc::clone(p);
    }
    let p = Arc::new(Pub::default());
    all.push((core.data_dir.clone(), Arc::clone(&p)));
    p
}

fn settings_file(core: &Core) -> PathBuf {
    crate::syncstore::sync_dir(core).join(FILE)
}

/// Reads handoff.json once. A corrupt file is set aside and counts as configured with the
/// defaults (written again with the next `lastRun`).
fn load(core: &Core, st: &mut PubState) {
    if st.loaded {
        return;
    }
    st.loaded = true;
    st.file = match load_json(&settings_file(core)) {
        Ok(found) => found.map(|v| parse_settings(&v)),
        Err(line) => {
            core.log(&line);
            Some(Settings::default())
        }
    };
}

/// The settings now, `None` without handoff.json.
fn settings(core: &Core, p: &Pub) -> Option<Settings> {
    let mut st = lock(&p.st);
    load(core, &mut st);
    st.file.clone()
}

/// Changes the stored settings and writes them, under the file gate. Without a file, `create`
/// starts from the defaults (only `sync.handoff.set` does), else nothing changes (`Ok(None)`).
/// When `f` fails, nothing changes.
fn edit(
    core: &Core,
    p: &Pub,
    create: bool,
    f: impl FnOnce(&mut Settings) -> Result<(), SvcError>,
) -> Result<Option<Settings>, SvcError> {
    let _gate = lock(&p.file_gate);
    let next = {
        let mut st = lock(&p.st);
        load(core, &mut st);
        if st.file.is_none() && !create {
            return Ok(None);
        }
        let mut next = st.file.clone().unwrap_or_default();
        f(&mut next)?;
        st.file = Some(next.clone());
        next
    };
    write_settings(core, &next);
    Ok(Some(next))
}

fn write_settings(core: &Core, s: &Settings) {
    let file = settings_file(core);
    if let Err(e) = atomic_write(&file, &json_bytes(&settings_value(s))) {
        let line = format!("handoff: could not save {FILE}: {e}");
        core.log(&line);
        return;
    }
    owner_only(&file);
}

#[cfg(unix)]
fn owner_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn owner_only(_path: &Path) {}

fn parse_settings(v: &Value) -> Settings {
    let flag = |k: &str| v.get(k).and_then(Value::as_bool) == Some(true);
    let num = |k: &str| v.get(k).and_then(Value::as_u64);
    let consent_at = num("consentAt").filter(|t| *t > 0);
    Settings {
        on: flag("on"),
        terminals: flag("terminals") && consent_at.is_some(),
        claude: flag("claude") && consent_at.is_some(),
        consent_at,
        kibps: speed_of(num("kibps"), KIBPS),
        dl_kibps: speed_of(num("dlKibps"), DL_KIBPS),
        copy_all: flag("copyAll"),
        claude_launch: launch_of(v.get("claudeLaunch")),
        last_run: num("lastRun").unwrap_or(0),
        away: away_of(v.get("away")),
        budget: budget_of(v.get("budget")),
    }
}

fn speed_of(n: Option<u64>, default: u32) -> u32 {
    let n = n.and_then(|n| u32::try_from(n).ok());
    n.filter(|n| speed_ok(*n)).unwrap_or(default)
}

fn speed_ok(n: u32) -> bool {
    (SPEED_MIN..=SPEED_MAX).contains(&n)
}

fn launch_of(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, cmd) in v.and_then(Value::as_object).into_iter().flatten() {
        let cmd = cmd.as_str().unwrap_or_default();
        if out.len() < LAUNCH_MAX && valid_cfg_name(name) && valid_cmd(cmd) {
            out.insert(name.clone(), cmd.to_string());
        }
    }
    out
}

fn away_of(v: Option<&Value>) -> Away {
    let Some(v) = v else {
        return Away::default();
    };
    let num = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut items = Vec::new();
    let list = v.get("items").and_then(Value::as_array);
    for item in list.into_iter().flatten() {
        if item.is_object() {
            items.push(item.clone());
        }
    }
    Away {
        since: num("since"),
        until: num("until"),
        items,
    }
}

fn budget_of(v: Option<&Value>) -> Budget {
    let Some(v) = v else {
        return Budget::default();
    };
    let num = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut b = Budget {
        day: num("day"),
        claude: num("claude"),
        fullvt: num("fullvt"),
        ..Budget::default()
    };
    let over = v.get("over").and_then(Value::as_array);
    for class in over.into_iter().flatten().filter_map(Value::as_str) {
        b.over.insert(class.to_string());
    }
    let files = v.get("files").and_then(Value::as_array);
    for pair in files.into_iter().flatten().filter_map(Value::as_array) {
        let (Some(day), Some(bytes)) = (pair.first(), pair.get(1)) else {
            continue;
        };
        let (Some(day), Some(bytes)) = (day.as_u64(), bytes.as_u64()) else {
            continue;
        };
        b.files.push((day, bytes));
    }
    b
}

fn settings_value(s: &Settings) -> Value {
    let b = &s.budget;
    let budget = json!({
        "day": b.day, "claude": b.claude, "fullvt": b.fullvt, "over": b.over, "files": b.files,
    });
    let away = json!({"since": s.away.since, "until": s.away.until, "items": s.away.items});
    json!({
        "v": 1, "on": s.on, "terminals": s.terminals, "claude": s.claude,
        "consentAt": s.consent_at, "kibps": s.kibps, "dlKibps": s.dl_kibps,
        "copyAll": s.copy_all, "claudeLaunch": s.claude_launch, "lastRun": s.last_run,
        "away": away, "budget": budget,
    })
}

/// `^\.claude[A-Za-z0-9._-]{0,32}$`: a Claude config dir name.
fn valid_cfg_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(".claude") else {
        return false;
    };
    rest.len() <= 32 && rest.bytes().all(cmd_byte)
}

/// `^[A-Za-z0-9._-]{1,64}$`: a command that starts Claude.
fn valid_cmd(cmd: &str) -> bool {
    (1..=64).contains(&cmd.len()) && cmd.bytes().all(cmd_byte)
}

fn cmd_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// The services calling a handler themselves.
fn host_caller() -> Caller {
    Caller {
        link: 0,
        client: String::new(),
        via: "host".to_string(),
        device: String::new(),
        device_id: String::new(),
        local: true,
    }
}

fn local_only(caller: &Caller) -> Result<(), SvcError> {
    if caller.local {
        return Ok(());
    }
    Err(SvcError::new("E_LOCAL_ONLY", LOCAL_ONLY))
}

/// `E_SYNC_NOKEY` with the key's `data.state` ("none", "locked", "error").
fn no_key(e: SvcError) -> SvcError {
    let data = e.data.unwrap_or_else(|| json!({"state": "none"}));
    SvcError::new("E_SYNC_NOKEY", NO_KEY).with_data(data)
}

// ---- methods ---------------------------------------------------------------------------------

/// `sync.handoff.get {}` (C2): answered from caches only, it never waits on the relay.
pub(crate) fn get(core: &Arc<Core>, _p: &Value, _caller: &Caller) -> SvcResult {
    Ok(get_value(core))
}

/// What `sync.handoff.get` reads of the worker's caches.
#[derive(Clone, Debug, Default)]
struct Cache {
    usage: Option<Value>,
    usage_at: u64,
    listing: Option<Value>,
    vault_old: bool,
    picks: Vec<PickInfo>,
    over: usize,
    watching: usize,
    claude_bytes: u64,
}

impl Cache {
    fn of(st: &PubState) -> Cache {
        Cache {
            usage: st.usage.clone(),
            usage_at: st.usage_at,
            listing: st.listing.clone(),
            vault_old: st.vault_old,
            picks: st.picks.clone(),
            over: st.over,
            watching: st.watched.len(),
            claude_bytes: st.claude_bytes,
        }
    }
}

fn get_value(core: &Arc<Core>) -> Value {
    let p = pub_of(core);
    let now = now_ms();
    let (file, cache) = {
        let mut st = lock(&p.st);
        load(core, &mut st);
        st.asked = now;
        st.wake = true;
        (st.file.clone(), Cache::of(&st))
    };
    p.wake.notify_all();
    let configured = file.is_some();
    let s = file.unwrap_or_default();
    let key = crate::syncstore::loaded_key(core);
    let views = crate::syncauto::link_views(core);
    let links = crate::syncauto::links_snapshot(core);
    let links_json = links_now(core);
    let mirror = mirror_now(core);
    let terms = crate::ptysess::list(core, None);
    let shelf = crate::syncshelf::status(core);
    let claude = crate::syncclaude::status(core);
    let net = crate::syncnet::net_state(core).state;
    let server = crate::syncstore::server_value(core);
    let me = core.machine_id().unwrap_or_default();
    let full = str_of(&server, "state") == "full";
    let relay = relay_state(&net, key.is_some(), full, cache.vault_old);
    let short = cache.listing.as_ref().and_then(short_of);
    let usage = cache.usage.as_ref();
    let facts = UsageFacts::of(usage, short);
    let today = now / DAY_MS;
    let b = &s.budget;
    let used = if b.day == today {
        (b.claude, b.fullvt)
    } else {
        (0, 0)
    };
    let budget = json!({
        "claude": {"used": used.0, "day": allowance(facts, CLAUDE_PCT, cache.claude_bytes)},
        "fullvt": {"used": used.1, "day": allowance(facts, FULLVT_PCT, 0)},
    });
    let picks: Vec<String> = cache.picks.iter().map(|i| i.wt.clone()).collect();
    let pending = if s.on {
        count_pending(&views, &picks)
    } else {
        0
    };
    let seeding = p.seeding.load(Ordering::SeqCst);
    let publish = publish_json(&views, &cache, pending, seeding);
    let mut catch_total = 0;
    let mut catch_done = 0;
    for v in views.iter().filter(|v| v.kind != "publish") {
        catch_total += 1;
        if crate::syncauto::caught_up(core, &v.ws).unwrap_or(v.caught_up) {
            catch_done += 1;
        }
    }
    let machines = machines_of(cache.listing.as_ref());
    let mut peers = Vec::new();
    for row in peer_rows(&mirror, &machines, &links, &me) {
        peers.push(peer_value(&row));
    }
    let src = usage.unwrap_or(&server);
    let num = |k: &str| src.get(k).and_then(Value::as_u64).unwrap_or(0);
    let mut from_branch = Vec::new();
    for item in &s.away.items {
        if !str_of(item, "fromBranch").is_empty() {
            from_branch.push(item.clone());
        }
    }
    let facts_now = Facts {
        links: link_facts(&links_json, &views, &cache.picks),
        mirror: crate::syncmirror::problems(core),
        relay: relay.to_string(),
        on: s.on,
        used: num("used"),
        quota: num("quota"),
        short,
        claude_on: s.on && s.claude,
        over: b.over.iter().filter(|_| b.day == today).cloned().collect(),
        files_over: files_over(&b.files, facts),
        from_branch,
        shelf: shelf.clone(),
        claude: claude.clone(),
        now,
    };
    let problems = build_problems(&facts_now);
    let dirs = claude_dirs(&terms, &claude, &s.claude_launch);
    let kid = key.map(|k| k.kid_hex());
    let busy_ms = crate::syncpace::busy_ms(core);
    let server_v = server_json(usage, cache.usage_at, &server);
    json!({
        "configured": configured, "on": s.on, "terminals": s.terminals, "claude": s.claude,
        "consentAt": s.consent_at, "kid": kid,
        "relay": {"state": relay, "short": short == Some(true)},
        "speed": {"kibps": s.kibps, "dlKibps": s.dl_kibps, "busyMs": busy_ms},
        "server": server_v, "budget": budget, "publish": publish,
        "catchUp": {"done": catch_done, "total": catch_total},
        "peers": peers, "problems": problems, "shelf": shelf, "claudeStatus": claude,
        "claudeLaunch": s.claude_launch, "claudeDirs": dirs, "copyAll": s.copy_all,
    })
}

/// `relay.state` of `sync.handoff.get`.
fn relay_state(net: &str, keyed: bool, full: bool, vault_old: bool) -> &'static str {
    match net {
        "ok" => {}
        "old" => return "old",
        _ => return "noserver",
    }
    if !keyed {
        return "nokey";
    }
    if full {
        return "full";
    }
    if vault_old {
        return "old";
    }
    "ok"
}

/// Relay 1.5 marks `GET /vault` with `short: 1`; an answer without it is an older relay.
fn short_of(listing: &Value) -> Option<bool> {
    match listing.get("short") {
        Some(Value::Bool(b)) => Some(*b),
        Some(n) => Some(n.as_u64().is_some_and(|n| n >= 1)),
        None => Some(false),
    }
}

fn machines_of(listing: Option<&Value>) -> Vec<crate::syncnet::VaultMachine> {
    let parsed = listing.map(crate::syncnet::parse_listing);
    parsed.map(|l| l.machines).unwrap_or_default()
}

/// `server` of `sync.handoff.get`: the cached `GET /usage` (else what `sync.status` knows), or
/// null before either is known.
fn server_json(usage: Option<&Value>, at: u64, server: &Value) -> Value {
    let src = usage.unwrap_or(server);
    let num = |k: &str| src.get(k).and_then(Value::as_u64);
    let Some(quota) = num("quota") else {
        return Value::Null;
    };
    let vault = |k: &str| usage.and_then(|u| u.get("vault")).and_then(|v| v.get(k));
    let said = src.get("full").and_then(Value::as_bool) == Some(true);
    let full = said || str_of(server, "state") == "full";
    json!({
        "used": num("used"), "quota": quota, "vaultUsed": vault("used"),
        "vaultQuota": vault("quota"), "ttlDays": num("ttlDays"), "full": full,
        "at": usage.map(|_| at),
    })
}

fn publish_json(views: &[LinkView], cache: &Cache, pending: u32, seeding: bool) -> Value {
    let mut linked = BTreeSet::new();
    let mut unseeded = BTreeSet::new();
    let mut last_up: Option<u64> = None;
    for v in views {
        if v.kind != "publish" {
            linked.insert(v.wt.as_str());
        }
        if !v.seeded {
            unseeded.insert(v.wt.as_str());
        }
        last_up = last_up.max(v.last_up);
    }
    for i in &cache.picks {
        if !views.iter().any(|v| v.wt == i.wt) {
            unseeded.insert(i.wt.as_str());
        }
    }
    let picks = &cache.picks;
    let total = picks.len();
    let first = picks.iter().find(|i| unseeded.contains(i.wt.as_str()));
    let mut seeding_v = Value::Null;
    if let Some(i) = first.filter(|_| seeding) {
        let done = total.saturating_sub(unseeded.len());
        seeding_v = json!({"name": i.name, "done": done, "total": total});
    }
    let active = picks.iter().filter(|i| i.active).count();
    json!({
        "checkouts": total, "linked": linked.len(), "watching": cache.watching,
        "seeding": seeding_v, "unseeded": unseeded.len(), "pending": pending,
        "bytesLeft": null, "lastUp": last_up, "over": cache.over, "active": active,
    })
}

/// Unseeded checkouts plus links with changes not uploaded yet (C2), one per worktree.
fn count_pending(views: &[LinkView], picks: &[String]) -> u32 {
    let mut wts: BTreeSet<&str> = BTreeSet::new();
    for v in views {
        if !v.seeded || v.pending {
            wts.insert(v.wt.as_str());
        }
    }
    for wt in picks {
        if !views.iter().any(|v| v.wt == *wt) {
            wts.insert(wt.as_str());
        }
    }
    u32::try_from(wts.len()).unwrap_or(u32::MAX)
}

/// The config dir names of local terminals and of the conversations' refs, with their launch
/// commands.
fn claude_dirs(terms: &Value, claude: &Value, launch: &BTreeMap<String, String>) -> Vec<Value> {
    let mut names = BTreeSet::new();
    for t in terms.as_array().into_iter().flatten() {
        let dir = t.pointer("/claude/configDir").and_then(Value::as_str);
        if let Some(name) = dir.and_then(cfg_name_of) {
            names.insert(name);
        }
    }
    let cached = claude.get("cfgNames").and_then(Value::as_array);
    for name in cached.into_iter().flatten().filter_map(Value::as_str) {
        if valid_cfg_name(name) {
            names.insert(name.to_string());
        }
    }
    let mut out = Vec::new();
    for name in names {
        let mut v = json!({ "cfgName": name });
        if let Some(cmd) = launch.get(&name) {
            set_field(&mut v, "cmd", Value::from(cmd.as_str()));
        }
        out.push(v);
    }
    out
}

/// The config dir name of a `configDir` path (`/home/me/.claude-a` → `.claude-a`).
fn cfg_name_of(dir: &str) -> Option<String> {
    let name = dir.rsplit(['/', '\\']).find(|p| !p.is_empty())?;
    valid_cfg_name(name).then(|| name.to_string())
}

/// What a request of `sync.handoff.set` changes, checked before anything is applied.
#[derive(Debug, Default)]
struct SetReq {
    on: Option<bool>,
    terminals: Option<bool>,
    claude: Option<bool>,
    consent: Option<bool>,
    kibps: Option<u32>,
    dl_kibps: Option<u32>,
    copy_all: Option<bool>,
    /// `claudeLaunch` entries; `None` removes one.
    launch: Vec<(String, Option<String>)>,
}

/// `sync.handoff.set {on?, terminals?, claude?, consent?, kibps?, dlKibps?, copyAll?,
/// claudeLaunch?}` → as `sync.handoff.get` (C2). A paired computer may only send `on`. A local
/// call with `consent:true` (the setup's decision) never turns handoff off.
pub(crate) fn set(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let others = p.as_object().is_some_and(|m| m.keys().any(|k| k != "on"));
    if !caller.local && others {
        return Err(SvcError::new("E_LOCAL_ONLY", LOCAL_ONLY));
    }
    let req = parse_set(p)?;
    let pr = pub_of(core);
    let _gate = lock(&pr.set_gate);
    let key_err = match req.on {
        Some(true) => crate::syncstore::key(core).err(),
        _ => None,
    };
    let now = now_ms();
    let mut was_on = false;
    let mut copied_all = false;
    let saved = edit(core, &pr, true, |s| {
        was_on = s.on;
        copied_all = s.copy_all;
        apply_set(s, &req, caller.local, now)?;
        match key_err {
            Some(e) => Err(no_key(e)),
            None => Ok(()),
        }
    })?;
    let copy_all = saved.as_ref().is_some_and(|s| s.copy_all);
    let on = saved.is_some_and(|s| s.on);
    if was_on && !on {
        turned_off(core, &pr);
    }
    if on && !was_on {
        kick(core);
    }
    if copy_all && !copied_all {
        // [Copy all]: the mirror copies everything at its next pass, within seconds.
        crate::syncmirror::pass_soon(core);
    }
    core.emit_all("sync.handoff.changed", json!({}));
    Ok(get_value(core))
}

fn parse_set(p: &Value) -> Result<SetReq, SvcError> {
    let flag = |k: &str| -> Result<Option<bool>, SvcError> {
        match p.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(SvcError::bad_param(k)),
        }
    };
    let speed = |k: &str| -> Result<Option<u32>, SvcError> {
        let Some(v) = p.get(k).filter(|v| !v.is_null()) else {
            return Ok(None);
        };
        let n = v.as_u64().and_then(|n| u32::try_from(n).ok());
        match n.filter(|n| speed_ok(*n)) {
            Some(n) => Ok(Some(n)),
            None => Err(SvcError::bad_param(k)),
        }
    };
    Ok(SetReq {
        on: flag("on")?,
        terminals: flag("terminals")?,
        claude: flag("claude")?,
        consent: flag("consent")?,
        kibps: speed("kibps")?,
        dl_kibps: speed("dlKibps")?,
        copy_all: flag("copyAll")?,
        launch: launch_param(p.get("claudeLaunch"))?,
    })
}

/// `claudeLaunch {<cfgName>: <cmd>}`; "" or null removes the entry.
fn launch_param(v: Option<&Value>) -> Result<Vec<(String, Option<String>)>, SvcError> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(map) = v.as_object() else {
        return Err(SvcError::bad_param("claudeLaunch"));
    };
    let mut out = Vec::new();
    for (name, cmd) in map {
        let cmd = match cmd {
            Value::Null => None,
            Value::String(c) => Some(c.as_str()),
            _ => return Err(SvcError::bad_param("claudeLaunch")),
        };
        let cmd = cmd.filter(|c| !c.is_empty());
        if !valid_cfg_name(name) || cmd.is_some_and(|c| !valid_cmd(c)) {
            return Err(SvcError::bad_param("claudeLaunch"));
        }
        out.push((name.clone(), cmd.map(str::to_string)));
    }
    Ok(out)
}

/// `sync.handoff.set`'s rules on settings `s` (C2); `local`: the caller is on this computer.
fn apply_set(s: &mut Settings, req: &SetReq, local: bool, now: u64) -> Result<(), SvcError> {
    if !local && req.on == Some(true) && s.consent_at.is_none() {
        return Err(SvcError::new("E_CONSENT", REMOTE_CONSENT));
    }
    let was_on = s.on;
    match req.consent {
        Some(true) => s.consent_at = Some(now),
        Some(false) => {
            s.consent_at = None;
            s.terminals = false;
            s.claude = false;
        }
        None => {}
    }
    let wants = req.terminals == Some(true) || req.claude == Some(true);
    if wants && s.consent_at.is_none() {
        return Err(SvcError::new("E_CONSENT", NO_CONSENT));
    }
    if let Some(t) = req.terminals {
        s.terminals = t;
    }
    if let Some(c) = req.claude {
        s.claude = c;
    }
    if let Some(on) = req.on {
        // The setup's decision (a local call with the consent, C1) only stores the choice: run
        // again while handoff is on, its on:false must not turn it off (that would end the
        // copies, drop the publish links and delete the shelf).
        let decision = local && req.consent == Some(true);
        if on || !decision {
            s.on = on;
        }
    }
    if was_on && !s.on {
        s.terminals = false;
        s.claude = false;
    }
    if let Some(k) = req.kibps {
        s.kibps = k;
    }
    if let Some(k) = req.dl_kibps {
        s.dl_kibps = k;
    }
    if let Some(c) = req.copy_all {
        s.copy_all = c;
    }
    for (name, cmd) in &req.launch {
        match cmd {
            Some(cmd) => {
                s.claude_launch.insert(name.clone(), cmd.clone());
            }
            None => {
                s.claude_launch.remove(name);
            }
        }
    }
    if s.claude_launch.len() > LAUNCH_MAX {
        return Err(SvcError::bad_param("claudeLaunch"));
    }
    Ok(())
}

/// Handoff went off: the publish links go, the shelf is turned off, the discovery's watchers
/// stop. Pair links stay. A discovery that runs now stops at its next step ([`still_on`]).
fn turned_off(core: &Arc<Core>, p: &Pub) {
    {
        let mut st = lock(&p.st);
        st.gen = st.gen.wrapping_add(1);
        st.reset = true;
    }
    drop_publish_links(core);
    if let Err(e) = crate::syncshelf::set(core, &json!({"on": false})) {
        let why = e.message;
        let line = format!("handoff: the terminal shelf was not turned off: {why}");
        core.log(&line);
    }
    let watched = {
        let mut st = lock(&p.st);
        st.picks.clear();
        st.over = 0;
        std::mem::take(&mut st.watched)
    };
    stop_watchers(core, &watched);
}

/// Handoff is off, yet a discovery that ran when it went off (or a worktree found meanwhile)
/// may have added publish links or watchers after [`turned_off`]: they go now.
fn sweep_off(core: &Arc<Core>, p: &Pub) {
    let watched = std::mem::take(&mut lock(&p.st).watched);
    stop_watchers(core, &watched);
    drop_publish_links(core);
}

fn drop_publish_links(core: &Arc<Core>) {
    for v in crate::syncauto::link_views(core) {
        if v.kind == "publish" {
            crate::syncauto::drop_publish(core, &v.wt);
        }
    }
}

/// Handoff is on and was not turned off since generation `gen` began.
fn still_on(core: &Core, p: &Pub, gen: u64) -> bool {
    let same = lock(&p.st).gen == gen;
    same && flags(core).on
}

fn stop_watchers(core: &Core, list: &BTreeSet<String>) {
    for ws in list {
        if core.room_size(ws) > 0 {
            continue;
        }
        if let Some(w) = core.loaded().into_iter().find(|w| w.ws == *ws) {
            crate::watch::stop(&w);
        }
    }
}

/// `sync.handoff.flush {budgetMs?}` → `{done, left}` (local callers): the uploads, the
/// conversations' tails and the terminal shelf at once, then (with 3 s left) the full
/// scrollback and the server copy.
pub(crate) fn flush_call(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let ms = clamp_int(p, "budgetMs", 0, FLUSH_MAX_MS, FLUSH_MS);
    let budget = Duration::from_millis(u64::try_from(ms).unwrap_or(0));
    let (done, left) = crate::flush_core(core, budget, crate::FlushKind::Quit);
    Ok(json!({"done": done, "left": left}))
}

/// `sync.handoff.map {machineId, path}` → `{ws, path, top, wt, how, caughtUp}` (C11.1).
pub(crate) fn map(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let machine = req_str(p, "machineId")?;
    if !crate::syncfmt::valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let path = req_str(p, "path")?;
    if path.len() > PATH_MAX {
        return Err(SvcError::bad_param("path"));
    }
    let Some(m) = map_path(core, machine, path) else {
        let none = json!({
            "ws": null, "path": null, "top": null, "wt": null, "how": "none", "caughtUp": false,
        });
        return Ok(none);
    };
    Ok(json!({
        "ws": m.ws, "path": display(&m.path), "top": display(&m.top), "wt": m.wt, "how": m.how,
        "caughtUp": m.caught_up,
    }))
}

/// `sync.handoff.away {clear?}` → `{since, until, peers:[{machineId, name, projects,
/// conversations, problems}]}` (C12; local callers).
pub(crate) fn away(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let pr = pub_of(core);
    let now = now_ms();
    if opt_bool(p, "clear", false) {
        edit(core, &pr, false, |s| {
            s.away = Away::default();
            Ok(())
        })?;
        core.emit_all("sync.handoff.changed", json!({}));
    }
    let mut journal = settings(core, &pr).map(|s| s.away).unwrap_or_default();
    prune_away(&mut journal, now);
    let views = crate::syncauto::link_views(core);
    let mut problems = Vec::new();
    for f in link_facts(&links_now(core), &views, &[]) {
        for prob in link_problems(&f, now) {
            problems.push((f.machine.clone(), problem_value(&prob)));
        }
    }
    Ok(away_value(&journal, &problems))
}

/// `sync.handoff.prompt {machineId?, name?}` → `{ok}`: event `sync.handoff.prompt {from:
/// {machineId, name}}`; only this computer's windows act on it (C2).
pub(crate) fn prompt(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    let machine = opt_str(p, "machineId")?.unwrap_or_default();
    if !machine.is_empty() && !crate::syncfmt::valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let name = opt_str(p, "name")?.unwrap_or(caller.device.as_str());
    let name = crate::syncfmt::clean_text(name, 64);
    let from = json!({"machineId": machine, "name": name});
    core.emit_all("sync.handoff.prompt", json!({ "from": from }));
    Ok(json!({"ok": true}))
}

/// `sync.handoff.fix {action:"copy"|"retry"|"remove", machineId, entry}` → `{ok:true}` (C6.6):
/// the button of a mirror problem row. [Copy] and [Retry] copy the entry of computer `machineId`
/// (its top folder there, or a worktree id) at the next pass whatever the download policy says;
/// [Remove here] removes the kept copy of a worktree that computer removed. Local callers only.
pub(crate) fn fix(core: &Arc<Core>, p: &Value, caller: &Caller) -> SvcResult {
    local_only(caller)?;
    let action = opt_str(p, "action")?.unwrap_or_default();
    if !FIX_ACTIONS.contains(&action) {
        return Err(SvcError::bad_param("action"));
    }
    let machine = opt_str(p, "machineId")?.unwrap_or_default();
    if !crate::syncfmt::valid_machine(machine) {
        return Err(SvcError::bad_param("machineId"));
    }
    let entry = opt_str(p, "entry")?.unwrap_or_default();
    if entry.is_empty() || entry.len() > ENTRY_MAX {
        return Err(SvcError::bad_param("entry"));
    }
    if action == "remove" {
        crate::syncmirror::remove_here(core, machine, entry)?;
    } else {
        crate::syncmirror::want_copy(core, machine, entry);
    }
    core.emit_all("sync.handoff.changed", json!({}));
    Ok(json!({"ok": true}))
}

fn links_now(core: &Arc<Core>) -> Value {
    let found = crate::syncauto::links(core, &json!({}), &host_caller());
    found.unwrap_or_default()
}

fn mirror_now(core: &Arc<Core>) -> Value {
    let found = crate::syncmirror::get(core, &json!({}), &host_caller());
    found.unwrap_or_default()
}

// ---- peers -------------------------------------------------------------------------------------

/// One paired computer of `sync.handoff.get`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PeerRow {
    machine: String,
    name: String,
    online: bool,
    last_seen: u64,
    last_change: Option<u64>,
    mirror: bool,
}

/// The mirror's computers and the links' peers, with `online`/`lastSeen` from `GET /vault` and
/// `lastChange` = the newest Get from their links.
fn peer_rows(
    mirror: &Value,
    machines: &[crate::syncnet::VaultMachine],
    links: &[crate::syncauto::LinkRec],
    me: &str,
) -> Vec<PeerRow> {
    let mut rows: Vec<PeerRow> = Vec::new();
    let peers = mirror.get("peers").and_then(Value::as_array);
    for peer in peers.into_iter().flatten() {
        let on = peer.get("on").and_then(Value::as_bool) == Some(true);
        let id = str_of(peer, "machineId");
        add_peer(&mut rows, id, str_of(peer, "name"), on, me);
    }
    for l in links {
        add_peer(&mut rows, &l.peer_machine, &l.peer_name, false, me);
    }
    for row in &mut rows {
        if let Some(m) = machines.iter().find(|m| m.machine_id == row.machine) {
            row.online = m.online;
            row.last_seen = m.last_seen;
        }
        let gets = links.iter().filter(|l| l.peer_machine == row.machine);
        row.last_change = gets.filter_map(|l| l.last_get).max();
    }
    rows
}

fn add_peer(rows: &mut Vec<PeerRow>, id: &str, name: &str, mirror: bool, me: &str) {
    if id == me || !crate::syncfmt::valid_machine(id) {
        return;
    }
    if let Some(row) = rows.iter_mut().find(|r| r.machine == id) {
        row.mirror |= mirror;
        return;
    }
    rows.push(PeerRow {
        machine: id.to_string(),
        name: crate::syncfmt::clean_text(name, 64),
        online: false,
        last_seen: 0,
        last_change: None,
        mirror,
    });
}

fn peer_value(r: &PeerRow) -> Value {
    json!({
        "machineId": r.machine, "name": r.name, "online": r.online, "lastSeen": r.last_seen,
        "lastChange": r.last_change, "mirror": r.mirror,
    })
}

// ---- budgets (C13) -----------------------------------------------------------------------------

/// What the budgets need of `GET /usage` and `GET /vault`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct UsageFacts {
    quota: u64,
    ttl_days: u64,
    short: bool,
}

impl UsageFacts {
    fn of(usage: Option<&Value>, short: Option<bool>) -> Option<UsageFacts> {
        let u = usage?;
        let quota = u.get("quota").and_then(Value::as_u64).filter(|q| *q > 0)?;
        let ttl_days = u.get("ttlDays").and_then(Value::as_u64).unwrap_or(30);
        Some(UsageFacts {
            quota,
            ttl_days,
            short: short == Some(true),
        })
    }
}

/// Today's bytes for a class with `pct` percent of the quota. Relay 1.5 drops an object that no
/// kept version lists a day later, so (share − pinned) / 2; relay 1.4 keeps each object for
/// `ttlDays` plus one day, so share / (ttlDays + 1). `None` while the usage is not known.
fn allowance(u: Option<UsageFacts>, pct: u64, pinned: u64) -> Option<u64> {
    let u = u?;
    let share = u.quota / 100 * pct;
    if u.short {
        return Some(share.saturating_sub(pinned) / 2);
    }
    Some(share / u.ttl_days.saturating_add(1))
}

/// Counts `bytes` of `class` on `day` when they fit `allow` (`None`: not known, so they fit).
fn charge(b: &mut Budget, class: &str, bytes: u64, allow: Option<u64>, day: u64) -> bool {
    if b.day != day {
        b.day = day;
        b.claude = 0;
        b.fullvt = 0;
        b.over.clear();
    }
    let used = match class {
        "claude" => &mut b.claude,
        "fullvt" => &mut b.fullvt,
        "files" => {
            add_files(&mut b.files, day, bytes);
            return true;
        }
        _ => return true,
    };
    let next = used.saturating_add(bytes);
    if allow.is_some_and(|a| next > a) {
        b.over.insert(class.to_string());
        return false;
    }
    *used = next;
    true
}

fn add_files(files: &mut Vec<(u64, u64)>, day: u64, bytes: u64) {
    files.retain(|(d, _)| d.saturating_add(FILES_DAYS) > day);
    if let Some(entry) = files.iter_mut().find(|(d, _)| *d == day) {
        entry.1 = entry.1.saturating_add(bytes);
        return;
    }
    files.push((day, bytes));
}

/// The 7-day average of file uploads, kept `ttlDays` + 1 days, is more than the files' share.
fn files_over(files: &[(u64, u64)], u: Option<UsageFacts>) -> bool {
    let Some(u) = u else {
        return false;
    };
    let sum: u64 = files.iter().map(|(_, b)| *b).sum();
    let kept = (sum / FILES_DAYS).saturating_mul(u.ttl_days.saturating_add(1));
    kept > u.quota / 100 * FILES_PCT
}

// ---- problems (C12) ----------------------------------------------------------------------------

/// A row of "Sync problems".
#[derive(Clone, Debug, PartialEq, Eq)]
struct Problem {
    kind: &'static str,
    project: Option<Project>,
    text: String,
    action: Option<&'static str>,
    /// The other computer the row is about (empty: none).
    machine: String,
    at: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Project {
    name: String,
    ws: String,
    top: String,
}

/// A link as the problem rows see it (`sync.links` plus the secret-named files held back).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LinkFact {
    project: Project,
    machine: String,
    peer: String,
    state: String,
    detail: String,
    conflicts: usize,
    secret: Vec<String>,
}

/// Everything the problem rows are made of.
#[derive(Clone, Debug, Default)]
struct Facts {
    links: Vec<LinkFact>,
    /// The mirror's own rows ([`crate::syncmirror::problems`]).
    mirror: Vec<Value>,
    /// `relay.state` of `sync.handoff.get`.
    relay: String,
    on: bool,
    used: u64,
    quota: u64,
    short: Option<bool>,
    claude_on: bool,
    /// The budget classes refused today.
    over: Vec<String>,
    files_over: bool,
    /// Away items of Gets whose commits went to a `-from-` branch.
    from_branch: Vec<Value>,
    shelf: Value,
    claude: Value,
    now: u64,
}

fn problem(
    kind: &'static str,
    project: Option<&Project>,
    text: String,
    action: Option<&'static str>,
    at: u64,
) -> Problem {
    Problem {
        kind,
        project: project.cloned(),
        text,
        action,
        machine: String::new(),
        at,
    }
}

fn problem_value(p: &Problem) -> Value {
    let mut v = json!({"kind": p.kind, "text": p.text, "at": p.at});
    if let Some(pr) = &p.project {
        let project = json!({"name": pr.name, "ws": pr.ws, "top": pr.top});
        set_field(&mut v, "project", project);
    }
    if let Some(a) = p.action {
        set_field(&mut v, "action", Value::from(a));
    }
    if !p.machine.is_empty() {
        set_field(&mut v, "machineId", Value::from(p.machine.as_str()));
    }
    v
}

/// The rows, in this order: links, the mirror's (its repositories, then its worktrees),
/// from-branches, the server, the budgets, then the shelf's and the conversations' own.
fn build_problems(f: &Facts) -> Vec<Value> {
    let mut rows = Vec::new();
    for l in &f.links {
        rows.extend(link_problems(l, f.now).iter().map(problem_value));
    }
    rows.extend(f.mirror.iter().cloned());
    let mut out = Vec::new();
    for item in &f.from_branch {
        out.push(from_branch_problem(item, f.now));
    }
    out.extend(server_problems(f));
    for class in &f.over {
        let what = match class.as_str() {
            "claude" => "conversations",
            "fullvt" => "terminal history",
            _ => continue,
        };
        let text = format!("Your server is nearly full for {what}: {NOT_KEPT}");
        out.push(problem("budget", None, text, None, f.now));
    }
    if f.files_over {
        let what = "file changes: older ones may expire before they are copied.";
        let text = format!("Your server is nearly full for {what}");
        out.push(problem("budget", None, text, None, f.now));
    }
    out.extend(status_problems(&f.shelf, "shelf", f.now));
    out.extend(status_problems(&f.claude, "claude", f.now));
    rows.extend(out.iter().map(problem_value));
    rows
}

fn link_problems(l: &LinkFact, now: u64) -> Vec<Problem> {
    let n = &l.project.name;
    let p = shown_name(&l.peer);
    let d = &l.detail;
    let pr = Some(&l.project);
    let mut out = Vec::new();
    match l.state.as_str() {
        "branch" => {
            let text = format!("{n}: paused. {p} is on {d} and this copy has its own changes.");
            out.push(problem("paused", pr, text, Some("follow"), now));
        }
        "held" => {
            let text = format!("{n}: paused. A file {p} changed has unsaved changes here.");
            out.push(problem("paused", pr, text, Some("open"), now));
        }
        "conflict" => {
            let files = match l.conflicts {
                0 => "Some files".to_string(),
                1 => "1 file".to_string(),
                c => format!("{c} files"),
            };
            let text = format!("{n}: {files} changed on both computers.");
            out.push(problem("conflict", pr, text, Some("open"), now));
        }
        "error" => {
            let why = if d.is_empty() {
                "sync stopped"
            } else {
                d.as_str()
            };
            let text = format!("{n}: {why}");
            out.push(problem("error", pr, text, Some("details"), now));
        }
        _ => {}
    }
    if let Some(first) = l.secret.first() {
        let text = match l.secret.len() {
            1 => format!("{n}: {first} was not copied (its name looks like a key file)."),
            k => {
                let more = k - 1;
                let they = "their names look like key files";
                format!("{n}: {first} and {more} more were not copied ({they}).")
            }
        };
        out.push(problem("secret", pr, text, None, now));
    }
    for row in &mut out {
        row.machine.clone_from(&l.machine);
    }
    out
}

fn from_branch_problem(item: &Value, now: u64) -> Problem {
    let n = str_of(item, "project");
    let p = shown_name(str_of(item, "name"));
    let f = str_of(item, "fromBranch");
    let b = str_of(item, "branch");
    let why = format!("this computer has commits on {b} that {p} never got.");
    let text = format!("{n}: {p}'s commits are on branch {f} because {why}");
    let project = Project {
        name: n.to_string(),
        ws: str_of(item, "ws").to_string(),
        top: String::new(),
    };
    let at = item.get("at").and_then(Value::as_u64).unwrap_or(now);
    let mut row = problem("frombranch", Some(&project), text, Some("open"), at);
    row.machine = str_of(item, "machine").to_string();
    row
}

fn server_problems(f: &Facts) -> Vec<Problem> {
    let mut out = Vec::new();
    match f.relay.as_str() {
        "full" => {
            let (u, q) = (mb(f.used), mb(f.quota));
            let first = "New changes are not uploaded.";
            let then = "Free space on the server or raise SYNC_QUOTA_MB.";
            let text = format!("Your server is full ({u} of {q} MB). {first} {then}");
            out.push(problem("full", None, text, None, f.now));
        }
        "old" => {
            let text = "Your server needs relay 1.3 or newer for terminals and Claude.";
            out.push(problem("old", None, text.to_string(), None, f.now));
        }
        "nokey" if f.on => {
            let text = "The sync key is locked. Allow TermPocket in the keychain.";
            out.push(problem("nokey", None, text.to_string(), None, f.now));
        }
        "ok" if f.claude_on && f.short == Some(false) => {
            let text = "Update your server to relay 1.5 to keep more conversations.";
            out.push(problem("old", None, text.to_string(), None, f.now));
        }
        _ => {}
    }
    out
}

/// The rows a status brings (`syncshelf::status`, `syncclaude::status`): its `problems` (texts
/// or rows) and its `error`.
fn status_problems(v: &Value, kind: &'static str, now: u64) -> Vec<Problem> {
    let mut out = Vec::new();
    let list = v.get("problems").and_then(Value::as_array);
    for item in list.into_iter().flatten() {
        let text = match item {
            Value::String(s) => s.as_str(),
            _ => str_of(item, "text"),
        };
        if text.is_empty() {
            continue;
        }
        let text = crate::syncfmt::clean_text(text, 300);
        let row_kind = known_kind(str_of(item, "kind")).unwrap_or(kind);
        let at = item.get("at").and_then(Value::as_u64).unwrap_or(now);
        out.push(problem(row_kind, None, text, None, at));
    }
    let error = str_of(v, "error");
    if !error.is_empty() {
        let text = crate::syncfmt::clean_text(error, 300);
        out.push(problem(kind, None, text, None, now));
    }
    out
}

fn known_kind(kind: &str) -> Option<&'static str> {
    KINDS.iter().find(|k| **k == kind).copied()
}

/// A computer's name as the texts show it.
fn shown_name(name: &str) -> &str {
    if name.is_empty() {
        return "the other computer";
    }
    name
}

/// Bytes as MB (MiB) with thousands separators: `1,800`.
fn mb(bytes: u64) -> String {
    let digits = (bytes / MIB).to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn link_facts(links: &Value, views: &[LinkView], picks: &[PickInfo]) -> Vec<LinkFact> {
    let mut out = Vec::new();
    let list = links.get("links").and_then(Value::as_array);
    for l in list.into_iter().flatten() {
        let ws = str_of(l, "ws");
        let mut secret = Vec::new();
        for v in views.iter().filter(|v| v.ws == ws) {
            secret.extend(v.secret.iter().cloned());
        }
        let conflicts = l.get("conflicts").and_then(Value::as_array);
        let peer = l.get("peer");
        let field = |k: &str| peer.map(|p| str_of(p, k)).unwrap_or_default().to_string();
        out.push(LinkFact {
            project: project_of(ws, str_of(l, "root")),
            machine: field("machineId"),
            peer: field("name"),
            state: str_of(l, "state").to_string(),
            detail: str_of(l, "detail").to_string(),
            conflicts: conflicts.map_or(0, Vec::len),
            secret,
        });
    }
    for v in views {
        if v.secret.is_empty() || out.iter().any(|f| f.project.ws == v.ws) {
            continue;
        }
        let pick = picks.iter().find(|i| i.ws == v.ws);
        let mut project = project_of(&v.ws, "");
        project.name = pick.map(|i| i.name.clone()).unwrap_or_default();
        out.push(LinkFact {
            project,
            state: v.state.clone(),
            secret: v.secret.clone(),
            ..LinkFact::default()
        });
    }
    out
}

fn project_of(ws: &str, top: &str) -> Project {
    Project {
        name: name_of(top),
        ws: ws.to_string(),
        top: top.to_string(),
    }
}

/// The last part of a path (either separator).
fn name_of(top: &str) -> String {
    let name = top.rsplit(['/', '\\']).find(|p| !p.is_empty());
    name.unwrap_or(top).to_string()
}

fn top_name(top: &Path) -> String {
    name_of(&display(top))
}

// ---- map (C11.1) -------------------------------------------------------------------------------

/// A link to the peer, for [`map_in`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MapLink {
    ws: String,
    wt: String,
    /// The checkout's top on the peer, as the peer writes it.
    peer_top: String,
    /// The checkout's top here.
    top: PathBuf,
    worktree: bool,
    caught_up: bool,
}

/// The link whose peer top holds `path`, deepest first (a link whose folder is gone here is
/// skipped), and the deepest existing folder here. A Windows path compares without case and
/// with either separator; `..` and parts that cannot be joined here stop the descent.
fn map_in(links: &[MapLink], path: &str, is_dir: &dyn Fn(&Path) -> bool) -> Option<Mapped> {
    let mut found: Vec<(usize, &MapLink, Vec<String>)> = Vec::new();
    for l in links {
        let windows = looks_windows(&l.peer_top) || looks_windows(path);
        let top = path_parts(&l.peer_top, windows);
        let parts = path_parts(path, windows);
        if top.is_empty() || !starts_with_parts(&parts, &top, windows) {
            continue;
        }
        let rest = parts.get(top.len()..).unwrap_or_default().to_vec();
        found.push((top.len(), l, rest));
    }
    found.sort_by_key(|(depth, _, _)| std::cmp::Reverse(*depth));
    let (_, l, rest) = found
        .into_iter()
        .find(|(_, l, _)| is_dir(l.top.as_path()))?;
    let mut deepest = l.top.clone();
    for part in &rest {
        if !safe_part(part) {
            break;
        }
        let next = deepest.join(part);
        if !is_dir(next.as_path()) {
            break;
        }
        deepest = next;
    }
    let how = if rest.is_empty() {
        "exact"
    } else if l.worktree {
        "worktree"
    } else {
        "repo"
    };
    Some(Mapped {
        ws: l.ws.clone(),
        path: deepest,
        top: l.top.clone(),
        wt: l.wt.clone(),
        how,
        caught_up: l.caught_up,
    })
}

/// A Windows path: it starts with a drive (`C:`) or `\\`.
fn looks_windows(path: &str) -> bool {
    let drive = matches!(path.as_bytes(), [d, b':', ..] if d.is_ascii_alphabetic());
    drive || path.starts_with(r"\\")
}

/// The parts of a path; a root (`/` or `//`) is a part of its own. A Windows path loses its
/// `\\?\` prefix and splits at both separators.
fn path_parts(path: &str, windows: bool) -> Vec<String> {
    let mut text = path.to_string();
    if windows {
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            text = format!(r"\\{rest}");
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            text = rest.to_string();
        }
        text = text.replace('\\', "/");
    }
    let mut out = Vec::new();
    if text.starts_with("//") {
        out.push("//".to_string());
    } else if text.starts_with('/') {
        out.push("/".to_string());
    }
    for part in text.split('/') {
        if !part.is_empty() && part != "." {
            out.push(part.to_string());
        }
    }
    out
}

fn starts_with_parts(path: &[String], top: &[String], windows: bool) -> bool {
    if path.len() < top.len() {
        return false;
    }
    path.iter().zip(top).all(|(a, b)| same_part(a, b, windows))
}

fn same_part(a: &str, b: &str, windows: bool) -> bool {
    if windows {
        let fold = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
        return fold(a) == fold(b);
    }
    a == b
}

/// A part that can be joined to a folder here: not `..`, no separator, drive or stream colon.
fn safe_part(part: &str) -> bool {
    part != ".." && !part.contains(['/', '\\', ':'])
}

/// The first root of workspace `ws`, without loading it into the registry.
fn ws_root(core: &Core, ws: &str) -> Option<PathBuf> {
    if !crate::workspace::valid_ws(ws) {
        return None;
    }
    let w = crate::workspace::load(core, ws).ok()?;
    w.roots.first().cloned()
}

// ---- away journal (C12) ------------------------------------------------------------------------

fn item_value(item: &AwayItem, at: u64) -> Value {
    let mut v = json!({ "at": at });
    match item {
        AwayItem::Conversation {
            sid,
            title,
            holder,
            name,
            live,
        } => {
            put(&mut v, "kind", "conversation");
            put(&mut v, "sid", sid.as_str());
            put(&mut v, "title", title.as_str());
            put(&mut v, "holder", holder.as_str());
            put(&mut v, "name", name.as_str());
            put(&mut v, "live", *live);
        }
        AwayItem::Got {
            machine,
            name,
            project,
            ws,
            files,
            commits,
            branch,
            from_branch,
            batch,
        } => {
            put(&mut v, "kind", "got");
            put(&mut v, "machine", machine.as_str());
            put(&mut v, "name", name.as_str());
            put(&mut v, "project", project.as_str());
            put(&mut v, "ws", ws.as_str());
            put(&mut v, "files", *files);
            put(&mut v, "commits", *commits);
            put(&mut v, "branch", json!(branch));
            put(&mut v, "fromBranch", json!(from_branch));
            put(&mut v, "batch", batch.as_str());
        }
        AwayItem::Paused {
            machine,
            name,
            project,
            ws,
            kind,
            text,
        } => {
            put(&mut v, "kind", "paused");
            put(&mut v, "machine", machine.as_str());
            put(&mut v, "name", name.as_str());
            put(&mut v, "ws", ws.as_str());
            let place = json!({"name": project, "ws": ws});
            let row = json!({"kind": kind, "text": text, "project": place});
            put(&mut v, "problem", row);
        }
    }
    v
}

fn put(v: &mut Value, key: &str, x: impl Into<Value>) {
    set_field(v, key, x.into());
}

/// Adds an item; a newer one of the same conversation, Get batch or stopped folder replaces it.
fn note_item(a: &mut Away, item: Value, now: u64) {
    prune_away(a, now);
    let key = item_key(&item);
    a.items.retain(|old| item_key(old) != key);
    a.items.push(item);
    if a.items.len() > AWAY_ITEMS_MAX {
        let extra = a.items.len() - AWAY_ITEMS_MAX;
        a.items = a.items.split_off(extra);
    }
}

/// The same item but for its time.
fn same_item(a: &Value, b: &Value) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    set_field(&mut a, "at", Value::Null);
    set_field(&mut b, "at", Value::Null);
    a == b
}

fn item_key(v: &Value) -> String {
    let kind = str_of(v, "kind");
    let id = match kind {
        "conversation" => str_of(v, "sid"),
        "got" => str_of(v, "batch"),
        _ => str_of(v, "ws"),
    };
    format!("{kind}\n{id}")
}

/// Drops the items older than 7 days; an empty journal that old closes.
fn prune_away(a: &mut Away, now: u64) {
    a.items
        .retain(|i| at_of(i).saturating_add(AWAY_KEEP_MS) > now);
    if a.items.is_empty() && a.until.saturating_add(AWAY_KEEP_MS) <= now {
        *a = Away::default();
    }
}

/// This computer was away from `from` until `now`: the journal opens (one that still has items
/// keeps its start).
fn open_away(a: &mut Away, from: u64, now: u64) {
    prune_away(a, now);
    if a.since == 0 || a.items.is_empty() {
        a.since = from;
    }
    a.until = now;
}

fn at_of(v: &Value) -> u64 {
    v.get("at").and_then(Value::as_u64).unwrap_or(0)
}

/// One computer's part of "While you were away".
#[derive(Default)]
struct PeerAway {
    name: String,
    projects: Vec<ProjectAway>,
    conversations: Vec<Value>,
    problems: Vec<Value>,
}

/// What came into one folder from a computer.
#[derive(Default)]
struct ProjectAway {
    name: String,
    ws: String,
    files: u64,
    commits: u64,
    branch: Option<String>,
    from_branch: Option<String>,
}

/// `sync.handoff.away`'s answer: the journal by computer; `problems` are each computer's rows
/// now, as (machineId, row).
fn away_value(a: &Away, problems: &[(String, Value)]) -> Value {
    let mut peers: BTreeMap<String, PeerAway> = BTreeMap::new();
    for item in &a.items {
        let kind = str_of(item, "kind");
        let machine = match kind {
            "conversation" => str_of(item, "holder"),
            _ => str_of(item, "machine"),
        };
        let peer = peers.entry(machine.to_string()).or_default();
        if peer.name.is_empty() {
            peer.name = str_of(item, "name").to_string();
        }
        match kind {
            "conversation" => peer.conversations.push(conversation_row(item)),
            "got" => add_project(&mut peer.projects, item),
            "paused" => {
                let mut row = item.get("problem").cloned().unwrap_or_default();
                set_field(&mut row, "at", Value::from(at_of(item)));
                peer.problems.push(row);
            }
            _ => {}
        }
    }
    for (machine, row) in problems {
        if let Some(peer) = peers.get_mut(machine) {
            peer.problems.push(row.clone());
        }
    }
    let mut list = Vec::new();
    for (machine, peer) in peers {
        let mut projects = Vec::new();
        for pr in &peer.projects {
            let mut v = json!({"name": pr.name, "ws": pr.ws, "files": pr.files});
            put(&mut v, "commits", pr.commits);
            if let Some(b) = &pr.branch {
                put(&mut v, "branch", b.as_str());
            }
            if let Some(b) = &pr.from_branch {
                put(&mut v, "fromBranch", b.as_str());
            }
            projects.push(v);
        }
        list.push(json!({
            "machineId": machine, "name": peer.name, "projects": projects,
            "conversations": peer.conversations, "problems": peer.problems,
        }));
    }
    let since = (a.since > 0).then_some(a.since);
    let until = (a.until > 0).then_some(a.until);
    json!({"since": since, "until": until, "peers": list})
}

fn conversation_row(item: &Value) -> Value {
    let live = item.get("live").and_then(Value::as_bool) == Some(true);
    json!({
        "sid": str_of(item, "sid"), "title": str_of(item, "title"),
        "holder": str_of(item, "holder"), "name": str_of(item, "name"), "live": live,
    })
}

/// Adds a Get to its folder's row (files and commits add up; the newest branch wins).
fn add_project(list: &mut Vec<ProjectAway>, item: &Value) {
    let num = |k: &str| item.get(k).and_then(Value::as_u64).unwrap_or(0);
    let text = |k: &str| Some(str_of(item, k).to_string()).filter(|t| !t.is_empty());
    let ws = str_of(item, "ws");
    if !list.iter().any(|p| p.ws == ws) {
        list.push(ProjectAway {
            name: str_of(item, "project").to_string(),
            ws: ws.to_string(),
            ..ProjectAway::default()
        });
    }
    let Some(row) = list.iter_mut().find(|p| p.ws == ws) else {
        return;
    };
    row.files = row.files.saturating_add(num("files"));
    row.commits = row.commits.saturating_add(num("commits"));
    if let Some(b) = text("branch") {
        row.branch = Some(b);
    }
    if let Some(b) = text("fromBranch") {
        row.from_branch = Some(b);
    }
}

// ---- discovery (C3) ----------------------------------------------------------------------------

/// Where a folder was found, best first (C3's priority).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Prio {
    Terminal,
    Window,
    Mirror,
    Claude,
    Recent,
    Worktree,
}

/// A folder some source names.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Source {
    path: PathBuf,
    prio: Prio,
    /// Its activity (ms): now for live sources, else the last time it was used.
    at: u64,
    /// The user opened it as a window workspace (see [`private_top`]).
    window: bool,
}

/// A checkout to publish.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Cand {
    repo_key: String,
    wt: String,
    top: PathBuf,
    main: bool,
    prio: Prio,
    at: u64,
    window: bool,
}

/// The checkouts published, in priority order, and how many the cap left out.
#[derive(Clone, Debug, Default)]
struct Plan {
    picks: Vec<Cand>,
    over: usize,
}

/// The home folder and the data folders, for the privacy rule.
#[derive(Clone, Debug, Default)]
struct PlanCx {
    home: PathBuf,
    data: Vec<PathBuf>,
}

/// Adds a folder; one found twice keeps its best priority and newest time, and counts as a
/// window when either does.
fn add_source(list: &mut Vec<Source>, path: &Path, prio: Prio, at: u64, window: bool) {
    if !path.is_absolute() {
        return;
    }
    if let Some(s) = list.iter_mut().find(|s| same_path(&s.path, path)) {
        s.prio = s.prio.min(prio);
        s.at = s.at.max(at);
        s.window |= window;
        return;
    }
    list.push(Source {
        path: path.to_path_buf(),
        prio,
        at,
        window,
    });
}

/// The checkouts of the sources (`lookup`: the repository of a source, `None` without git).
fn cands_from(sources: &[Source], mut lookup: impl FnMut(&Source) -> Option<Cand>) -> Vec<Cand> {
    let mut out = Vec::new();
    for s in sources {
        if let Some(c) = lookup(s) {
            out.push(c);
        }
    }
    out
}

/// C3's choice: one entry per checkout (best priority, newest time, window when any), the
/// private tops left out unless opened as a window, then in priority order (newest first within
/// one) at most 1 main checkout and 8 worktrees per repository, and 96 in all.
fn plan_picks(cands: Vec<Cand>, cx: &PlanCx) -> Plan {
    let mut index: HashMap<(String, String), usize> = HashMap::new();
    let mut list: Vec<Cand> = Vec::new();
    for c in cands {
        let key = (c.repo_key.clone(), c.wt.clone());
        if let Some(b) = index.get(&key).and_then(|i| list.get_mut(*i)) {
            b.prio = b.prio.min(c.prio);
            b.at = b.at.max(c.at);
            b.window |= c.window;
            continue;
        }
        index.insert(key, list.len());
        list.push(c);
    }
    list.retain(|c| c.window || !private_top(&c.top, cx));
    list.sort_by_key(|c| (c.prio, std::cmp::Reverse(c.at), c.top.clone()));
    let mut per_repo: HashMap<String, (usize, usize)> = HashMap::new();
    let mut plan = Plan::default();
    for c in list {
        let n = per_repo.entry(c.repo_key.clone()).or_default();
        let fits = if c.main { n.0 < 1 } else { n.1 < WT_PER_REPO };
        if !fits {
            continue;
        }
        if plan.picks.len() >= PUBLISH_MAX {
            plan.over += 1;
            continue;
        }
        if c.main {
            n.0 += 1;
        } else {
            n.1 += 1;
        }
        plan.picks.push(c);
    }
    plan
}

/// The privacy rule (C3): the home folder, a drive or file system root, a parent of the data
/// folders or a folder inside them.
fn private_top(top: &Path, cx: &PlanCx) -> bool {
    if top.parent().is_none() || same_path(top, &cx.home) {
        return true;
    }
    let near = |d: &PathBuf| path_starts_with(d, top) || path_starts_with(top, d);
    cx.data.iter().any(near)
}

/// The picks that get a watcher: live terminal folders, open windows and mirror copies first,
/// then the newest activity; at most 64.
fn watch_order(picks: &[Cand]) -> Vec<usize> {
    let mut first = Vec::new();
    let mut rest = Vec::new();
    for (i, c) in picks.iter().enumerate() {
        if c.prio <= Prio::Mirror {
            first.push(i);
        } else {
            rest.push(i);
        }
    }
    rest.sort_by_key(|i| std::cmp::Reverse(picks.get(*i).map_or(0, |c| c.at)));
    first.extend(rest);
    first.truncate(WATCH_MAX);
    first
}

/// C3's removal rule: the folder is gone for a day, or the checkout left every source 7 days
/// ago with no changes and nothing unpushed.
fn should_drop(ck: &CheckoutEntry, listed: bool, gone_for: Option<u64>, now: u64) -> bool {
    if gone_for.is_some_and(|t| t >= GONE_MS) {
        return true;
    }
    if listed || gone_for.is_some() {
        return false;
    }
    let idle = now.saturating_sub(ck.last_seen) >= LEFT_MS;
    idle && ck.changes == 0 && ck.unpushed == 0
}

/// The folders of live and dormant terminals: `cwdNow`, `cwd`, Claude's `cwd` and `lastCwd`.
fn terminal_folders(list: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for t in list.as_array().into_iter().flatten() {
        let flag = |k: &str| t.get(k).and_then(Value::as_bool) == Some(true);
        if flag("exited") && !flag("dormant") {
            continue;
        }
        let claude = t.get("claude");
        let found = [
            t.get("cwdNow"),
            t.get("cwd"),
            claude.and_then(|c| c.get("cwd")),
            claude.and_then(|c| c.get("lastCwd")),
        ];
        for v in found.into_iter().flatten() {
            if let Some(path) = v.as_str().filter(|p| !p.is_empty()) {
                out.push(PathBuf::from(path));
            }
        }
    }
    out
}

/// The last `cwd` in a transcript's tail (the first line may be cut).
fn last_cwd_in(tail: &[u8]) -> Option<String> {
    for line in tail.split(|b| *b == b'\n').rev() {
        let line = line.trim_ascii();
        if line.first() != Some(&b'{') {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let cwd = str_of(&v, "cwd");
        if !cwd.is_empty() {
            return Some(cwd.to_string());
        }
    }
    None
}

/// The last `cwd` in the last 64 KiB of a transcript.
fn tail_cwd(file: &Path) -> Option<String> {
    let mut f = std::fs::File::open(file).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(TX_TAIL))).ok()?;
    let mut tail = Vec::new();
    f.take(TX_TAIL).read_to_end(&mut tail).ok()?;
    last_cwd_in(&tail)
}

/// Claude's config folders in the home folder (`.claude`, `.claude-a`, …).
fn config_dirs(home: &Path) -> Vec<PathBuf> {
    let Ok(list) = std::fs::read_dir(home) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in list.flatten() {
        let name = e.file_name();
        let path = e.path();
        if valid_cfg_name(&name.to_string_lossy()) && path.is_dir() {
            out.push(path);
        }
    }
    out.sort();
    out
}

/// `(file, mtime)` of the transcripts under `<config>/projects/*/` changed after `after` (ms).
/// The `projects` folders can be junctions to one another: each real folder is read once.
fn recent_transcripts(home: &Path, after: u64) -> Vec<(PathBuf, u64)> {
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();
    for dir in config_dirs(home) {
        let Ok(real) = dunce::canonicalize(dir.join("projects")) else {
            continue;
        };
        let Ok(list) = std::fs::read_dir(&real) else {
            continue;
        };
        if !seen.insert(real) {
            continue;
        }
        for project in list.flatten() {
            let Ok(files) = std::fs::read_dir(project.path()) else {
                continue;
            };
            for f in files.flatten() {
                let path = f.path();
                if path.extension().is_none_or(|e| e != "jsonl") {
                    continue;
                }
                let at = f.metadata().map(|m| mtime_ms(&m)).unwrap_or(0);
                if at > after {
                    out.push((path, at));
                }
            }
        }
    }
    out
}

/// The folders of Claude's transcripts changed in the last day, newest first (C3): this finds
/// Claude in terminals outside TermPocket too.
fn transcript_cwds(home: &Path, now: u64) -> Vec<(PathBuf, u64)> {
    let mut files = recent_transcripts(home, now.saturating_sub(TX_RECENT_MS));
    files.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    files.truncate(TX_MAX);
    let mut out = Vec::new();
    for (file, at) in files {
        if let Some(cwd) = tail_cwd(&file) {
            out.push((PathBuf::from(cwd), at));
        }
    }
    out
}

/// Terminal folders, open windows and Claude's last folders: compared every 60 s.
fn quick_sources(core: &Core, now: u64) -> Vec<Source> {
    let mut out = Vec::new();
    for path in terminal_folders(&crate::ptysess::list(core, None)) {
        add_source(&mut out, &path, Prio::Terminal, now, false);
    }
    for w in core.loaded() {
        if core.room_size(&w.ws) == 0 {
            continue;
        }
        for root in &w.roots {
            add_source(&mut out, root, Prio::Window, now, true);
        }
    }
    for path in crate::syncclaude::last_cwds(core) {
        add_source(&mut out, &path, Prio::Claude, now, false);
    }
    out
}

/// Recent, the mirror copies and the folders of Claude's recent transcripts.
fn slow_sources(core: &Arc<Core>, now: u64) -> Vec<Source> {
    let mut out = Vec::new();
    for (_, roots, at) in crate::workspace::recent_roots(core) {
        for root in &roots {
            add_source(&mut out, root, Prio::Recent, at, true);
        }
    }
    for path in mirror_copies(&mirror_now(core)) {
        add_source(&mut out, &path, Prio::Mirror, now, false);
    }
    let home = crate::ptyhost::home_dir();
    for (cwd, at) in transcript_cwds(&home, now) {
        add_source(&mut out, &cwd, Prio::Claude, at, false);
    }
    out
}

/// The folders of the mirror's copies here.
fn mirror_copies(mirror: &Value) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let peers = mirror.get("peers").and_then(Value::as_array);
    for peer in peers.into_iter().flatten() {
        let repos = peer.get("repos").and_then(Value::as_array);
        for r in repos.into_iter().flatten() {
            let top = str_of(r, "top");
            if str_of(r, "state") == "copied" && !top.is_empty() {
                out.push(PathBuf::from(top));
            }
        }
    }
    out
}

fn paths_of(sources: &[Source]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = sources.iter().map(|s| s.path.clone()).collect();
    out.sort();
    out
}

/// The worker's discovery state.
#[derive(Default)]
struct Disc {
    /// A source folder's repository (`None`: not in one) and when it was looked up.
    resolved: HashMap<PathBuf, (Instant, Option<RepoLoc>)>,
    /// The last full pass's slow sources and worktrees.
    slow: Vec<Source>,
    worktrees: Vec<Cand>,
    /// A candidate's repository, by worktree id.
    locs: HashMap<String, RepoLoc>,
    /// When a worktree was last set up, and its workspace (`None`: not published).
    done: HashMap<String, (Instant, Option<String>)>,
    /// The folders of the last compare.
    quick: Vec<PathBuf>,
    /// Since when a published checkout's folder is gone (ms).
    gone: HashMap<String, u64>,
}

fn resolve(d: &mut Disc, path: &Path) -> Option<RepoLoc> {
    if let Some((at, found)) = d.resolved.get(path) {
        if at.elapsed() < RESOLVE_TTL {
            return found.clone();
        }
    }
    let found = if path.is_dir() {
        probe_repo(path)
    } else {
        None
    };
    if d.resolved.len() >= RESOLVE_MAX {
        d.resolved.clear();
    }
    d.resolved
        .insert(path.to_path_buf(), (Instant::now(), found.clone()));
    found
}

fn probe_repo(path: &Path) -> Option<RepoLoc> {
    match crate::git::repo_loc(path) {
        RepoProbe::Repo(loc) => Some(loc),
        _ => None,
    }
}

fn resolve_cand(d: &mut Disc, machine: &str, s: &Source) -> Option<Cand> {
    let loc = resolve(d, &s.path)?;
    let c = cand_of(machine, &loc, s.prio, s.at, s.window);
    d.locs.insert(c.wt.clone(), loc);
    Some(c)
}

fn cand_of(machine: &str, loc: &RepoLoc, prio: Prio, at: u64, window: bool) -> Cand {
    Cand {
        repo_key: crate::syncgit::repo_key(&loc.common),
        wt: crate::synckey::worktree_id(machine, &loc.git_dir),
        top: loc.top.clone(),
        main: same_path(&loc.git_dir, &loc.common),
        prio,
        at,
        window,
    }
}

/// The linked worktrees of each repository found (C6.1): published when a source is inside,
/// when it was made in the last day, or when it has changes or unpushed commits; at most 8 per
/// repository, newest activity first. A locked one is left alone, as `syncwt::discover` does: `git
/// worktree add` locks a mirror's new copy until its files are there.
fn worktree_cands(
    d: &mut Disc,
    machine: &str,
    cands: &[Cand],
    sources: &[Source],
    now: u64,
) -> Vec<Cand> {
    let mut repos: BTreeMap<String, PathBuf> = BTreeMap::new();
    for c in cands {
        let top = c.top.clone();
        repos.entry(c.repo_key.clone()).or_insert(top);
    }
    let mut out = Vec::new();
    for top in repos.values() {
        let Ok(list) = crate::syncgit::worktrees(top) else {
            continue;
        };
        let mut linked: Vec<(u64, PathBuf)> = Vec::new();
        for wt in list {
            if wt.main || wt.bare || wt.prunable || wt.locked || !wt.path.is_dir() {
                continue;
            }
            linked.push((activity(&wt.path), wt.path));
        }
        linked.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
        let mut taken = 0;
        for (at, path) in linked.into_iter().take(WT_LOOK) {
            if taken >= WT_PER_REPO {
                break;
            }
            let inside = sources.iter().any(|s| path_starts_with(&s.path, &path));
            let new = made_since(&path, now.saturating_sub(WT_NEW_MS));
            if !inside && !new && !busy(&path) {
                continue;
            }
            let Some(loc) = resolve(d, &path) else {
                continue;
            };
            let c = cand_of(machine, &loc, Prio::Worktree, at, false);
            d.locs.insert(c.wt.clone(), loc);
            out.push(c);
            taken += 1;
        }
    }
    out
}

/// The newest of a linked worktree's `index` and `HEAD` (in its git folder) (ms).
fn activity(top: &Path) -> u64 {
    let Some(git_dir) = gitdir_of(top) else {
        return 0;
    };
    let mut at = 0;
    for name in ["index", "HEAD"] {
        if let Ok(m) = std::fs::metadata(git_dir.join(name)) {
            at = at.max(mtime_ms(&m));
        }
    }
    at
}

/// A linked worktree's git folder: `gitdir: <path>` in its `.git` file.
pub(crate) fn gitdir_of(top: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(top.join(".git")).ok()?;
    let dir = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?;
    let dir = PathBuf::from(dir.trim());
    if dir.is_absolute() {
        return Some(dir);
    }
    Some(top.join(dir))
}

/// The folder was made after `after` (ms), where the file system keeps a creation time.
fn made_since(path: &Path, after: u64) -> bool {
    let Ok(made) = std::fs::metadata(path).and_then(|m| m.created()) else {
        return false;
    };
    let ms = made.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    ms > u128::from(after)
}

/// The checkout has changes, or commits on no remote (git runs).
fn busy(top: &Path) -> bool {
    let changed = crate::syncgit::scan(top, "").is_ok_and(|s| !s.entries.is_empty());
    changed || unpushed(top) > 0
}

/// `rev-list --count HEAD --not --remotes` (0 when git fails, e.g. before the first commit).
fn unpushed(top: &Path) -> u32 {
    let args = ["rev-list", "--count", "HEAD", "--not", "--remotes"];
    let out = crate::syncgit::sgit_ok(top, "rev-list", &args, None, crate::syncgit::LONG);
    let text = out.map(|o| String::from_utf8_lossy(&o).trim().to_string());
    text.ok().and_then(|t| t.parse().ok()).unwrap_or(0)
}

/// A linked worktree's folder relative to the main checkout, when it is inside it (`/`-joined).
fn rel_in_main(common: &Path, top: &Path) -> Option<String> {
    if common.file_name().is_none_or(|n| n != ".git") {
        return None;
    }
    let main = common.parent()?;
    let rest = top.strip_prefix(main).ok()?;
    let mut parts = Vec::new();
    for p in rest {
        parts.push(p.to_string_lossy().into_owned());
    }
    if parts.is_empty() || parts.iter().any(|p| p == ".." || p == ".") {
        return None;
    }
    Some(parts.join("/"))
}

/// Publishes a checkout (C3): its hidden workspace, `repos.json`, `checkouts.json` and its
/// publish link. It is done again after 30 minutes; `None` when it is not published (no tags
/// yet, or an error, which is logged).
fn set_up(
    core: &Arc<Core>,
    d: &mut Disc,
    key: &SyncKey,
    machine: &str,
    c: &Cand,
) -> Option<String> {
    if let Some((at, ws)) = d.done.get(&c.wt) {
        if at.elapsed() < REPUBLISH {
            return ws.clone();
        }
    }
    let loc = d.locs.get(&c.wt)?.clone();
    let ws = match publish(core, key, machine, c, &loc) {
        Ok(ws) => ws,
        Err(e) => {
            let name = top_name(&c.top);
            let why = e.message;
            let line = format!("handoff: {name} is not published: {why}");
            core.log(&line);
            None
        }
    };
    d.done.insert(c.wt.clone(), (Instant::now(), ws.clone()));
    ws
}

fn publish(
    core: &Arc<Core>,
    key: &SyncKey,
    machine: &str,
    c: &Cand,
    loc: &RepoLoc,
) -> Result<Option<String>, SvcError> {
    let whole = RepoLoc {
        sub: String::new(),
        ..loc.clone()
    };
    let found = crate::syncgit::scan(&whole.top, "")?;
    let repo = crate::syncgit::repo_from(machine, &whole, &found.info, Some(key))?;
    if c.main && repo.tags.is_empty() {
        return Ok(None);
    }
    let ws = crate::workspace::open_hidden(core, &whole.top)?;
    crate::syncgit::remember(core, &repo, &ws);
    let known = crate::syncwt::checkout(core, &repo.wt);
    let detached = repo.branch.is_none();
    let top = display(&repo.top);
    let rel = rel_in_main(&loc.common, &repo.top).filter(|_| !c.main);
    let (tags, wt_tag, origin) = if c.main {
        (repo.tags, None, None)
    } else {
        let origin = known.and_then(|k| k.origin);
        let origin = origin.unwrap_or_else(|| (machine.to_string(), repo.wt.clone()));
        let tag = key.vault_tag(&format!("wt\n{}\n{}", origin.0, origin.1));
        (vec![tag.clone()], Some(tag), Some(origin))
    };
    let changes = u32::try_from(found.entries.len()).unwrap_or(u32::MAX);
    let ck = CheckoutEntry {
        repo_key: repo.repo_key,
        wt: repo.wt,
        main: c.main,
        main_wt: crate::synckey::worktree_id(machine, &loc.common),
        top,
        rel,
        branch: repo.branch,
        head: repo.head,
        detached,
        tags,
        wt_tag,
        origin,
        hash: repo.hash,
        ws: ws.clone(),
        last_seen: now_ms(),
        changes,
        unpushed: unpushed(&whole.top),
        remade_at: None,
        kept_from: None,
        made_from: None,
        peer_remade: None,
    };
    crate::syncwt::note_checkout(core, ck.clone());
    crate::syncauto::ensure_publish(core, &ck)?;
    Ok(Some(ws))
}

/// Watchers for the first 64 picks in watch order; the discovery's other watchers stop (C3).
/// Nothing when handoff was turned off since generation `gen` began.
fn watch(core: &Arc<Core>, p: &Pub, plan: &[Cand], picks: &[PickInfo], gen: u64) {
    let mut want = BTreeSet::new();
    for i in watch_order(plan) {
        let Some(c) = plan.get(i) else {
            continue;
        };
        if let Some(info) = picks.iter().find(|x| x.wt == c.wt) {
            want.insert(info.ws.clone());
        }
    }
    let before = {
        let mut st = lock(&p.st);
        if st.gen != gen {
            return;
        }
        std::mem::replace(&mut st.watched, want.clone())
    };
    for ws in &want {
        if core.room_size(ws) > 0 {
            continue;
        }
        if let Ok(w) = core.workspace_by_id(ws) {
            crate::watch::ensure_started(core, &w);
        }
    }
    let gone: BTreeSet<String> = before.difference(&want).cloned().collect();
    stop_watchers(core, &gone);
}

/// Removes the publish links that C3's removal rule names.
fn drop_left(core: &Arc<Core>, d: &mut Disc, picks: &[PickInfo], now: u64) {
    for v in crate::syncauto::link_views(core) {
        if v.kind != "publish" {
            continue;
        }
        let Some(ck) = crate::syncwt::checkout(core, &v.wt) else {
            continue;
        };
        let gone_for = if Path::new(&ck.top).is_dir() {
            d.gone.remove(&v.wt);
            None
        } else {
            let since = *d.gone.entry(v.wt.clone()).or_insert(now);
            Some(now.saturating_sub(since))
        };
        let listed = picks.iter().any(|i| i.wt == v.wt);
        if should_drop(&ck, listed, gone_for, now) {
            crate::syncauto::drop_publish(core, &v.wt);
            d.gone.remove(&v.wt);
            d.done.remove(&v.wt);
        }
    }
}

/// One discovery: `full` reads the slow sources and the worktrees again (else the last ones are
/// kept), and sets the watchers and the removals. It stops when handoff was turned off since
/// generation `gen` (the worker's look) began: nothing is published or watched after that.
fn discover(core: &Arc<Core>, p: &Pub, d: &mut Disc, quick: Vec<Source>, full: bool, gen: u64) {
    if !still_on(core, p, gen) {
        return;
    }
    let Ok(machine) = core.machine_id() else {
        return;
    };
    let Some(key) = crate::syncstore::loaded_key(core) else {
        return;
    };
    let now = now_ms();
    d.quick = paths_of(&quick);
    if full {
        d.slow = slow_sources(core, now);
    }
    let mut sources = quick;
    for s in &d.slow {
        add_source(&mut sources, &s.path, s.prio, s.at, s.window);
    }
    let mut cands = cands_from(&sources, |s| resolve_cand(d, &machine, s));
    if full {
        d.worktrees = worktree_cands(d, &machine, &cands, &sources, now);
    }
    cands.extend(d.worktrees.iter().cloned());
    let cx = PlanCx {
        home: crate::ptyhost::home_dir(),
        data: vec![core.data_dir.clone(), core.config_dir.clone()],
    };
    let plan = plan_picks(cands, &cx);
    let mut picks = Vec::new();
    for c in &plan.picks {
        if core.is_stopping() || !still_on(core, p, gen) {
            return;
        }
        if let Some(ws) = set_up(core, d, &key, &machine, c) {
            let live = matches!(c.prio, Prio::Terminal | Prio::Window);
            picks.push(PickInfo {
                wt: c.wt.clone(),
                ws,
                name: top_name(&c.top),
                active: live || now.saturating_sub(c.at) <= ACTIVE_MS,
            });
        }
    }
    if !still_on(core, p, gen) {
        return;
    }
    if full {
        watch(core, p, &plan.picks, &picks, gen);
        drop_left(core, d, &picks, now);
    }
    let changed = {
        let mut st = lock(&p.st);
        if st.gen != gen {
            return;
        }
        let changed = st.picks != picks || st.over != plan.over;
        st.picks = picks;
        st.over = plan.over;
        changed
    };
    if changed {
        core.emit_all("sync.handoff.changed", json!({}));
    }
}

// ---- the worker ------------------------------------------------------------------------------

/// What the worker remembers between looks.
#[derive(Default)]
struct Worker {
    /// The wall clock at the last look (ms; 0 before the first).
    wall: u64,
    last_run: Option<Instant>,
    discovered: Option<Instant>,
    compared: Option<Instant>,
    claude_at: Option<Instant>,
    away_scan: Option<Instant>,
    /// The last [`sweep_off`] while handoff is off.
    swept: Option<Instant>,
    /// When the away journal opened (ms): the links' Gets are noted for 30 minutes.
    away_from: u64,
    keyed: bool,
    disc: Disc,
}

/// Starts the thread `tp-pub` once.
pub(crate) fn start(core: &Arc<Core>) {
    let p = pub_of(core);
    {
        let mut st = lock(&p.st);
        if st.started {
            return;
        }
        st.started = true;
    }
    let weak = Arc::downgrade(core);
    let me = Arc::clone(&p);
    let spawned = std::thread::Builder::new()
        .name("tp-pub".to_string())
        .spawn(move || run(&weak, &me));
    if let Err(e) = spawned {
        lock(&p.st).started = false;
        let line = format!("handoff: could not start: {e}");
        core.log(&line);
    }
}

fn run(weak: &Weak<Core>, p: &Pub) {
    let mut w = Worker::default();
    loop {
        wait_slice(p);
        let Some(core) = weak.upgrade() else {
            return;
        };
        if core.is_stopping() {
            return;
        }
        look(&core, p, &mut w);
    }
}

/// Sleeps up to [`SLICE`], or until woken.
fn wait_slice(p: &Pub) {
    let mut st = lock(&p.st);
    if !st.wake {
        let waited = p.wake.wait_timeout(st, SLICE);
        st = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
    st.wake = false;
}

fn due(last: Option<Instant>, every: Duration) -> bool {
    last.is_none_or(|t| t.elapsed() >= every)
}

/// One look of the worker (see the module comment).
fn look(core: &Arc<Core>, p: &Pub, w: &mut Worker) {
    let now = now_ms();
    let (configured, last_run, reset, gen) = {
        let mut st = lock(&p.st);
        load(core, &mut st);
        let last_run = st.file.as_ref().map_or(0, |s| s.last_run);
        let reset = std::mem::take(&mut st.reset);
        (st.file.is_some(), last_run, reset, st.gen)
    };
    if reset {
        w.disc = Disc::default();
    }
    let gap_from = if w.wall == 0 { last_run } else { w.wall };
    w.wall = now;
    if !configured {
        return;
    }
    if gap_from > 0 && now.saturating_sub(gap_from) >= GAP_MS {
        w.away_from = now;
        let _ = edit(core, p, false, |s| {
            open_away(&mut s.away, gap_from, now);
            Ok(())
        });
        core.emit_all("sync.handoff.changed", json!({}));
        // Back from a sleep: the other computer's new worktrees are copied now, not within
        // 10 minutes of awake time (R4S1).
        crate::syncmirror::pass_soon(core);
    }
    if due(w.last_run, LAST_RUN_EVERY) {
        w.last_run = Some(Instant::now());
        let _ = edit(core, p, false, |s| {
            s.last_run = now;
            prune_away(&mut s.away, now);
            Ok(())
        });
    }
    let f = flags(core);
    refresh(core, p, w, f, now);
    if !f.on {
        // Right after it went off, then every minute (also after a restart): nothing a
        // discovery added back keeps uploading or watching while handoff is off.
        if reset || due(w.swept, COMPARE_EVERY) {
            w.swept = Some(Instant::now());
            sweep_off(core, p);
        }
        return;
    }
    let scanning = w.away_from > 0 && now < w.away_from.saturating_add(AWAY_SCAN_MS);
    if scanning && due(w.away_scan, COMPARE_EVERY) {
        w.away_scan = Some(Instant::now());
        away_scan(core, p, now);
    }
    let keyed = crate::syncstore::loaded_key(core).is_some();
    let fresh_key = keyed && !w.keyed;
    w.keyed = keyed;
    if !keyed {
        return;
    }
    let asked = std::mem::take(&mut lock(&p.st).discover);
    if fresh_key || asked || due(w.discovered, DISCOVER_EVERY) {
        w.discovered = Some(Instant::now());
        w.compared = Some(Instant::now());
        let quick = quick_sources(core, now);
        discover(core, p, &mut w.disc, quick, true, gen);
    } else if due(w.compared, COMPARE_EVERY) {
        w.compared = Some(Instant::now());
        let quick = quick_sources(core, now);
        if paths_of(&quick) != w.disc.quick {
            discover(core, p, &mut w.disc, quick, false, gen);
        }
    }
}

/// The caches `sync.handoff.get` reads: the usage, the relay's machines, the conversations'
/// pinned bytes.
fn refresh(core: &Arc<Core>, p: &Pub, w: &mut Worker, f: HandoffFlags, now: u64) {
    if crate::syncnet::net_state(core).state != "ok" {
        return;
    }
    let (asked, usage_at, listing_at) = {
        let st = lock(&p.st);
        (st.asked, st.usage_at, st.listing_at)
    };
    let shown = now.saturating_sub(asked) < ASKED_MS;
    let usage_age = now.saturating_sub(usage_at);
    let usage_due = usage_age >= USAGE_MS || (usage_age >= MINUTE_MS && server_full(core));
    if (f.on || shown) && usage_due {
        lock(&p.st).usage_at = now;
        if let Ok(v) = crate::syncnet::usage(core) {
            lock(&p.st).usage = Some(v);
        }
    }
    let listing_age = now.saturating_sub(listing_at);
    if (shown && listing_age >= MACHINES_MS) || (f.on && listing_age >= USAGE_MS) {
        refresh_listing(core, p, now);
    }
    if f.claude && due(w.claude_at, COMPARE_EVERY) {
        w.claude_at = Some(Instant::now());
        let status = crate::syncclaude::status(core);
        let bytes = status.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        lock(&p.st).claude_bytes = bytes;
    }
}

fn server_full(core: &Core) -> bool {
    let server = crate::syncstore::server_value(core);
    str_of(&server, "state") == "full"
}

/// `GET /vault` again: the machines (online, last seen) and `short` (relay 1.5).
fn refresh_listing(core: &Core, p: &Pub, now: u64) {
    lock(&p.st).listing_at = now;
    match crate::syncnet::vault_list(core) {
        Ok(v) => {
            let mut st = lock(&p.st);
            st.listing = Some(v);
            st.vault_old = false;
        }
        Err(e) if e.code == "E_RELAY_OLD" => lock(&p.st).vault_old = true,
        Err(_) => {}
    }
}

/// The journal's items of the first 30 minutes back (C12): each link's last Get since the
/// journal opened, and the links that stopped.
fn away_scan(core: &Arc<Core>, p: &Pub, now: u64) {
    let since = settings(core, p).map_or(0, |s| s.away.since);
    if since == 0 {
        return;
    }
    let Ok(machine) = core.machine_id() else {
        return;
    };
    let links = crate::syncauto::links_snapshot(core);
    for rec in &links {
        if rec.peer_machine.is_empty() || rec.last_get.is_none_or(|t| t <= since) {
            continue;
        }
        let RepoProbe::Repo(loc) = crate::git::repo_loc(Path::new(&rec.top)) else {
            continue;
        };
        let wt = crate::synckey::worktree_id(&machine, &loc.git_dir);
        let Some(got) = crate::applylog::last_get(&loc.common, &wt) else {
            continue;
        };
        let files = got.get("files").and_then(Value::as_u64).unwrap_or(0);
        if files == 0 || at_of(&got) <= since {
            continue;
        }
        let item = AwayItem::Got {
            machine: rec.peer_machine.clone(),
            name: rec.peer_name.clone(),
            project: name_of(&rec.top),
            ws: rec.ws.clone(),
            files: u32::try_from(files).unwrap_or(u32::MAX),
            commits: 0,
            branch: rec.branch.clone(),
            from_branch: None,
            batch: str_of(&got, "batch").to_string(),
        };
        away_note(core, item);
    }
    let views = crate::syncauto::link_views(core);
    for f in link_facts(&links_now(core), &views, &[]) {
        for prob in link_problems(&f, now) {
            if prob.kind != "paused" && prob.kind != "conflict" {
                continue;
            }
            let item = AwayItem::Paused {
                machine: f.machine.clone(),
                name: f.peer.clone(),
                project: f.project.name.clone(),
                ws: f.project.ws.clone(),
                kind: prob.kind.to_string(),
                text: prob.text,
            };
            away_note(core, item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;

    const PEER: &str = "01PEERMACHINE0000000000000";
    const SID: &str = "0b5f0c6e-1111-4222-8333-944455556666";

    fn remote() -> Caller {
        Caller {
            link: 2,
            client: "c9".to_string(),
            via: "relay".to_string(),
            device: "MACBOOK".to_string(),
            device_id: "d_0123456789ABCDEFGHJKMNPQRS".to_string(),
            local: false,
        }
    }

    fn cand(repo: &str, wt: &str, top: &Path, main: bool, prio: Prio, at: u64) -> Cand {
        Cand {
            repo_key: repo.to_string(),
            wt: wt.to_string(),
            top: top.to_path_buf(),
            main,
            prio,
            at,
            window: false,
        }
    }

    /// The main checkout of a repository of its own (`key`: its repository and worktree).
    fn main_at(key: &str, top: &Path, prio: Prio, at: u64) -> Cand {
        cand(key, key, top, true, prio, at)
    }

    fn cx_of(base: &Path) -> PlanCx {
        let home = base.join("home");
        PlanCx {
            data: vec![home.join("data")],
            home,
        }
    }

    fn facts(ttl_days: u64, short: bool) -> Option<UsageFacts> {
        Some(UsageFacts {
            quota: 1800 * MIB,
            ttl_days,
            short,
        })
    }

    /// The error code of `sync.handoff.set`, "" when it succeeds.
    fn code(core: &Arc<Core>, p: Value, caller: &Caller) -> &'static str {
        set(core, &p, caller).err().map_or("", |e| e.code)
    }

    #[test]
    fn set_checks_and_stores_the_decision() {
        let (core, base) = test_core("pub-set");
        let me = Caller::test(1, "c1");
        assert!(!flags(&core).configured, "no handoff.json yet");
        assert_eq!(code(&core, json!({"on": true}), &me), "E_SYNC_NOKEY");
        assert!(!flags(&core).configured, "a refused call writes nothing");
        assert_eq!(code(&core, json!({"terminals": true}), &me), "E_CONSENT");
        assert_eq!(code(&core, json!({"claude": true}), &me), "E_CONSENT");
        assert_eq!(code(&core, json!({"kibps": 15}), &me), "E_BADPARAM");
        assert_eq!(code(&core, json!({"dlKibps": 10241}), &me), "E_BADPARAM");
        assert_eq!(code(&core, json!({"kibps": "fast"}), &me), "E_BADPARAM");
        assert_eq!(code(&core, json!({"copyAll": 1}), &me), "E_BADPARAM");
        // The setup's first call stores the decision, without the key.
        let p = json!({"on": false, "terminals": true, "claude": true, "consent": true});
        let v = set(&core, &p, &me).unwrap();
        assert_eq!(v["configured"], true);
        assert_eq!(v["on"], false);
        assert_eq!(v["terminals"], true);
        assert!(v["consentAt"].as_u64().is_some());
        let f = flags(&core);
        assert!(f.configured && !f.on);
        assert!(!f.terminals && !f.claude, "off: no copies yet");
        // A paired computer may only turn it on or off.
        let them = remote();
        let cases = [
            json!({"terminals": false}),
            json!({"claude": false}),
            json!({"consent": true}),
            json!({"kibps": 100}),
            json!({"claudeLaunch": {}}),
            json!({"on": true, "copyAll": true}),
        ];
        for p in cases {
            assert_eq!(code(&core, p, &them), "E_LOCAL_ONLY");
        }
        assert_eq!(code(&core, json!({"on": true}), &them), "E_SYNC_NOKEY");
        crate::syncstore::test_set_key(&core);
        let v = set(&core, &json!({"on": true}), &them).unwrap();
        assert_eq!(v["on"], true);
        let f = flags(&core);
        assert!(f.on && f.terminals && f.claude);
        // Off, from anyone: terminals and Claude go off too; the consent stays.
        set(&core, &json!({"on": false}), &them).unwrap();
        let v = set(&core, &json!({}), &me).unwrap();
        assert_eq!(v["terminals"], false);
        assert_eq!(v["claude"], false);
        assert!(v["consentAt"].as_u64().is_some());
        let v = set(&core, &json!({"kibps": 16, "dlKibps": 10240}), &me).unwrap();
        assert_eq!(v["speed"]["kibps"], 16);
        assert_eq!(v["speed"]["dlKibps"], 10240);
        assert_eq!(speed(&core), (16, 10240));
        // Taking the consent back turns terminals and Claude off.
        set(&core, &json!({"on": true, "terminals": true}), &me).unwrap();
        let v = set(&core, &json!({"consent": false}), &me).unwrap();
        assert_eq!(v["terminals"], false);
        assert_eq!(v["consentAt"], Value::Null);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_paired_computer_needs_the_stored_consent() {
        let (core, base) = test_core("pub-set-remote");
        crate::syncstore::test_set_key(&core);
        assert_eq!(code(&core, json!({"on": true}), &remote()), "E_CONSENT");
        // Here, on without the consent is "Files only".
        let me = Caller::test(1, "c1");
        let v = set(&core, &json!({"on": true}), &me).unwrap();
        assert_eq!(v["on"], true);
        let f = flags(&core);
        assert!(f.on && !f.terminals && !f.claude);
        let v = set(&core, &json!({"on": false}), &remote()).unwrap();
        assert_eq!(v["on"], false);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_setup_run_again_keeps_handoff_on() {
        let (core, base) = test_core("pub-set-again");
        crate::syncstore::test_set_key(&core);
        let me = Caller::test(1, "c1");
        let decision = json!({"on": false, "terminals": true, "claude": true, "consent": true});
        set(&core, &decision, &me).unwrap();
        set(&core, &json!({"on": true}), &me).unwrap();
        let p = pub_of(&core);
        let gen = lock(&p.st).gen;
        // The setup or a pairing run again while on: its decision keeps handoff, terminals and
        // Claude on, and nothing was turned off in between (the links and the shelf stay).
        let v = set(&core, &decision, &me).unwrap();
        assert_eq!(v["on"], true);
        let f = flags(&core);
        assert!(f.on && f.terminals && f.claude);
        assert!(still_on(&core, &p, gen), "not turned off in between");
        assert!(!lock(&p.st).reset);
        // Files only, chosen again: the choice is stored, handoff stays on.
        let files = json!({"on": false, "terminals": false, "claude": false, "consent": true});
        set(&core, &files, &me).unwrap();
        let f = flags(&core);
        assert!(f.on && !f.terminals && !f.claude);
        assert!(still_on(&core, &p, gen));
        // Turning it off (Welcome, or the other computer) still turns everything off.
        set(&core, &json!({"terminals": true, "claude": true}), &me).unwrap();
        set(&core, &json!({"on": false}), &me).unwrap();
        let f = flags(&core);
        assert!(!f.on && !f.terminals && !f.claude);
        assert!(!still_on(&core, &p, gen));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_discovery_stops_when_handoff_goes_off() {
        let Some(dir) = crate::syncgit::test_repo("pub-gen-repo", &["a.txt"]) else {
            return;
        };
        let (core, base) = test_core("pub-gen");
        crate::syncstore::test_set_key(&core);
        let me = Caller::test(1, "c1");
        set(&core, &json!({"on": true}), &me).unwrap();
        let p = pub_of(&core);
        let old = lock(&p.st).gen;
        // Turned off and on again while a discovery ran: that discovery publishes nothing more.
        set(&core, &json!({"on": false}), &me).unwrap();
        set(&core, &json!({"on": true}), &me).unwrap();
        let cur = lock(&p.st).gen;
        assert!(!still_on(&core, &p, old));
        assert!(still_on(&core, &p, cur));
        let quick = || {
            let mut list = Vec::new();
            add_source(&mut list, &dir, Prio::Terminal, now_ms(), true);
            list
        };
        let published = || {
            let views = crate::syncauto::link_views(&core);
            let publish = views.into_iter().filter(|v| v.kind == "publish");
            publish.collect::<Vec<_>>()
        };
        let mut d = Disc::default();
        discover(&core, &p, &mut d, quick(), false, old);
        assert!(published().is_empty());
        assert!(lock(&p.st).picks.is_empty());
        discover(&core, &p, &mut d, quick(), false, cur);
        let links = published();
        assert_eq!(links.len(), 1, "the discovery of now publishes it");
        let ws = lock(&p.st).picks[0].ws.clone();
        // A discovery that was publishing when handoff went off put its link and a watcher back
        // after turned_off: the next look while off removes both.
        set(&core, &json!({"on": false}), &me).unwrap();
        assert!(published().is_empty());
        let ck = crate::syncwt::checkout(&core, &links[0].wt).unwrap();
        crate::syncauto::ensure_publish(&core, &ck).unwrap();
        assert!(lock(&p.st).watched.insert(ws.clone()));
        assert_eq!(published().len(), 1);
        look(&core, &p, &mut Worker::default());
        assert!(published().is_empty(), "no upload while handoff is off");
        assert!(!keep_watching(&core, &ws));
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_worktree_is_not_published() {
        // `git worktree add` locks a mirror's new copy until its files are there: a discovery
        // then must not publish it as a worktree made here (C6.1, as syncwt::discover).
        let Some(dir) = crate::syncgit::test_repo("pub-wt-locked", &["a.txt"]) else {
            return;
        };
        let wt_dir = dir.with_file_name(format!("tp-svc-pub-wtl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&wt_dir);
        let wt_s = display(&wt_dir);
        let add = ["worktree", "add", "-q", "-b", "w", wt_s.as_str()];
        crate::syncgit::tgit(&dir, &add);
        crate::syncgit::tgit(&dir, &["worktree", "lock", wt_s.as_str()]);
        let machine = "01TESTMACHINE0000000000000";
        let now = now_ms();
        let mut sources = Vec::new();
        add_source(&mut sources, &wt_dir, Prio::Terminal, now, true);
        let mut d = Disc::default();
        let loc = resolve(&mut d, &dir).unwrap();
        let main = [cand_of(machine, &loc, Prio::Terminal, now, true)];
        let found = worktree_cands(&mut d, machine, &main, &sources, now);
        assert!(found.is_empty(), "a locked worktree was published");
        crate::syncgit::tgit(&dir, &["worktree", "unlock", wt_s.as_str()]);
        let found = worktree_cands(&mut d, machine, &main, &sources, now);
        assert_eq!(found.len(), 1);
        assert!(same_path(&found[0].top, &wt_dir), "{:?}", found[0].top);
        assert!(!found[0].main);
        let _ = std::fs::remove_dir_all(&wt_dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flags_read_the_file() {
        let (core, base) = test_core("pub-flags");
        let dir = crate::syncstore::sync_dir(&core);
        std::fs::create_dir_all(&dir).unwrap();
        let body = json!({"v": 1, "on": true, "terminals": true, "claude": true, "kibps": 9});
        std::fs::write(dir.join(FILE), body.to_string()).unwrap();
        let f = flags(&core);
        assert!(f.configured && f.on);
        assert!(!f.terminals && !f.claude, "no consent stored");
        assert_eq!(speed(&core), (KIBPS, DL_KIBPS), "out of range: the default");
        assert_eq!(pending(&core), 0);
        assert!(budget_ok(&core, "claude", u64::MAX), "usage unknown");
        let (bad, bad_base) = test_core("pub-flags-bad");
        let dir = crate::syncstore::sync_dir(&bad);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(FILE), "{broken").unwrap();
        let f = flags(&bad);
        assert!(f.configured && !f.on, "set aside: the defaults");
        std::fs::remove_dir_all(&base).unwrap();
        std::fs::remove_dir_all(&bad_base).unwrap();
    }

    #[test]
    fn launch_commands() {
        assert!(valid_cfg_name(".claude"));
        assert!(valid_cfg_name(".claude-glm"));
        assert!(valid_cfg_name(&format!(".claude{}", "a".repeat(32))));
        assert!(!valid_cfg_name(&format!(".claude{}", "a".repeat(33))));
        assert!(!valid_cfg_name("claude"));
        assert!(!valid_cfg_name(".claude/x"));
        assert!(valid_cmd(&"c".repeat(64)));
        assert!(!valid_cmd(&"c".repeat(65)));
        assert!(!valid_cmd(""));
        assert!(!valid_cmd("claude --resume"));
        let named = cfg_name_of("/home/me/.claude-a/");
        assert_eq!(named.as_deref(), Some(".claude-a"));
        let named = cfg_name_of(r"C:\Users\me\.claude");
        assert_eq!(named.as_deref(), Some(".claude"));
        assert_eq!(cfg_name_of("/home/me/other"), None);
        let (core, base) = test_core("pub-launch");
        let me = Caller::test(1, "c1");
        assert_eq!(launch_cmd(&core, ".claude-glm"), None);
        let p = json!({"claudeLaunch": {".claude-glm": "claudeglm", ".claude-a": "claudea"}});
        set(&core, &p, &me).unwrap();
        let cmd = launch_cmd(&core, ".claude-glm");
        assert_eq!(cmd.as_deref(), Some("claudeglm"));
        assert_eq!(launch_cmd(&core, "claude-glm"), None);
        let bad = [
            json!({"claudeLaunch": {"x": "a"}}),
            json!({"claudeLaunch": {".claude-x": "a b"}}),
            json!({"claudeLaunch": {".claude-x": 3}}),
            json!({"claudeLaunch": "x"}),
        ];
        for p in bad {
            assert_eq!(code(&core, p, &me), "E_BADPARAM");
        }
        let p = json!({"claudeLaunch": {".claude-glm": null, ".claude-a": ""}});
        let v = set(&core, &p, &me).unwrap();
        assert_eq!(v["claudeLaunch"], json!({}));
        assert_eq!(launch_cmd(&core, ".claude-glm"), None);
        let terms = json!([{"claude": {"configDir": "/home/me/.claude-b"}}]);
        let claude = json!({"cfgNames": [".claude-c", "bad"]});
        let launch = BTreeMap::from([(".claude-b".to_string(), "cb".to_string())]);
        let dirs = claude_dirs(&terms, &claude, &launch);
        let want = json!([{"cfgName": ".claude-b", "cmd": "cb"}, {"cfgName": ".claude-c"}]);
        assert_eq!(Value::from(dirs), want);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn discovery_dedupes_and_ranks() {
        let base = std::env::temp_dir().join("tp-pub-rank");
        let a = base.join("a");
        let (b, c, d) = (base.join("b"), base.join("c"), base.join("d"));
        let mut sources = Vec::new();
        // Recent, a room, a terminal inside a, Claude's last folder twice and a mirror copy.
        add_source(&mut sources, &a, Prio::Recent, 5, true);
        add_source(&mut sources, &b, Prio::Window, 9, true);
        add_source(&mut sources, &a.join("src"), Prio::Terminal, 7, false);
        add_source(&mut sources, &c, Prio::Claude, 3, false);
        add_source(&mut sources, &c, Prio::Claude, 4, false);
        add_source(&mut sources, &d, Prio::Mirror, 1, false);
        let relative = Path::new("relative");
        add_source(&mut sources, relative, Prio::Terminal, 1, false);
        assert_eq!(sources.len(), 5);
        assert_eq!(sources[3].at, 4, "c: the newest time");
        let lookup = |s: &Source| {
            let top = if s.path.starts_with(&a) {
                a.clone()
            } else {
                s.path.clone()
            };
            let key = top_name(&top);
            let mut found = main_at(&key, &top, s.prio, s.at);
            found.window = s.window;
            Some(found)
        };
        let cands = cands_from(&sources, lookup);
        assert_eq!(cands.len(), 5);
        let plan = plan_picks(cands, &cx_of(&base));
        let names: Vec<&str> = plan.picks.iter().map(|c| c.wt.as_str()).collect();
        assert_eq!(names, ["a", "b", "d", "c"], "by source");
        assert_eq!(plan.picks[0].prio, Prio::Terminal);
        assert_eq!(plan.picks[0].at, 7);
        assert!(plan.picks[0].window, "a was opened as a window");
        assert_eq!(plan.over, 0);
    }

    #[test]
    fn caps_per_repository_and_in_all() {
        let base = std::env::temp_dir().join("tp-pub-caps");
        let r0 = base.join("r0");
        let mut cands = vec![
            cand("r0", "main", &r0, true, Prio::Recent, 1),
            cand("r0", "main", &r0, true, Prio::Terminal, 2),
        ];
        for i in 0..10 {
            let top = base.join(format!("r0-wt{i}"));
            cands.push(cand(
                "r0",
                &format!("wt{i}"),
                &top,
                false,
                Prio::Worktree,
                i,
            ));
        }
        let plan = plan_picks(cands, &cx_of(&base));
        assert_eq!(plan.picks.len(), 1 + WT_PER_REPO);
        assert_eq!(plan.picks[0].wt, "main");
        assert_eq!(plan.picks[0].prio, Prio::Terminal);
        assert_eq!(plan.picks[1].wt, "wt9", "the newest worktree first");
        assert!(!plan.picks.iter().any(|c| c.wt == "wt0" || c.wt == "wt1"));
        assert_eq!(plan.over, 0, "the per-repository cap is not 'over'");
        let mut many = Vec::new();
        for i in 0..100 {
            let key = format!("p{i}");
            let top = base.join(&key);
            many.push(main_at(&key, &top, Prio::Recent, i));
        }
        let plan = plan_picks(many, &cx_of(&base));
        assert_eq!(plan.picks.len(), PUBLISH_MAX);
        assert_eq!(plan.over, 100 - PUBLISH_MAX);
        assert_eq!(plan.picks[0].repo_key, "p99");
        assert_eq!(plan.picks[PUBLISH_MAX - 1].repo_key, "p4");
    }

    #[test]
    fn private_tops_need_a_window() {
        let base = std::env::temp_dir().join("tp-pub-private");
        let cx = cx_of(&base);
        let root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
        let inner = cx.home.join("data").join("x");
        let proj = cx.home.join("proj");
        let mut cands = vec![
            main_at("home", &cx.home, Prio::Terminal, 1),
            main_at("inner", &inner, Prio::Terminal, 1),
            main_at("root", &root, Prio::Terminal, 1),
            main_at("parent", &base, Prio::Terminal, 1),
            main_at("proj", &proj, Prio::Terminal, 1),
        ];
        let plan = plan_picks(cands.clone(), &cx);
        let names: Vec<&str> = plan.picks.iter().map(|c| c.wt.as_str()).collect();
        assert_eq!(names, ["proj"]);
        for c in &mut cands {
            c.window = true;
        }
        assert_eq!(plan_picks(cands, &cx).picks.len(), 5, "opened as windows");
    }

    #[test]
    fn watchers_and_removal() {
        let base = std::env::temp_dir().join("tp-pub-watch");
        let picks = [
            main_at("a", &base.join("a"), Prio::Recent, 9),
            main_at("b", &base.join("b"), Prio::Terminal, 1),
            cand("c", "c", &base.join("c"), false, Prio::Worktree, 20),
            main_at("d", &base.join("d"), Prio::Mirror, 0),
        ];
        assert_eq!(watch_order(&picks), [1, 3, 2, 0]);
        let ck = CheckoutEntry::default();
        let now = LEFT_MS;
        assert!(should_drop(&ck, false, None, now), "left a week ago");
        assert!(!should_drop(&ck, true, None, now), "still a source");
        assert!(!should_drop(&ck, false, None, now - 1));
        let busy = CheckoutEntry {
            changes: 1,
            ..ck.clone()
        };
        assert!(!should_drop(&busy, false, None, now));
        assert!(should_drop(&busy, true, Some(GONE_MS), now), "gone a day");
        assert!(!should_drop(&ck, false, Some(GONE_MS - 1), now));
    }

    #[test]
    fn seed_gate_lets_one_through() {
        let (core, base) = test_core("pub-seed");
        let first = seed_gate(&core);
        assert!(first.is_some());
        assert!(seed_gate(&core).is_none());
        drop(first);
        let again = seed_gate(&core);
        assert!(again.is_some());
        assert!(seed_gate(&core).is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    fn map_link(ws: &str, peer_top: &str, top: &Path, worktree: bool) -> MapLink {
        MapLink {
            ws: ws.to_string(),
            wt: format!("wt-{ws}"),
            peer_top: peer_top.to_string(),
            top: top.to_path_buf(),
            worktree,
            caught_up: ws == "w1",
        }
    }

    #[test]
    fn map_finds_the_deepest_link() {
        let base = std::env::temp_dir().join(format!("tp-pub-map-{}", std::process::id()));
        let proj = base.join("proj");
        let wt = base.join("wt");
        std::fs::create_dir_all(proj.join("src").join("deep")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        let gone = base.join("gone");
        let links = [
            map_link("w1", r"C:\Users\Me\proj", &proj, false),
            map_link("w2", r"C:\Users\Me\proj\.claude\worktrees\x", &wt, true),
            map_link("w3", "/Users/me/site", &gone, false),
            map_link("w4", "/Users/me/app", &proj, false),
        ];
        let is_dir = |p: &Path| p.is_dir();
        let m = map_in(&links, "c:/users/me/PROJ/src/deep/more", &is_dir).unwrap();
        assert_eq!((m.ws.as_str(), m.how), ("w1", "repo"));
        let deep = proj.join("src").join("deep");
        assert_eq!(m.path, deep, "the deepest folder here");
        assert!(m.caught_up);
        let m = map_in(&links, r"C:\Users\Me\proj", &is_dir).unwrap();
        assert_eq!((m.how, &m.path), ("exact", &proj));
        let deeper = r"C:\Users\Me\proj\.claude\worktrees\x\a";
        let m = map_in(&links, deeper, &is_dir).unwrap();
        assert_eq!((m.ws.as_str(), m.how), ("w2", "worktree"));
        assert_eq!(m.path, wt);
        assert!(!m.caught_up);
        let m = map_in(&links, r"\\?\C:\Users\Me\proj\src", &is_dir).unwrap();
        assert_eq!(m.path, proj.join("src"));
        let m = map_in(&links, r"C:\Users\Me\proj\..\secret", &is_dir).unwrap();
        assert_eq!((m.how, &m.path), ("repo", &proj));
        let none = |p: &str| map_in(&links, p, &is_dir).is_none();
        assert!(none("/Users/me/site/x"), "gone here");
        assert!(none("/Users/me/APP"), "a Mac compares case");
        assert!(none(r"C:\Users\Me\project"));
        let m = map_in(&links, "/Users/me/app/src", &is_dir).unwrap();
        assert_eq!(m.ws, "w4");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn budgets_by_relay_version() {
        let old = facts(14, false);
        let new = facts(14, true);
        assert_eq!(allowance(old, CLAUDE_PCT, 0), Some(42 * MIB));
        assert_eq!(allowance(old, FULLVT_PCT, 0), Some(6 * MIB));
        assert_eq!(allowance(new, CLAUDE_PCT, 384 * MIB), Some(123 * MIB));
        assert_eq!(allowance(new, FULLVT_PCT, 0), Some(45 * MIB));
        assert_eq!(allowance(None, CLAUDE_PCT, 0), None);
        let usage = json!({"quota": 1800 * MIB, "ttlDays": 14, "used": 1});
        let short = short_of(&json!({"refs": [], "short": 1}));
        assert_eq!(UsageFacts::of(Some(&usage), short), new);
        let plain = short_of(&json!({"refs": []}));
        assert_eq!(UsageFacts::of(Some(&usage), plain), old);
        assert_eq!(UsageFacts::of(Some(&json!({})), short), None);
        let mut b = Budget::default();
        let day = Some(42 * MIB);
        assert!(charge(&mut b, "claude", 40 * MIB, day, 10));
        assert!(!charge(&mut b, "claude", 3 * MIB, day, 10));
        assert!(b.over.contains("claude"));
        assert_eq!(b.claude, 40 * MIB, "refused bytes are not counted");
        assert!(charge(&mut b, "fullvt", MIB, Some(6 * MIB), 10));
        assert!(charge(&mut b, "claude", 3 * MIB, day, 11), "a new day");
        assert!(b.over.is_empty());
        assert!(charge(&mut b, "claude", 50 * MIB, None, 11));
        assert!(charge(&mut b, "files", 5, None, 11));
        assert!(charge(&mut b, "files", 5, None, 11));
        assert_eq!(b.files, [(11, 10)]);
        assert!(charge(&mut b, "files", 7, None, 20));
        assert_eq!(b.files, [(20, 7)], "7 days kept");
        let heavy = [(1, 400 * MIB), (2, 400 * MIB)];
        assert!(files_over(&heavy, old));
        assert!(!files_over(&[(1, 10 * MIB)], old));
        assert!(!files_over(&heavy, None));
    }

    fn link_fact(name: &str, state: &str, detail: &str, conflicts: usize) -> LinkFact {
        LinkFact {
            project: project_of(&format!("ws-{name}"), &format!("/home/me/{name}")),
            machine: PEER.to_string(),
            peer: "WINDOWS-PC".to_string(),
            state: state.to_string(),
            detail: detail.to_string(),
            conflicts,
            secret: Vec::new(),
        }
    }

    #[test]
    fn problems_from_facts() {
        let mut secret = link_fact("lib", "idle", "", 0);
        secret.secret = vec!["id_utils.py".to_string()];
        let got = json!({
            "kind": "got", "at": 7, "machine": PEER, "name": "MACBOOK", "project": "app",
            "ws": "ws-app", "branch": "main", "fromBranch": "main-from-macbook",
        });
        let token = json!({
            "kind": "token", "text": "web: not copied, it needs a GitHub sign-in.",
            "machineId": PEER, "entry": "C:\\src\\web", "action": "signin", "at": 3,
        });
        let f = Facts {
            links: vec![
                link_fact("app", "branch", "main", 0),
                link_fact("api", "conflict", "", 2),
                link_fact("cli", "error", "the folder is gone", 0),
                secret,
            ],
            mirror: vec![token.clone()],
            relay: "full".to_string(),
            on: true,
            used: 1800 * MIB,
            quota: 1800 * MIB,
            over: vec!["claude".to_string(), "fullvt".to_string()],
            from_branch: vec![got],
            shelf: json!({"state": "on", "error": "the relay refused a copy"}),
            claude: json!({"problems": ["fix: too large to keep (120 MB)."]}),
            now: 9,
            ..Facts::default()
        };
        let rows = build_problems(&f);
        let kinds: Vec<&str> = rows.iter().map(|p| str_of(p, "kind")).collect();
        let want = [
            "paused",
            "conflict",
            "error",
            "secret",
            "token",
            "frombranch",
            "full",
            "budget",
            "budget",
            "shelf",
            "claude",
        ];
        assert_eq!(kinds, want);
        let text = |i: usize| str_of(&rows[i], "text").to_string();
        let paused = "app: paused. WINDOWS-PC is on main and this copy has its own changes.";
        assert_eq!(text(0), paused);
        assert_eq!(rows[0]["action"], "follow");
        assert_eq!(rows[0]["project"]["ws"], "ws-app");
        assert_eq!(rows[0]["project"]["name"], "app");
        assert_eq!(rows[0]["machineId"], PEER, "the link's other computer");
        assert_eq!(text(1), "api: 2 files changed on both computers.");
        assert_eq!(text(2), "cli: the folder is gone");
        let key_file = "lib: id_utils.py was not copied (its name looks like a key file).";
        assert_eq!(text(3), key_file);
        assert_eq!(rows[4], token, "the mirror's row as it made it");
        let t = text(5);
        assert!(t.starts_with("app: MACBOOK's commits are on branch main-from-macbook"));
        assert!(t.ends_with("this computer has commits on main that MACBOOK never got."));
        assert_eq!(rows[5]["at"], 7);
        assert_eq!(rows[5]["machineId"], PEER);
        assert!(text(6).starts_with("Your server is full (1,800 of 1,800 MB)."));
        assert!(rows[6].get("machineId").is_none(), "about no computer");
        let budget = format!("Your server is nearly full for conversations: {NOT_KEPT}");
        assert_eq!(text(7), budget);
        assert!(text(8).contains("for terminal history:"));
        assert_eq!(text(9), "the relay refused a copy");
        assert!(text(10).contains("too large to keep"));
        let many = LinkFact {
            secret: vec!["a.pem".to_string(), "b.key".to_string()],
            ..link_fact("x", "idle", "", 0)
        };
        let rows = link_problems(&many, 1);
        assert!(rows[0].text.contains("a.pem and 1 more were not copied"));
        let old = Facts {
            relay: "ok".to_string(),
            claude_on: true,
            short: Some(false),
            ..Facts::default()
        };
        let rows = build_problems(&old);
        assert_eq!(rows.len(), 1);
        assert!(str_of(&rows[0], "text").contains("relay 1.5"));
        let nokey = Facts {
            relay: "nokey".to_string(),
            on: true,
            ..Facts::default()
        };
        assert_eq!(build_problems(&nokey)[0]["kind"], "nokey");
        assert_eq!(mb(412 * MIB), "412");
        assert_eq!(mb(1_234_567 * MIB), "1,234,567");
    }

    fn got_item() -> AwayItem {
        AwayItem::Got {
            machine: PEER.to_string(),
            name: "MACBOOK".to_string(),
            project: "app".to_string(),
            ws: "ws-app".to_string(),
            files: 12,
            commits: 2,
            branch: Some("fix-login".to_string()),
            from_branch: None,
            batch: "b1".to_string(),
        }
    }

    fn conversation(live: bool) -> AwayItem {
        AwayItem::Conversation {
            sid: SID.to_string(),
            title: "fix login".to_string(),
            holder: PEER.to_string(),
            name: "MACBOOK".to_string(),
            live,
        }
    }

    #[test]
    fn away_journal_groups_and_expires() {
        let mut a = Away::default();
        open_away(&mut a, 1_000, 5_000);
        assert_eq!((a.since, a.until), (1_000, 5_000));
        note_item(&mut a, item_value(&got_item(), 6_000), 6_000);
        note_item(&mut a, item_value(&got_item(), 6_500), 6_500);
        note_item(&mut a, item_value(&conversation(true), 7_000), 7_000);
        let paused = AwayItem::Paused {
            machine: PEER.to_string(),
            name: "MACBOOK".to_string(),
            project: "api".to_string(),
            ws: "ws-api".to_string(),
            kind: "conflict".to_string(),
            text: "api: 1 file changed on both computers.".to_string(),
        };
        note_item(&mut a, item_value(&paused, 7_100), 7_100);
        assert_eq!(a.items.len(), 3, "the same batch is noted once");
        // A second away period keeps the start of the first.
        open_away(&mut a, 8_000, 9_000);
        assert_eq!((a.since, a.until), (1_000, 9_000));
        let rows = [(PEER.to_string(), json!({"kind": "error", "text": "x"}))];
        let v = away_value(&a, &rows);
        assert_eq!(v["since"], 1_000);
        let peer = &v["peers"][0];
        assert_eq!(peer["machineId"], PEER);
        assert_eq!(peer["name"], "MACBOOK");
        let project = &peer["projects"][0];
        assert_eq!(project["files"], 12);
        assert_eq!(project["commits"], 2);
        assert_eq!(project["branch"], "fix-login");
        assert_eq!(peer["conversations"][0]["sid"], SID);
        assert_eq!(peer["conversations"][0]["live"], true);
        let problems = peer["problems"].as_array().unwrap();
        assert_eq!(problems.len(), 2);
        assert_eq!(problems[0]["project"]["ws"], "ws-api");
        assert_eq!(problems[0]["at"], 7_100);
        // A week later the items go, and the journal closes.
        prune_away(&mut a, 9_000 + AWAY_KEEP_MS);
        assert!(a.items.is_empty());
        assert_eq!(a.since, 0);
        let v = away_value(&a, &[]);
        assert_eq!(v["since"], Value::Null);
        assert_eq!(v["peers"], json!([]));
    }

    #[test]
    fn away_is_kept_in_the_file_and_local() {
        let (core, base) = test_core("pub-away");
        let me = Caller::test(1, "c1");
        away_note(&core, conversation(false));
        let v = away(&core, &json!({}), &me).unwrap();
        assert_eq!(v["peers"], json!([]), "not configured: nothing kept");
        set(&core, &json!({"on": false}), &me).unwrap();
        away_note(&core, conversation(false));
        away_note(&core, conversation(false));
        let v = away(&core, &json!({}), &me).unwrap();
        let peer = &v["peers"][0];
        assert_eq!(peer["machineId"], PEER);
        assert_eq!(peer["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(peer["conversations"][0]["title"], "fix login");
        let e = away(&core, &json!({}), &remote()).unwrap_err();
        assert_eq!(e.code, "E_LOCAL_ONLY");
        let v = away(&core, &json!({"clear": true}), &me).unwrap();
        assert_eq!(v["peers"], json!([]));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn pending_counts_each_worktree_once() {
        let view = |wt: &str, seeded: bool, pending: bool| LinkView {
            wt: wt.to_string(),
            seeded,
            pending,
            ..LinkView::default()
        };
        let views = [
            view("a", false, false),
            view("b", true, true),
            view("b", false, true),
            view("c", true, false),
        ];
        let picks = ["a".to_string(), "c".to_string(), "d".to_string()];
        assert_eq!(count_pending(&views, &picks), 3, "a, b and d");
        assert_eq!(count_pending(&[], &[]), 0);
    }

    #[test]
    fn publish_counts_the_active_picks() {
        let pick = |wt: &str, active: bool| PickInfo {
            wt: wt.to_string(),
            ws: format!("ws-{wt}"),
            name: wt.to_string(),
            active,
        };
        let cache = Cache {
            picks: vec![pick("a", true), pick("b", false)],
            ..Cache::default()
        };
        let v = publish_json(&[], &cache, 0, false);
        assert_eq!(v["checkouts"], 2);
        assert_eq!(v["active"], 1);
        assert_eq!(publish_json(&[], &Cache::default(), 0, false)["active"], 0);
    }

    #[test]
    fn a_problem_rows_button_fixes_it() {
        let (core, base) = test_core("pub-fix");
        let me = Caller::test(1, "c1");
        let row = |action: &str, entry: &str| json!({"action": action, "machineId": PEER, "entry": entry});
        let code = |p: &Value, c: &Caller| fix(&core, p, c).unwrap_err().code;
        assert_eq!(code(&row("open", "C:\\src\\app"), &me), "E_BADPARAM");
        assert_eq!(
            code(&row("copy", "C:\\src\\app"), &remote()),
            "E_LOCAL_ONLY"
        );
        assert_eq!(code(&row("copy", ""), &me), "E_BADPARAM");
        assert_eq!(code(&row("copy", &"x".repeat(4097)), &me), "E_BADPARAM");
        let bad = json!({"action": "copy", "machineId": "x y", "entry": "C:\\src\\app"});
        assert_eq!(code(&bad, &me), "E_BADPARAM");
        // [Copy] on a row of a mirrored computer: its next pass copies the entry.
        let peer = json!({"machineId": PEER, "name": "WINDOWS-PC"});
        let parent = display(&base.join("copies"));
        let on = json!({"peer": peer, "on": true, "parent": parent});
        crate::syncmirror::set(&core, &on, &me).unwrap();
        let v = fix(&core, &row("copy", "C:\\src\\app"), &me).unwrap();
        assert_eq!(v, json!({"ok": true}));
        let wanted = crate::syncmirror::wanted_of(&core, PEER);
        assert_eq!(wanted, vec!["C:\\src\\app".to_string()]);
        fix(&core, &row("retry", "C:\\src\\app"), &me).unwrap();
        assert_eq!(
            crate::syncmirror::wanted_of(&core, PEER).len(),
            1,
            "noted once"
        );
        // [Remove here] of a copy that is not here.
        let gone = fix(&core, &row("remove", &"e".repeat(16)), &me).unwrap_err();
        assert_eq!(gone.code, "E_NOTFOUND");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sources_from_terminals_and_transcripts() {
        let dormant = json!({"cwd": "/e", "lastCwd": "/f"});
        let list = json!([
            {"cwd": "/a", "cwdNow": "/a/b", "exited": false},
            {"cwd": "/c", "exited": true},
            {"cwd": "/d", "exited": true, "dormant": true, "claude": dormant},
            {"cwd": ""}
        ]);
        let found = terminal_folders(&list);
        let want = ["/a/b", "/a", "/d", "/e", "/f"].map(PathBuf::from);
        assert_eq!(found, want);
        let tail = b"cut\n{\"cwd\":\"/a\"}\n{\"cwd\":\"/b\"}\n{\"n\":1}\n{bad\n";
        assert_eq!(last_cwd_in(tail).as_deref(), Some("/b"));
        assert_eq!(last_cwd_in(b"no json here"), None);
        let home = std::env::temp_dir().join(format!("tp-pub-tx-{}", std::process::id()));
        let project = home.join(".claude-a").join("projects").join("p1");
        let other = home.join("other").join("projects").join("p2");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let line = json!({"cwd": "/work/app", "type": "user"}).to_string();
        std::fs::write(project.join("s1.jsonl"), format!("{line}\n")).unwrap();
        std::fs::write(project.join("notes.txt"), format!("{line}\n")).unwrap();
        std::fs::write(other.join("s2.jsonl"), format!("{line}\n")).unwrap();
        let cwds = transcript_cwds(&home, now_ms());
        assert_eq!(cwds.len(), 1);
        assert_eq!(cwds[0].0, PathBuf::from("/work/app"));
        let later = now_ms() + 2 * DAY_MS;
        assert!(transcript_cwds(&home, later).is_empty(), "older than a day");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn get_map_prompt_and_flush_answer() {
        let (core, base) = test_core("pub-get");
        let me = Caller::test(1, "c1");
        let v = get(&core, &json!({}), &me).unwrap();
        assert_eq!(v["configured"], false);
        assert_eq!(v["relay"]["state"], "noserver");
        assert_eq!(v["speed"]["kibps"], KIBPS);
        assert_eq!(v["speed"]["busyMs"], 0);
        assert_eq!(v["server"], Value::Null);
        assert_eq!(v["publish"]["checkouts"], 0);
        assert_eq!(v["catchUp"]["total"], 0);
        assert_eq!(v["peers"], json!([]));
        assert!(peers_online(&core).is_empty());
        assert!(!keep_watching(&core, "0123456789abcdef"));
        let p = json!({"machineId": PEER, "path": "/x"});
        let m = map(&core, &p, &me).unwrap();
        assert_eq!(m["how"], "none");
        assert_eq!(m["ws"], Value::Null);
        let p = json!({"machineId": "bad id", "path": "/x"});
        assert_eq!(map(&core, &p, &me).unwrap_err().code, "E_BADPARAM");
        let p = json!({"machineId": PEER});
        assert_eq!(map(&core, &p, &me).unwrap_err().code, "E_BADPARAM");
        let e = flush_call(&core, &json!({}), &remote()).unwrap_err();
        assert_eq!(e.code, "E_LOCAL_ONLY");
        let p = json!({"machineId": PEER, "name": "MACBOOK"});
        assert_eq!(prompt(&core, &p, &remote()).unwrap()["ok"], true);
        let p = json!({"machineId": "x y"});
        let e = prompt(&core, &p, &remote()).unwrap_err();
        assert_eq!(e.code, "E_BADPARAM");
        let mirror = json!({"peers": [{"machineId": PEER, "name": "MAC", "on": true}]});
        let rows = peer_rows(&mirror, &[], &[], "");
        assert_eq!(rows.len(), 1);
        assert!(rows[0].mirror);
        assert!(peer_rows(&mirror, &[], &[], PEER).is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
