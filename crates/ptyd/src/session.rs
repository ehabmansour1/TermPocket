//! One terminal session: the output pipeline of §4.1 (ring, log segments, VT, sniffer,
//! coalescer), attach-shaped replies (I2/I5), input with its queue (§3.7), and the PTY interface
//! that `pty_win.rs` / `pty_unix.rs` implement.
//!
//! **One mutex per session** covers ring-append-plus-enqueue to every connection and
//! snapshot-plus-enqueue of an attach reply, which is what makes I2 hold. Lock order:
//! session → hub → connection. Nothing under a session lock touches the disk: finished log
//! segments, meta and snapshots go to the store writer thread.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use tp_ipc::proto::{self, AttachR, Meta1, Meta2};
use tp_ipc::util::{lock, now_ms};

use crate::adopt::Upstream;
use crate::registry::{Ctx, SessionMeta};
use crate::replygate::ReplyGate;
use crate::ring::{ceil_boundary, Ring, Utf8Stream};
use crate::server::Conn;
use crate::shell::Argv;
use crate::sniff::Sniffer;
use crate::store::{self, Job, SnapshotFile};
use crate::vt::{Vt, HISTORY_LINES};

/// Coalescer (D27): leading edge after this much quiet, then batches of this length…
const COALESCE: Duration = Duration::from_millis(16);
/// …or of this many bytes.
const COALESCE_BYTES: usize = 64 * 1024;
/// An open DEC 2026 block holds output at most this long.
const SYNC_HOLD: Duration = Duration::from_millis(100);
/// The VT's own synchronized-update timeout is 150 ms; tick a little after it.
const SYNC_TICK: Duration = Duration::from_millis(160);
/// `raw` mode and `delta` window.
pub(crate) const RAW_MAX: usize = 262_144;
/// Snapshot `vt` cap.
pub(crate) const SNAP_MAX_BYTES: usize = 1024 * 1024;
/// meta.json is rewritten whenever seq advanced this much since the last write.
const META_EVERY: u64 = 4 * 1024 * 1024;
/// A checkpoint writes a snapshot after this much output…
const SNAP_EVERY: u64 = 1024 * 1024;
/// …or after this long with some output.
const SNAP_IDLE: Duration = Duration::from_secs(600);
/// A log segment closes after this long idle.
const SEG_IDLE: Duration = Duration::from_secs(2);
/// Input queue cap and the Ctrl+C rule (§3.7).
const INPUT_CAP: usize = 4 * 1024 * 1024;
const CTRL_C_DROP: usize = 64 * 1024;
/// v2 `meta` events for sniffed changes are coalesced to one per this long.
const META_EVENT_GAP: Duration = Duration::from_millis(250);
/// A change of the program title alone is announced at most once per this long (the latest
/// value, on the trailing edge).
const TITLE_EVENT_GAP: Duration = Duration::from_secs(1);
/// pipe v1 on Windows: the `pid` event comes with the first output after `V1_PID_QUIET`, or
/// this long after the spawn (the Node host learns a ConPTY shell's pid only after its spawn
/// reply, which says `pid:null`).
const V1_PID_DELAY: Duration = Duration::from_millis(100);
/// Output this soon after a spawn (ConPTY's own set-up sequences) does not announce the pid
/// yet: as from the Node host, the `pid` event follows the reply to the client's next request.
const V1_PID_QUIET: Duration = Duration::from_millis(30);
/// The VT of a dormant session is dropped this long after its last viewer left.
const UNLOAD_AFTER: Duration = Duration::from_secs(60);
/// After an unclean end, seq jumps this far past what was persisted (D7).
const SEQ_JUMP: u64 = 8 * 1024 * 1024;
/// The reader gets this long to deliver its last bytes after the process exited.
const DRAIN_WAIT: Duration = Duration::from_secs(5);

// ------------------------------------------------------------------------------------------------
// PTY interface (pty_win.rs, pty_unix.rs, and a fake in tests)
// ------------------------------------------------------------------------------------------------

/// What to start in a new PTY.
#[derive(Clone, Debug)]
pub(crate) struct PtyReq {
    pub file: String,
    pub args: Argv,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

/// Control of a running PTY process.
pub(crate) trait PtyProc: Send + Sync {
    fn pid(&self) -> Option<u32>;
    fn resize(&self, cols: u16, rows: u16) -> Result<(), String>;
    /// Ends the process tree (Windows: the console's processes; macOS: SIGHUP, then SIGKILL).
    fn kill(&self, exe: &Path);
    /// Windows: the ConPTY of the session, `"bundled"` (conpty.dll, pty_win.rs) or `"inbox"`.
    fn conpty(&self) -> Option<&'static str> {
        None
    }
}

/// A started PTY: its control, output, input and exit.
pub(crate) struct PtyParts {
    pub proc: Box<dyn PtyProc>,
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    /// Blocks until the process exits: `(exit code, signal)`. It also lets the reader reach EOF
    /// (Windows: `ClosePseudoConsole` on its own thread; macOS: the reader drains and stops).
    pub wait: Box<dyn FnOnce() -> (Option<i32>, Option<i32>) + Send>,
}

pub(crate) type SpawnFn = fn(&PtyReq) -> Result<PtyParts, String>;

/// The process side of a session.
pub(crate) enum Backend {
    Pty(Arc<dyn PtyProc>),
    Proxy(Upstream),
    None,
}

impl Backend {
    fn proxied(&self) -> Option<String> {
        match self {
            Backend::Proxy(up) => Some(up.kind().to_string()),
            _ => None,
        }
    }
}

// ------------------------------------------------------------------------------------------------
// Input queue (§3.7)
// ------------------------------------------------------------------------------------------------

#[derive(Default)]
struct InQ {
    chunks: VecDeque<Vec<u8>>,
    bytes: usize,
    closed: bool,
}

/// Input of one session, written by its own thread so a program that does not read never
/// blocks a connection.
pub(crate) struct InputQ {
    q: Mutex<InQ>,
    cv: Condvar,
}

impl InputQ {
    pub(crate) fn start(sid: &str, mut w: Box<dyn Write + Send>) -> Result<Arc<InputQ>, String> {
        let q = Arc::new(InputQ {
            q: Mutex::new(InQ::default()),
            cv: Condvar::new(),
        });
        let q2 = Arc::clone(&q);
        std::thread::Builder::new()
            .name(format!("tp-ptyd-in-{sid}"))
            .spawn(move || loop {
                let chunk = {
                    let mut g = lock(&q2.q);
                    loop {
                        if g.closed {
                            return;
                        }
                        if let Some(c) = g.chunks.pop_front() {
                            g.bytes = g.bytes.saturating_sub(c.len());
                            break c;
                        }
                        g = q2
                            .cv
                            .wait(g)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                };
                if w.write_all(&chunk).and_then(|()| w.flush()).is_err() {
                    let mut g = lock(&q2.q);
                    g.closed = true;
                    g.chunks.clear();
                    g.bytes = 0;
                    return;
                }
            })
            .map_err(|e| format!("cannot start the input thread: {e}"))?;
        Ok(q)
    }

    /// Queues input. `Ok(true)` when a Ctrl+C dropped the queued paste.
    pub(crate) fn push(&self, d: &[u8]) -> Result<bool, String> {
        let mut g = lock(&self.q);
        if g.closed {
            return Err("session has exited".to_string());
        }
        let mut dropped = false;
        if d == b"\x03" && g.bytes > CTRL_C_DROP {
            g.chunks.clear();
            g.bytes = 0;
            dropped = true;
        }
        if g.bytes + d.len() > INPUT_CAP {
            return Err("input too large".to_string());
        }
        g.bytes += d.len();
        g.chunks.push_back(d.to_vec());
        drop(g);
        self.cv.notify_one();
        Ok(dropped)
    }

    pub(crate) fn close(&self) {
        let mut g = lock(&self.q);
        g.closed = true;
        g.chunks.clear();
        drop(g);
        self.cv.notify_all();
    }
}

// ------------------------------------------------------------------------------------------------
// Wire lines
// ------------------------------------------------------------------------------------------------

/// `JSON.stringify` of a string (serde_json escapes exactly the same characters).
pub(crate) fn js(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

fn to_json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

fn opt_num<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "null".to_string(), |n| n.to_string())
}

pub(crate) fn exit_lines(sid: &str, code: Option<i32>, signal: Option<i32>) -> (String, String) {
    let head = format!(
        "{{\"t\":\"evt\",\"ev\":\"exit\",\"sid\":{},\"exitCode\":{}",
        js(sid),
        opt_num(code)
    );
    (
        format!("{head}}}"),
        format!("{head},\"signal\":{}}}", opt_num(signal)),
    )
}

pub(crate) fn pid_line(sid: &str, pid: u32) -> String {
    format!(
        "{{\"t\":\"evt\",\"ev\":\"pid\",\"sid\":{},\"pid\":{pid}}}",
        js(sid)
    )
}

pub(crate) fn removed_line(sid: &str) -> String {
    format!("{{\"t\":\"evt\",\"ev\":\"removed\",\"sid\":{}}}", js(sid))
}

fn meta_line(sid: &str, session: &str) -> String {
    format!(
        "{{\"t\":\"evt\",\"ev\":\"meta\",\"sid\":{},\"session\":{session}}}",
        js(sid)
    )
}

/// v1 `buffer` result.
#[derive(Serialize)]
struct BufferR<'a> {
    session: Meta1,
    buffer: &'a str,
}

/// How an attach-shaped request wants its catch-up.
#[derive(Clone, Debug, Default)]
pub(crate) struct AttachReq {
    pub since: Option<u64>,
    pub lines: usize,
    pub raw: bool,
    pub adopt: bool,
    /// `sub` (true) or `snapshot` (false).
    pub subscribe: bool,
}

// ------------------------------------------------------------------------------------------------
// Session
// ------------------------------------------------------------------------------------------------

/// Mutable state of a session (under [`Session::st`]).
pub(crate) struct State {
    pub meta: SessionMeta,
    pub backend: Backend,
    pub input: Option<Arc<InputQ>>,
    /// This process writes the session folder (the holder).
    pub persist: bool,
    pub ring: Ring,
    /// None until a dormant or exited session is loaded (§4.3, lazily).
    pub vt: Option<Vt>,
    pub loaded: bool,
    pub sniff: Sniffer,
    pub pending: String,
    pub flush_at: Option<Instant>,
    pub last_out: Option<Instant>,
    pub sync_since: Option<Instant>,
    pub seg: Vec<u8>,
    pub seg_start: u64,
    pub seg_opened: Option<Instant>,
    pub attention: bool,
    pub busy: bool,
    pub restored: Option<proto::Restored>,
    pub dormant: Option<proto::Dormant>,
    pub cwd_now_at: u64,
    /// seq at the last meta.json write / snapshot.
    pub meta_seq: u64,
    pub snap_seq: u64,
    pub snap_at: Instant,
    /// Output or input since the last checkpoint scan.
    pub activity: bool,
    pub last_activity: Instant,
    /// ms of a real exit (MAX_EXITED pruning).
    pub exited_at: Option<u64>,
    /// Killed or removed: its folder goes when the process is gone.
    pub removed: bool,
    pub meta_event_at: Option<Instant>,
    pub meta_event_due: bool,
    pub last_viewer: Instant,
    pub poison_logged: bool,
    /// The last cleaned OSC 0/2 title of the running program (never persisted; `meta.title`
    /// stays the user's or the default name).
    pub program_title: Option<String>,
    /// `program_title` was set while Claude ran: it goes when Claude stops.
    pub title_claude: bool,
    pub title_event_at: Option<Instant>,
    pub title_event_due: bool,
    /// pipe v1 shows `pid:null` since this instant (Windows, until the `pid` event).
    pub v1_pid_hidden: Option<Instant>,
    /// The ConPTY of the last process (`meta2.conpty`), None off Windows or before a start.
    pub conpty: Option<&'static str>,
    /// A bundled ConPTY's process: its terminal replies reach it once (replygate.rs).
    pub gate: Option<ReplyGate>,
}

pub(crate) struct Session {
    pub sid: String,
    pub uid: String,
    pub dir: PathBuf,
    pub st: Mutex<State>,
}

impl State {
    pub(crate) fn new(meta: SessionMeta, backend: Backend, persist: bool, loaded: bool) -> State {
        let seq = meta.seq;
        let now = Instant::now();
        State {
            meta,
            backend,
            input: None,
            persist,
            ring: Ring::new(seq),
            vt: None,
            loaded,
            sniff: Sniffer::new(),
            pending: String::new(),
            flush_at: None,
            last_out: None,
            sync_since: None,
            seg: Vec::new(),
            seg_start: seq,
            seg_opened: None,
            attention: false,
            busy: false,
            restored: None,
            dormant: None,
            cwd_now_at: 0,
            meta_seq: seq,
            snap_seq: seq,
            snap_at: now,
            activity: false,
            last_activity: now,
            exited_at: None,
            removed: false,
            meta_event_at: None,
            meta_event_due: false,
            last_viewer: now,
            poison_logged: false,
            program_title: None,
            title_claude: false,
            title_event_at: None,
            title_event_due: false,
            v1_pid_hidden: None,
            conpty: None,
            gate: None,
        }
    }

    pub(crate) fn live(&self) -> bool {
        !self.meta.exited && !matches!(self.backend, Backend::None)
    }

    /// Claude runs in the session (as `meta.claude` says).
    pub(crate) fn claude_running(&self) -> bool {
        let claude = self.meta.claude.as_ref();
        claude
            .and_then(crate::claude::from_json)
            .is_some_and(|c| c.running)
    }

    /// Forgets the program title (exit, restart, restore). True when there was one.
    pub(crate) fn clear_program_title(&mut self) -> bool {
        self.title_claude = false;
        self.title_event_due = false;
        self.program_title.take().is_some()
    }

    /// Claude stopped: a title it set goes with it. True when the title was cleared.
    pub(crate) fn claude_stopped(&mut self) -> bool {
        self.title_claude && !self.claude_running() && self.clear_program_title()
    }

    /// The v1 view (Meta1), with `pid` still null while `v1_pid_hidden`.
    pub(crate) fn meta1(&self) -> Meta1 {
        let mut m = proto::meta1_of(&self.meta2());
        if self.v1_pid_hidden.is_some() {
            m.pid = None;
        }
        m
    }

    pub(crate) fn meta2(&self) -> Meta2 {
        let m = &self.meta;
        let claude = m.claude.as_ref().and_then(crate::claude::from_json);
        let running = claude.as_ref().is_some_and(|c| c.running);
        Meta2 {
            id: m.id.clone(),
            title: m.title.clone(),
            shell: m.shell.clone(),
            cwd: m.cwd.clone(),
            cols: m.cols,
            rows: m.rows,
            pid: m.pid,
            created_at: m.created_at,
            exited: m.exited,
            exit_code: m.exit_code,
            mirror_window_id: m.mirror_window_id.clone(),
            uid: m.uid.clone(),
            started_at: m.started_at,
            seq: self.ring.end(),
            dormant: self.dormant.clone(),
            restored: self.restored.clone(),
            profile: m.profile.clone(),
            cwd_now: m.cwd_now.clone(),
            attention: self.attention,
            busy: self.busy || running,
            claude: claude.map(|c| proto::ClaudeMeta {
                running: c.running,
                session_id: c.session_id,
                source: c.source.to_string(),
                config_dir: c.config_dir.map(|d| d.to_string_lossy().into_owned()),
                resume_waiting: c.resume_waiting,
                cwd: c.cwd.map(|d| d.to_string_lossy().into_owned()),
                args: c.args,
            }),
            proxied: self.backend.proxied(),
            signal: m.signal,
            title_set: m.title_set,
            program_title: self.program_title.clone(),
            conpty: self.conpty.map(str::to_string),
        }
    }

    /// `snapshot.json` bytes, when the VT is healthy.
    pub(crate) fn snapshot_file(&mut self) -> Option<Vec<u8>> {
        let seq = self.ring.end();
        let title = self.meta.title.clone();
        let snap = self.vt.as_mut()?.snapshot(HISTORY_LINES, SNAP_MAX_BYTES)?;
        let file = SnapshotFile {
            v: 1,
            seq,
            cols: snap.cols,
            rows: snap.rows,
            alt: snap.alt,
            cursor: snap.cursor,
            lines: snap.lines,
            title,
            vt: snap.vt,
        };
        serde_json::to_vec(&file).ok()
    }
}

impl Session {
    pub(crate) fn new(dir: PathBuf, st: State) -> Arc<Session> {
        Arc::new(Session {
            sid: st.meta.id.clone(),
            uid: st.meta.uid.clone(),
            dir,
            st: Mutex::new(st),
        })
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, State> {
        lock(&self.st)
    }

    pub(crate) fn meta2(&self) -> Meta2 {
        self.lock().meta2()
    }

    pub(crate) fn meta1(&self) -> Meta1 {
        self.lock().meta1()
    }

    // --------------------------------------------------------------------------------------------
    // Disk (never under the lock)
    // --------------------------------------------------------------------------------------------

    pub(crate) fn write_meta(&self, ctx: &Ctx, st: &mut State) {
        st.meta_seq = st.ring.end();
        st.meta.seq = st.ring.end();
        if !st.persist {
            return;
        }
        if let Ok(bytes) = serde_json::to_vec(&st.meta) {
            ctx.store.push(Job::Meta {
                dir: self.dir.clone(),
                bytes,
            });
        }
    }

    pub(crate) fn write_snapshot(&self, ctx: &Ctx, st: &mut State) {
        if !st.persist || !ctx.store.history() {
            return;
        }
        st.snap_seq = st.ring.end();
        st.snap_at = Instant::now();
        if let Some(bytes) = st.snapshot_file() {
            ctx.store.push(Job::Snapshot {
                dir: self.dir.clone(),
                bytes,
            });
        }
    }

    pub(crate) fn close_segment(&self, ctx: &Ctx, st: &mut State) {
        st.seg_opened = None;
        if st.seg.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut st.seg);
        let accepted = ctx.store.push(Job::Segment {
            dir: self.dir.clone(),
            start: st.seg_start,
            raw,
        });
        if !accepted {
            ctx.log.debug(&format!(
                "store busy: {} output not persisted (a seq gap)",
                self.sid
            ));
        }
    }

    /// Loads a dormant or exited session from disk (§4.3): VT from the snapshot plus the log
    /// after it, the ring from the log, and `seq` with the D7 jump after an unclean end.
    pub(crate) fn ensure_loaded(&self, ctx: &Ctx) {
        let (cols, rows, meta_seq, clean) = {
            let st = self.lock();
            if st.loaded {
                return;
            }
            (st.meta.cols, st.meta.rows, st.meta.seq, st.meta.clean_end)
        };
        let history = ctx.store.history();
        let snap = if history {
            store::read_snapshot(&self.dir)
        } else {
            None
        };
        let segs = if history {
            store::read_history(&self.dir)
        } else {
            Vec::new()
        };
        let mut vt = Vt::new(cols, rows, HISTORY_LINES);
        let from = snap.as_ref().map_or(0, |s| s.seq);
        if let Some(s) = &snap {
            vt.feed(s.vt.as_bytes());
        }
        let mut ring = Ring::new(segs.first().map_or(meta_seq, |(s, _)| *s));
        let mut log_end = 0u64;
        for (start, raw) in &segs {
            let text = String::from_utf8_lossy(raw);
            let end = start + raw.len() as u64;
            log_end = log_end.max(end);
            if end > from {
                let off = usize::try_from(from.saturating_sub(*start)).unwrap_or(usize::MAX);
                let off = ceil_boundary(&text, off);
                if let Some(rest) = text.get(off..) {
                    vt.feed(rest.as_bytes());
                }
            }
            ring.push_at(*start, &text);
        }
        let _ = vt.take_replies();
        let mut seq = meta_seq.max(log_end).max(from);
        if !clean {
            seq = seq.saturating_add(SEQ_JUMP);
        }
        ring.jump_to(seq);
        let mut g = self.lock();
        let st = &mut *g;
        if st.loaded {
            return;
        }
        st.ring = ring;
        st.vt = Some(vt);
        st.loaded = true;
        st.meta.seq = seq;
        st.meta_seq = seq;
        st.snap_seq = seq;
        st.seg_start = seq;
        st.last_viewer = Instant::now();
    }

    // --------------------------------------------------------------------------------------------
    // Output pipeline (§4.1)
    // --------------------------------------------------------------------------------------------

    /// Appends output (valid UTF-8) to ring, log, VT and sniffer, and hands it to the coalescer.
    pub(crate) fn push(self: &Arc<Self>, ctx: &Arc<Ctx>, text: &str) {
        if text.is_empty() {
            return;
        }
        self.ensure_loaded(ctx);
        let mut g = self.lock();
        let st = &mut *g;
        // pipe v1: the pid comes before the first output after the spawn's first moment.
        self.announce_v1_pid(ctx, st, false);
        let now = Instant::now();
        let seq_start = st.ring.end();
        st.ring.push(text);
        let seq = st.ring.end();
        st.meta.seq = seq;
        st.meta.last_output_at = now_ms();
        st.activity = true;
        st.last_activity = now;
        // Log segment (in memory; the store writer does the I/O).
        if st.persist && ctx.store.history() {
            if !st.seg.is_empty() && st.seg_start + st.seg.len() as u64 != seq_start {
                self.close_segment(ctx, st);
            }
            if st.seg.is_empty() {
                st.seg_start = seq_start;
                st.seg_opened = Some(now);
            }
            st.seg.extend_from_slice(text.as_bytes());
            if st.seg.len() >= store::SEG_MAX {
                self.close_segment(ctx, st);
            }
        }
        // Queries first: the VT's replies below go through the gate.
        if let Some(gate) = st.gate.as_mut() {
            gate.on_output(text.as_bytes(), now);
        }
        // VT, and its replies when nobody else can answer (§4.6).
        if let Some(vt) = st.vt.as_mut() {
            vt.feed(text.as_bytes());
        }
        self.answer_replies(ctx, st);
        if st.vt.as_ref().is_some_and(Vt::poisoned) && !st.poison_logged {
            st.poison_logged = true;
            ctx.log.warn(&format!(
                "vt: {} poisoned by a panic; serving raw",
                self.sid
            ));
        }
        // Sniffer: program title, cwd, bell, synchronized output. A title never replaces
        // `meta.title` (the user's or the default name, which v1 shows as before); the shell's
        // own path titles (ConPTY at start-up) are no program title.
        let out = st.sniff.feed(text.as_bytes());
        let mut meta_changed = false;
        let mut title_changed = false;
        if let Some(title) = out.title {
            let shell = st.meta.shell.as_str();
            let title = title.filter(|t| !crate::sniff::is_shell_title(t, shell));
            if title != st.program_title {
                st.title_claude = title.is_some() && st.claude_running();
                st.program_title = title;
                // A renamed session shows its name: the title is kept for a reset, unannounced.
                title_changed = !st.meta.title_set;
            }
        }
        if let Some(cwd) = out.cwd {
            if st.meta.cwd_now.as_deref() != Some(cwd.as_str()) {
                st.meta.cwd_now = Some(cwd);
                st.cwd_now_at = now_ms();
                meta_changed = true;
                self.write_meta(ctx, st);
            }
        }
        if out.bell && !st.attention {
            st.attention = true;
            meta_changed = true;
        }
        if seq.saturating_sub(st.meta_seq) >= META_EVERY {
            self.write_meta(ctx, st);
        }
        // Coalescer (D27).
        let quiet = st
            .last_out
            .is_none_or(|t| now.duration_since(t) >= COALESCE);
        st.last_out = Some(now);
        st.pending.push_str(text);
        if out.sync_open {
            if st.sync_since.is_none() {
                st.sync_since = Some(now);
                self.schedule_tick(ctx, SYNC_TICK);
            }
        } else {
            st.sync_since = None;
        }
        if st.pending.len() >= COALESCE_BYTES || (out.sync_end && !out.sync_open) {
            self.flush_pending(ctx, st);
        } else if let Some(since) = st.sync_since {
            let due = since + SYNC_HOLD;
            if now >= due {
                self.flush_pending(ctx, st);
            } else {
                self.schedule_flush(ctx, st, due);
            }
        } else if quiet && st.flush_at.is_none() {
            self.flush_pending(ctx, st);
        } else {
            self.schedule_flush(ctx, st, now + COALESCE);
        }
        if meta_changed {
            self.meta_event(ctx, st, false);
        } else if title_changed {
            self.title_event(ctx, st);
        }
    }

    /// A change of the program title alone: a v2 `meta` at most once per second, the latest
    /// value on the trailing edge (a spinner in the title must not flood every phone).
    fn title_event(self: &Arc<Self>, ctx: &Arc<Ctx>, st: &mut State) {
        let now = Instant::now();
        if let Some(at) = st.title_event_at {
            if now.duration_since(at) < TITLE_EVENT_GAP {
                if !st.title_event_due {
                    st.title_event_due = true;
                    let me = Arc::clone(self);
                    let ctx2 = Arc::clone(ctx);
                    let wait = (at + TITLE_EVENT_GAP).saturating_duration_since(now);
                    ctx.rt.spawn(async move {
                        tokio::time::sleep(wait).await;
                        let mut g = me.lock();
                        let st = &mut *g;
                        if st.title_event_due {
                            st.title_event_due = false;
                            me.title_event(&ctx2, st);
                        }
                    });
                }
                return;
            }
        }
        st.title_event_at = Some(now);
        st.title_event_due = false;
        self.meta_event(ctx, st, false);
    }

    /// pipe v1 on Windows (§3.1-5, as the Node host): the spawn reply says `pid:null` and a
    /// `pid` event follows, before the first output or a moment later.
    pub(crate) fn hide_v1_pid(self: &Arc<Self>, ctx: &Arc<Ctx>) {
        {
            let mut st = self.lock();
            if st.meta.pid.is_none() {
                return;
            }
            st.v1_pid_hidden = Some(Instant::now());
        }
        let me = Arc::clone(self);
        let ctx2 = Arc::clone(ctx);
        ctx.rt.spawn(async move {
            tokio::time::sleep(V1_PID_DELAY).await;
            let mut g = me.lock();
            let st = &mut *g;
            me.announce_v1_pid(&ctx2, st, true);
        });
    }

    /// The v1 `pid` event of a hidden pid (once); `now`: also within `V1_PID_QUIET`.
    fn announce_v1_pid(&self, ctx: &Ctx, st: &mut State, now: bool) {
        let Some(since) = st.v1_pid_hidden else {
            return;
        };
        if !now && since.elapsed() < V1_PID_QUIET {
            return;
        }
        st.v1_pid_hidden = None;
        if let Some(pid) = st.meta.pid {
            self.flush_pending(ctx, st);
            let line = pid_line(&self.sid, pid);
            ctx.hub.emit(Some(&line), None::<&str>, None);
        }
    }

    /// Writes the replies the VT model queued (DA, CPR, DECRQM: after a feed, or held DEC 2026
    /// bytes released by a tick or a resize) to the shell, but only while no viewer is attached
    /// to answer them itself (§4.6).
    fn answer_replies(&self, ctx: &Ctx, st: &mut State) {
        let Some(vt) = st.vt.as_ref() else {
            return;
        };
        let replies = vt.take_replies();
        if replies.is_empty() || ctx.hub.viewer(&self.sid) {
            return;
        }
        let replies = match st.gate.as_mut() {
            Some(gate) => gate.filter_input(&replies, Instant::now()).into_owned(),
            None => replies,
        };
        if replies.is_empty() {
            return;
        }
        if let Some(q) = &st.input {
            let _ = q.push(replies.as_bytes());
        }
    }

    fn schedule_flush(self: &Arc<Self>, ctx: &Arc<Ctx>, st: &mut State, at: Instant) {
        if st.flush_at.is_some_and(|t| t <= at) {
            return;
        }
        st.flush_at = Some(at);
        let me = Arc::clone(self);
        let ctx2 = Arc::clone(ctx);
        let wait = at.saturating_duration_since(Instant::now());
        ctx.rt.spawn(async move {
            tokio::time::sleep(wait).await;
            me.flush_due(&ctx2, at);
        });
    }

    fn schedule_tick(self: &Arc<Self>, ctx: &Arc<Ctx>, after: Duration) {
        let me = Arc::clone(self);
        let ctx2 = Arc::clone(ctx);
        ctx.rt.spawn(async move {
            tokio::time::sleep(after).await;
            let mut g = me.lock();
            let st = &mut *g;
            if let Some(vt) = st.vt.as_mut() {
                vt.tick(Instant::now());
            }
            me.answer_replies(&ctx2, st);
            if st.sync_since.is_some() {
                drop(g);
                me.schedule_tick(&ctx2, SYNC_TICK);
            }
        });
    }

    /// The coalescer timer: flush unless an open sync block may still hold the bytes.
    fn flush_due(self: &Arc<Self>, ctx: &Arc<Ctx>, at: Instant) {
        let mut g = self.lock();
        let st = &mut *g;
        if st.flush_at != Some(at) {
            return;
        }
        st.flush_at = None;
        let now = Instant::now();
        if let Some(vt) = st.vt.as_mut() {
            vt.tick(now);
        }
        self.answer_replies(ctx, st);
        if st.pending.is_empty() {
            return;
        }
        if let Some(since) = st.sync_since {
            if now < since + SYNC_HOLD {
                self.schedule_flush(ctx, st, since + SYNC_HOLD);
                return;
            }
            // Held long enough: the block counts as closed until the sniffer sees it again.
            st.sync_since = None;
        }
        self.flush_pending(ctx, st);
    }

    /// Sends the coalesced bytes as one `data` event (seq = the offset after them).
    pub(crate) fn flush_pending(&self, ctx: &Ctx, st: &mut State) {
        if st.pending.is_empty() {
            return;
        }
        let d = std::mem::take(&mut st.pending);
        let seq = st.ring.end();
        let head = format!(
            "{{\"t\":\"evt\",\"ev\":\"data\",\"sid\":{},\"d\":{}",
            js(&self.sid),
            js(&d)
        );
        let v1 = format!("{head}}}");
        let v2 = format!("{head},\"seq\":{seq}}}");
        ctx.hub.emit(Some(&v1), Some(&v2), Some(&self.sid));
    }

    /// A `meta` event. `v1` also tells v1 connections (the v1 triggers: the `meta` op, a size
    /// change, a restore); otherwise only v2 connections hear it, coalesced to one per 250 ms.
    pub(crate) fn meta_event(self: &Arc<Self>, ctx: &Arc<Ctx>, st: &mut State, v1: bool) {
        // pipe v1: a hidden pid is announced before any v1 `meta` event, as the Node host's
        // `pid` event always comes before the first resize or rename.
        if v1 {
            self.announce_v1_pid(ctx, st, true);
        }
        // I7: never reordered against this session's data.
        self.flush_pending(ctx, st);
        let now = Instant::now();
        if !v1 {
            if let Some(at) = st.meta_event_at {
                if now.duration_since(at) < META_EVENT_GAP {
                    if !st.meta_event_due {
                        st.meta_event_due = true;
                        let me = Arc::clone(self);
                        let ctx2 = Arc::clone(ctx);
                        let wait = (at + META_EVENT_GAP).saturating_duration_since(now);
                        ctx.rt.spawn(async move {
                            tokio::time::sleep(wait).await;
                            let mut g = me.lock();
                            let st = &mut *g;
                            if st.meta_event_due {
                                st.meta_event_due = false;
                                me.meta_event(&ctx2, st, false);
                            }
                        });
                    }
                    return;
                }
            }
        }
        st.meta_event_at = Some(now);
        st.meta_event_due = false;
        // This event carries the current program title too.
        st.title_event_due = false;
        let v2_line = meta_line(&self.sid, &to_json(&st.meta2()));
        let v1_line = v1.then(|| meta_line(&self.sid, &to_json(&st.meta1())));
        ctx.hub.emit(v1_line.as_deref(), Some(&v2_line), None);
    }

    // --------------------------------------------------------------------------------------------
    // Attach-shaped replies (I2/I5)
    // --------------------------------------------------------------------------------------------

    /// v1 `buffer`: the last `--scrollback` bytes, after flushing what the coalescer holds.
    pub(crate) fn buffer(&self, ctx: &Ctx, conn: &Conn, id: Option<&Value>) {
        self.ensure_loaded(ctx);
        let mut g = self.lock();
        let st = &mut *g;
        self.flush_pending(ctx, st);
        if let Some(id) = id {
            let text = st.ring.last_bytes(ctx.opts.scrollback);
            let r = BufferR {
                session: st.meta1(),
                buffer: &text,
            };
            conn.send(&crate::ops::res_ok(id, &to_json(&r)));
        }
    }

    /// v2 `sub` / `snapshot`.
    pub(crate) fn attach(&self, ctx: &Ctx, conn: &Conn, id: Option<&Value>, req: &AttachReq) {
        self.ensure_loaded(ctx);
        let mut g = self.lock();
        let st = &mut *g;
        self.flush_pending(ctx, st);
        st.last_viewer = Instant::now();
        if req.subscribe {
            conn.subscribe(&self.sid);
        }
        let Some(id) = id else {
            return;
        };
        let seq = st.ring.end();
        let delta = req.since.filter(|s| *s <= seq && seq - s <= RAW_MAX as u64);
        let mut r = AttachR {
            session: st.meta2(),
            seq,
            mode: String::new(),
            snapshot: None,
            d: None,
        };
        if req.raw {
            r.mode = "raw".into();
            r.d = Some(st.ring.last_bytes(RAW_MAX));
        } else if req.adopt {
            r.mode = "adopt".into();
            r.snapshot = vt_snapshot(st, req.lines);
            r.d = Some(st.ring.text());
        } else if let Some(d) = delta.and_then(|s| st.ring.delta(s)) {
            r.mode = "delta".into();
            r.d = Some(d);
        } else if let Some(snap) = vt_snapshot(st, req.lines) {
            r.mode = "snapshot".into();
            r.snapshot = Some(snap);
        } else {
            r.mode = "raw".into();
            r.d = Some(st.ring.last_bytes(RAW_MAX));
        }
        conn.send(&crate::ops::res_ok(id, &to_json(&r)));
    }

    // --------------------------------------------------------------------------------------------
    // Requests
    // --------------------------------------------------------------------------------------------

    pub(crate) fn input(self: &Arc<Self>, ctx: &Arc<Ctx>, d: &str) -> Result<(), String> {
        let mut g = self.lock();
        let st = &mut *g;
        if st.meta.exited || st.removed {
            return Err("session has exited".to_string());
        }
        let now = Instant::now();
        st.activity = true;
        st.last_activity = now;
        if st.attention {
            st.attention = false;
            self.meta_event(ctx, st, false);
        }
        let q = match &st.backend {
            Backend::Pty(_) => st.input.clone(),
            Backend::Proxy(up) => {
                up.input(d);
                return Ok(());
            }
            Backend::None => None,
        };
        // A terminal reply nothing waits for any more (a second viewer's, a replay's) is dropped.
        let d = match st.gate.as_mut() {
            Some(gate) => gate.filter_input(d, now),
            None => Cow::Borrowed(d),
        };
        drop(g);
        let Some(q) = q else {
            return Err("session has exited".to_string());
        };
        if d.is_empty() {
            return Ok(());
        }
        if q.push(d.as_bytes())? {
            ctx.log
                .info(&format!("{}: input queue dropped for Ctrl+C", self.sid));
        }
        Ok(())
    }

    /// v1 `resize`: same size → nothing; else resize the process and emit `meta`.
    pub(crate) fn resize(self: &Arc<Self>, ctx: &Arc<Ctx>, cols: u16, rows: u16) {
        let mut g = self.lock();
        let st = &mut *g;
        if st.meta.cols == cols && st.meta.rows == rows {
            return;
        }
        st.meta.cols = cols;
        st.meta.rows = rows;
        let exited = st.meta.exited;
        match &st.backend {
            Backend::Pty(p) if !exited => {
                if let Err(e) = p.resize(cols, rows) {
                    ctx.log
                        .debug(&format!("pty {}: resize failed: {e}", self.sid));
                }
            }
            Backend::Proxy(up) if !exited => up.resize(cols, rows),
            _ => {}
        }
        if let Some(vt) = st.vt.as_mut() {
            vt.resize(cols, rows);
            if vt.poisoned() {
                let _ = vt.rebuild(st.ring.text().as_bytes());
            }
        }
        self.answer_replies(ctx, st);
        self.meta_event(ctx, st, true);
    }

    /// v1 `meta`: title (sets `titleSet`) and mirrorWindowId; always emits `meta`. `reset`
    /// (v2 `resetTitle`) gives the session its shell's name back and clears `titleSet`, so
    /// the program title shows again.
    pub(crate) fn set_meta(
        self: &Arc<Self>,
        ctx: &Arc<Ctx>,
        title: Option<String>,
        mirror: Option<Option<String>>,
        reset: bool,
    ) {
        let mut g = self.lock();
        let st = &mut *g;
        let title = if reset {
            Some(crate::shell::shell_title(&st.meta.shell))
        } else {
            title
        };
        if let Some(t) = &title {
            st.meta.title = t.clone();
            st.meta.title_set = !reset;
        }
        if let Some(m) = &mirror {
            st.meta.mirror_window_id = m.clone();
        }
        if let Backend::Proxy(up) = &st.backend {
            // Only a user's title goes to an adopted host (a reset is this host's own).
            let user_title = title.as_deref().filter(|_| !reset);
            up.set_meta(user_title, mirror.as_ref().map(|m| m.as_deref()));
        }
        if title.is_some() {
            self.write_meta(ctx, st);
        }
        self.meta_event(ctx, st, true);
    }

    // --------------------------------------------------------------------------------------------
    // Process start and exit
    // --------------------------------------------------------------------------------------------

    /// Starts the reader, waiter and input threads of a freshly spawned PTY.
    pub(crate) fn attach_pty(
        self: &Arc<Self>,
        ctx: &Arc<Ctx>,
        parts: PtyParts,
    ) -> Result<(), String> {
        let PtyParts {
            proc,
            reader,
            writer,
            wait,
        } = parts;
        let input = InputQ::start(&self.sid, writer)?;
        let conpty = proc.conpty();
        {
            let mut g = self.lock();
            let st = &mut *g;
            st.conpty = conpty;
            st.gate = (conpty == Some("bundled")).then(ReplyGate::new);
            st.backend = Backend::Pty(Arc::from(proc));
            st.input = Some(Arc::clone(&input));
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let me = Arc::clone(self);
        let ctx_r = Arc::clone(ctx);
        let reading = std::thread::Builder::new()
            .name(format!("tp-ptyd-out-{}", self.sid))
            .spawn(move || {
                read_loop(&me, &ctx_r, reader);
                let _ = done_tx.send(());
            });
        if let Err(e) = reading {
            input.close();
            return Err(format!("cannot start the reader: {e}"));
        }
        let me = Arc::clone(self);
        let ctx_w = Arc::clone(ctx);
        std::thread::Builder::new()
            .name(format!("tp-ptyd-wait-{}", self.sid))
            .spawn(move || {
                let (code, signal) = wait();
                // Exit after the final data: the reader delivers its last bytes first.
                if done_rx.recv_timeout(DRAIN_WAIT).is_err() {
                    ctx_w
                        .log
                        .warn(&format!("pty {}: output did not end after exit", me.sid));
                }
                input.close();
                ctx_w.reg.on_exit(&ctx_w, &me, code, signal);
            })
            .map(|_| ())
            .map_err(|e| format!("cannot start the exit watcher: {e}"))
    }

    /// Records an exit (§4.5) and emits `exit`. Returns whether it is a real exit (the caller
    /// commits it 3 s later) or a dormant one (ending, crash, restart).
    pub(crate) fn record_exit(
        self: &Arc<Self>,
        ctx: &Arc<Ctx>,
        code: Option<i32>,
        signal: Option<i32>,
        reason: &str,
    ) -> bool {
        let ending = ctx.ending.load(Ordering::SeqCst) != 0;
        let reason = if ending && reason == "exit" {
            "restart"
        } else {
            reason
        };
        let real = matches!(reason, "exit" | "killed");
        let mut g = self.lock();
        let st = &mut *g;
        if st.meta.exited {
            return false;
        }
        self.close_segment(ctx, st);
        self.flush_pending(ctx, st);
        let now = now_ms();
        st.meta.exited = true;
        st.meta.exit_code = if real { code } else { None };
        st.meta.signal = if real { signal } else { None };
        st.meta.ended_at = Some(now);
        st.meta.end_reason = Some(reason.to_string());
        st.restored = None;
        st.backend = Backend::None;
        if let Some(q) = st.input.take() {
            q.close();
        }
        if real {
            st.exited_at = Some(now);
        } else {
            st.dormant = crate::dormant::dormant_of(&st.meta, &self.dir);
        }
        st.clear_program_title();
        self.announce_v1_pid(ctx, st, true);
        let (v1, v2) = exit_lines(&self.sid, st.meta.exit_code, st.meta.signal);
        ctx.hub.emit(Some(&v1), Some(&v2), None);
        if !real && !ending {
            // A crash (an upstream gone): persisted at once, auto-restore may follow.
            self.write_meta(ctx, st);
            self.write_snapshot(ctx, st);
        }
        self.meta_event(ctx, st, false);
        real
    }

    /// The deferred commit of a real exit (§4.5): meta and snapshot 3 s after the exit, and only
    /// if no end-session started meanwhile (then the session becomes dormant instead).
    pub(crate) fn commit_exit(self: &Arc<Self>, ctx: &Arc<Ctx>) -> bool {
        let mut g = self.lock();
        let st = &mut *g;
        if st.removed {
            return false;
        }
        if ctx.ending.load(Ordering::SeqCst) != 0 {
            st.meta.exit_code = None;
            st.meta.signal = None;
            st.meta.end_reason = Some("restart".to_string());
            st.exited_at = None;
            st.dormant = crate::dormant::dormant_of(&st.meta, &self.dir);
            self.meta_event(ctx, st, false);
            return false;
        }
        st.meta.clean_end = true;
        st.meta.checkpoint_at = now_ms();
        self.write_snapshot(ctx, st);
        self.write_meta(ctx, st);
        true
    }
}

/// The VT snapshot; a missing VT is built from the ring and a poisoned one rebuilt from it first
/// (best effort, §4.6).
fn vt_snapshot(st: &mut State, lines: usize) -> Option<proto::Snapshot> {
    if st.vt.is_none() {
        let mut vt = Vt::new(st.meta.cols, st.meta.rows, HISTORY_LINES);
        vt.feed(st.ring.text().as_bytes());
        let _ = vt.take_replies();
        st.vt = Some(vt);
    }
    if st.vt.as_ref().is_some_and(Vt::poisoned) {
        let text = st.ring.text();
        let vt = st.vt.as_mut()?;
        if !vt.rebuild(text.as_bytes()) {
            return None;
        }
    }
    st.vt.as_mut()?.snapshot(lines, SNAP_MAX_BYTES)
}

/// The reader thread body: PTY bytes → UTF-8 → the pipeline, inside `catch_unwind`.
fn read_loop(sess: &Arc<Session>, ctx: &Arc<Ctx>, mut reader: Box<dyn Read + Send>) {
    let mut utf8 = Utf8Stream::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let text = utf8.feed(buf.get(..n).unwrap_or_default());
        let pushed =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sess.push(ctx, &text)));
        if pushed.is_err() {
            ctx.log
                .error(&format!("pty {}: output pipeline panicked", sess.sid));
        }
    }
    let tail = utf8.finish();
    if !tail.is_empty() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sess.push(ctx, &tail)));
    }
}

/// Maintenance on the 1 s tick: close idle segments, and drop the VT of a dormant session
/// nobody watched for 60 s.
pub(crate) fn maintain(sess: &Arc<Session>, ctx: &Ctx) {
    let viewer = ctx.hub.subscribed(&sess.sid);
    let mut g = sess.lock();
    let st = &mut *g;
    let now = Instant::now();
    if st
        .seg_opened
        .is_some_and(|t| now.duration_since(t) >= SEG_IDLE)
    {
        sess.close_segment(ctx, st);
    }
    if viewer {
        st.last_viewer = now;
    }
    let idle_vt = !st.live()
        && st.loaded
        && st.persist
        && ctx.store.history()
        && st.pending.is_empty()
        && st.seg.is_empty()
        && now.duration_since(st.last_viewer) >= UNLOAD_AFTER;
    if idle_vt {
        let seq = st.ring.end();
        st.vt = None;
        st.ring = Ring::new(seq);
        st.loaded = false;
        // What is on disk now is complete: a reload must not jump again.
        st.meta.seq = seq;
        st.meta.clean_end = true;
    }
}

/// A checkpoint (§4.3): meta every 30 s when seq or lastOutputAt changed; a snapshot after
/// 1 MiB of output, or 10 minutes with some output, or when `force`.
pub(crate) fn checkpoint(sess: &Arc<Session>, ctx: &Ctx, force: bool) {
    let mut g = sess.lock();
    let st = &mut *g;
    if !st.persist {
        return;
    }
    sess.close_segment(ctx, st);
    let seq = st.ring.end();
    let output = seq != st.snap_seq;
    if force || seq != st.meta_seq || st.activity {
        st.meta.checkpoint_at = now_ms();
        if force && ctx.ending.load(Ordering::SeqCst) != 0 {
            st.meta.clean_end = true;
        }
        sess.write_meta(ctx, st);
    }
    let snap_due = seq.saturating_sub(st.snap_seq) >= SNAP_EVERY
        || (output && st.snap_at.elapsed() >= SNAP_IDLE);
    if st.loaded && (force || snap_due) {
        sess.write_snapshot(ctx, st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_lines_match_node() {
        let (v1, v2) = exit_lines("p3", Some(0), None);
        assert_eq!(v1, r#"{"t":"evt","ev":"exit","sid":"p3","exitCode":0}"#);
        assert_eq!(
            v2,
            r#"{"t":"evt","ev":"exit","sid":"p3","exitCode":0,"signal":null}"#
        );
        let (v1, _) = exit_lines("p3", None, Some(9));
        assert_eq!(v1, r#"{"t":"evt","ev":"exit","sid":"p3","exitCode":null}"#);
        assert_eq!(
            pid_line("p1", 42),
            r#"{"t":"evt","ev":"pid","sid":"p1","pid":42}"#
        );
        assert_eq!(
            removed_line("p9"),
            r#"{"t":"evt","ev":"removed","sid":"p9"}"#
        );
        assert_eq!(js("a\u{1b}\"\n\u{2028}"), "\"a\\u001b\\\"\\n\u{2028}\"");
    }

    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn input_queue_cap_and_ctrl_c() {
        // A writer that never runs: the queue is only filled.
        let q = InputQ {
            q: Mutex::new(InQ::default()),
            cv: Condvar::new(),
        };
        let big = vec![b'x'; 1024 * 1024];
        for _ in 0..4 {
            assert_eq!(q.push(&big), Ok(false));
        }
        assert_eq!(q.push(b"y"), Err("input too large".to_string()));
        assert_eq!(q.push(b"\x03"), Ok(true));
        assert_eq!(lock(&q.q).bytes, 1);
        q.close();
        assert_eq!(q.push(b"z"), Err("session has exited".to_string()));
        // A running queue writes in order.
        let out = Arc::new(Mutex::new(Vec::new()));
        let q = InputQ::start("t", Box::new(Sink(Arc::clone(&out)))).unwrap();
        q.push(b"ab").unwrap();
        q.push(b"cd").unwrap();
        for _ in 0..200 {
            if lock(&out).len() == 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(lock(&out).as_slice(), b"abcd");
        q.close();
    }
}
