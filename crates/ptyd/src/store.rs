//! Session storage on disk (§4.3): `meta.json`, the segmented scrollback logs `log.0`/`log.1`
//! and `snapshot.json` under `<data>/sessions/<uid>/`.
//!
//! **No disk I/O under a session lock.** Sessions hand finished segments, meta and snapshot bytes
//! to one writer thread through a queue. Small jobs are always accepted; segments are refused
//! while 16 MiB of them are queued, and the gap shows up as a `startSeq` jump in the next
//! segment (D7). A write error turns persistence off for that session (logged once).
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use serde::{Deserialize, Serialize};
use tp_ipc::util::{atomic_write, lock};

use crate::log::Log;

/// "TPLOG", 0, 0, version 1.
pub(crate) const HEADER: [u8; 8] = [0x54, 0x50, 0x4C, 0x4F, 0x47, 0x00, 0x00, 0x01];
/// codec u8 · flags u8 · reserved u16 · startSeq u64 · rawLen u32 · compLen u32 · crc32 u32.
const SEG_HEAD: usize = 24;
/// A segment closes at this much raw input (or after 2 s idle, see session.rs).
pub(crate) const SEG_MAX: usize = 64 * 1024;
/// Queued segment bytes past which new segments are refused (persistence pauses).
const QUEUE_SEG_CAP: usize = 16 * 1024 * 1024;
const CODEC_STORED: u8 = 0;
const CODEC_DEFLATE: u8 = 1;
pub(crate) const LOG_FILES: [&str; 2] = ["log.0", "log.1"];
pub(crate) const SNAPSHOT_FILE: &str = "snapshot.json";
pub(crate) const META_FILE: &str = "meta.json";

/// One entry of `meta.logs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct LogRef {
    pub file: String,
    pub start_seq: u64,
}

/// `snapshot.json` (field order is file order).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct SnapshotFile {
    pub v: u32,
    pub seq: u64,
    pub cols: u16,
    pub rows: u16,
    pub alt: bool,
    pub cursor: tp_ipc::proto::Cursor,
    pub lines: usize,
    pub title: String,
    pub vt: String,
}

// ------------------------------------------------------------------------------------------------
// Segment codec
// ------------------------------------------------------------------------------------------------

fn crc32(b: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(b);
    c.sum()
}

fn deflate(raw: &[u8]) -> Option<Vec<u8>> {
    let mut enc = DeflateEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::new(6));
    enc.write_all(raw).ok()?;
    enc.finish().ok()
}

fn inflate(comp: &[u8], raw_len: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw_len);
    let limit = u64::try_from(raw_len).ok()?.saturating_add(1);
    DeflateDecoder::new(comp)
        .take(limit)
        .read_to_end(&mut out)
        .ok()?;
    (out.len() == raw_len).then_some(out)
}

/// One segment: deflated (codec 1) when that is smaller, else stored (codec 0).
pub(crate) fn encode_segment(start: u64, raw: &[u8]) -> Vec<u8> {
    let (codec, payload) = match deflate(raw) {
        Some(c) if c.len() < raw.len() => (CODEC_DEFLATE, c),
        _ => (CODEC_STORED, raw.to_vec()),
    };
    let raw_len = u32::try_from(raw.len()).unwrap_or(u32::MAX);
    let comp_len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(SEG_HEAD + payload.len());
    out.push(codec);
    out.push(0);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&start.to_le_bytes());
    out.extend_from_slice(&raw_len.to_le_bytes());
    out.extend_from_slice(&comp_len.to_le_bytes());
    out.extend_from_slice(&crc32(raw).to_le_bytes());
    out.extend_from_slice(&payload);
    out
}

/// The good segments of a log file and the byte offset after the last good one.
#[derive(Debug, Default)]
pub(crate) struct Decoded {
    pub segments: Vec<(u64, Vec<u8>)>,
    pub good_end: u64,
}

fn le_u32(b: &[u8], at: usize) -> Option<u32> {
    let s: [u8; 4] = b.get(at..at + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(s))
}

fn le_u64(b: &[u8], at: usize) -> Option<u64> {
    let s: [u8; 8] = b.get(at..at + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(s))
}

/// Reads segments up to the first truncated or corrupt one (a torn tail after a crash).
pub(crate) fn decode_log(bytes: &[u8]) -> Decoded {
    let mut out = Decoded::default();
    if bytes.get(..HEADER.len()) != Some(&HEADER[..]) {
        return out;
    }
    let mut at = HEADER.len();
    out.good_end = at as u64;
    loop {
        let Some(head) = bytes.get(at..at + SEG_HEAD) else {
            break;
        };
        let codec = head[0];
        let (Some(start), Some(raw_len), Some(comp_len), Some(crc)) = (
            le_u64(head, 4),
            le_u32(head, 12),
            le_u32(head, 16),
            le_u32(head, 20),
        ) else {
            break;
        };
        let (Ok(raw_len), Ok(comp_len)) = (usize::try_from(raw_len), usize::try_from(comp_len))
        else {
            break;
        };
        let body_at = at + SEG_HEAD;
        let Some(payload) = bytes.get(body_at..body_at + comp_len) else {
            break;
        };
        let raw = match codec {
            CODEC_STORED if comp_len == raw_len => Some(payload.to_vec()),
            CODEC_DEFLATE => inflate(payload, raw_len),
            _ => None,
        };
        let Some(raw) = raw.filter(|r| crc32(r) == crc) else {
            break;
        };
        out.segments.push((start, raw));
        at = body_at + comp_len;
        out.good_end = at as u64;
    }
    out
}

pub(crate) fn read_log_file(path: &Path) -> Decoded {
    match std::fs::read(path) {
        Ok(bytes) => decode_log(&bytes),
        Err(_) => Decoded::default(),
    }
}

/// Every good segment of a session's logs, ordered by `startSeq`.
pub(crate) fn read_history(dir: &Path) -> Vec<(u64, Vec<u8>)> {
    let mut all: Vec<(u64, Vec<u8>)> = Vec::new();
    for f in LOG_FILES {
        all.extend(read_log_file(&dir.join(f)).segments);
    }
    all.sort_by_key(|(s, _)| *s);
    all
}

pub(crate) fn read_snapshot(dir: &Path) -> Option<SnapshotFile> {
    let text = std::fs::read_to_string(dir.join(SNAPSHOT_FILE)).ok()?;
    let s: SnapshotFile = serde_json::from_str(&text).ok()?;
    (s.v == 1).then_some(s)
}

/// Total size of the files in a folder (not recursive: session folders are flat).
pub(crate) fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

// ------------------------------------------------------------------------------------------------
// Writer thread
// ------------------------------------------------------------------------------------------------

/// What the writer needs from the registry (implemented in registry.rs).
pub(crate) trait StoreHooks: Send + Sync {
    /// `snapshot.json` bytes of the session in folder `uid` now (rotation writes it first).
    fn snapshot_bytes(&self, uid: &str) -> Option<Vec<u8>>;
    /// The session's `meta.logs` changed; returns the `meta.json` bytes to write.
    fn logs_changed(&self, uid: &str, logs: Vec<LogRef>) -> Option<Vec<u8>>;
    /// Persistence of `uid` failed and is off from now on.
    fn failed(&self, uid: &str, err: &str);
    /// A log rotated (GC runs after each rotation).
    fn rotated(&self);
}

pub(crate) enum Job {
    /// Atomic `meta.json` write (fsynced by `atomic_write`).
    Meta {
        dir: PathBuf,
        bytes: Vec<u8>,
    },
    Snapshot {
        dir: PathBuf,
        bytes: Vec<u8>,
    },
    Segment {
        dir: PathBuf,
        start: u64,
        raw: Vec<u8>,
    },
    /// fsync every open log (and `F_FULLFSYNC` once on macOS when `full`), then signal.
    Flush {
        full: bool,
        done: std::sync::mpsc::Sender<()>,
    },
    /// Truncate the inactive log of a live session (GC step 3).
    DropInactive {
        dir: PathBuf,
    },
    /// Delete `log.*` and `snapshot.json` (history off, D9).
    DropHistory {
        dir: PathBuf,
    },
    /// Close the handles of a session and delete its folder.
    Remove {
        dir: PathBuf,
    },
    /// Close the handles of a session (unloaded, or no longer written by us).
    Close {
        dir: PathBuf,
    },
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    seg_bytes: usize,
}

struct Inner {
    q: Mutex<Queue>,
    cv: Condvar,
    log: Log,
    log_cap: u64,
    history: AtomicBool,
}

#[derive(Clone)]
pub(crate) struct Store {
    inner: Arc<Inner>,
}

impl Store {
    pub(crate) fn new(log: Log, log_cap: u64, history: bool) -> Store {
        Store {
            inner: Arc::new(Inner {
                q: Mutex::new(Queue::default()),
                cv: Condvar::new(),
                log,
                log_cap: log_cap.max(4096),
                history: AtomicBool::new(history),
            }),
        }
    }

    /// Starts the writer thread. Jobs pushed before are kept.
    pub(crate) fn start(&self, hooks: Arc<dyn StoreHooks>) -> Result<(), String> {
        let inner = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("tp-ptyd-store".into())
            .spawn(move || writer_loop(&inner, hooks.as_ref()))
            .map(|_| ())
            .map_err(|e| format!("cannot start the store writer: {e}"))
    }

    /// Is scrollback history written to disk (`historyOnDisk`, D9)?
    pub(crate) fn history(&self) -> bool {
        self.inner.history.load(Ordering::SeqCst)
    }

    pub(crate) fn set_history(&self, on: bool) {
        self.inner.history.store(on, Ordering::SeqCst);
    }

    /// Queues a job. A segment is refused (false) while the queue holds 16 MiB of segments.
    pub(crate) fn push(&self, job: Job) -> bool {
        let mut q = lock(&self.inner.q);
        if let Job::Segment { raw, .. } = &job {
            if q.seg_bytes + raw.len() > QUEUE_SEG_CAP {
                return false;
            }
            q.seg_bytes += raw.len();
        }
        q.jobs.push_back(job);
        drop(q);
        self.inner.cv.notify_one();
        true
    }

    /// Waits until every job queued so far is written and the logs are fsynced.
    pub(crate) fn flush(&self, full: bool, timeout: Duration) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        self.push(Job::Flush { full, done: tx });
        rx.recv_timeout(timeout).is_ok()
    }
}

/// An open log of one session.
struct LogState {
    active: usize,
    file: File,
    len: u64,
    logs: Vec<LogRef>,
}

fn uid_of(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn writer_loop(inner: &Inner, hooks: &dyn StoreHooks) {
    let mut open: HashMap<PathBuf, LogState> = HashMap::new();
    let mut failed: HashSet<PathBuf> = HashSet::new();
    loop {
        let job = {
            let mut q = lock(&inner.q);
            loop {
                if let Some(job) = q.jobs.pop_front() {
                    if let Job::Segment { raw, .. } = &job {
                        q.seg_bytes = q.seg_bytes.saturating_sub(raw.len());
                    }
                    break job;
                }
                q = inner
                    .cv
                    .wait(q)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        match job {
            Job::Meta { dir, bytes } => {
                if dir.is_dir() {
                    if let Err(e) = atomic_write(&dir.join(META_FILE), &bytes) {
                        inner
                            .log
                            .warn(&format!("store: meta of {}: {e}", uid_of(&dir)));
                    }
                }
            }
            Job::Snapshot { dir, bytes } => {
                if inner.history.load(Ordering::SeqCst) && dir.is_dir() {
                    if let Err(e) = atomic_write(&dir.join(SNAPSHOT_FILE), &bytes) {
                        inner
                            .log
                            .warn(&format!("store: snapshot of {}: {e}", uid_of(&dir)));
                    }
                }
            }
            Job::Segment { dir, start, raw } => {
                if failed.contains(&dir) || !inner.history.load(Ordering::SeqCst) {
                    continue;
                }
                if let Err(e) = append(inner, hooks, &mut open, &dir, start, &raw) {
                    open.remove(&dir);
                    failed.insert(dir.clone());
                    hooks.failed(&uid_of(&dir), &e);
                }
            }
            Job::Flush { full, done } => {
                for st in open.values() {
                    let _ = st.file.sync_all();
                }
                if full {
                    full_fsync(open.values().next().map(|s| &s.file));
                }
                let _ = done.send(());
            }
            Job::DropInactive { dir } => drop_inactive(hooks, &mut open, &dir),
            Job::DropHistory { dir } => {
                open.remove(&dir);
                for f in LOG_FILES {
                    let _ = std::fs::remove_file(dir.join(f));
                }
                let _ = std::fs::remove_file(dir.join(SNAPSHOT_FILE));
            }
            Job::Remove { dir } => {
                open.remove(&dir);
                failed.remove(&dir);
                if let Err(e) = std::fs::remove_dir_all(&dir) {
                    if dir.exists() {
                        inner
                            .log
                            .warn(&format!("store: cannot remove {}: {e}", uid_of(&dir)));
                    }
                }
            }
            Job::Close { dir } => {
                open.remove(&dir);
                failed.remove(&dir);
            }
        }
    }
}

/// macOS: one `F_FULLFSYNC` flushes the drive cache (plain fsync does not).
#[cfg(target_os = "macos")]
fn full_fsync(file: Option<&File>) {
    use std::os::fd::AsRawFd;
    if let Some(f) = file {
        // SAFETY: fcntl on an fd we own; failure is ignored (best effort).
        unsafe {
            libc::fcntl(f.as_raw_fd(), libc::F_FULLFSYNC);
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn full_fsync(_file: Option<&File>) {}

/// Opens the log of a session for appending: picks the file holding the newest segment, cuts a
/// torn tail off it (before the first append after a load, §4.3) and lists both files.
fn open_log(dir: &Path, start: u64) -> Result<LogState, String> {
    let decoded: Vec<Decoded> = LOG_FILES
        .iter()
        .map(|f| read_log_file(&dir.join(f)))
        .collect();
    let newest = |d: &Decoded| d.segments.last().map(|(s, _)| *s);
    let active = match (
        decoded.first().and_then(newest),
        decoded.get(1).and_then(newest),
    ) {
        (Some(a), Some(b)) if b > a => 1,
        (None, Some(_)) => 1,
        _ => 0,
    };
    let path = dir.join(LOG_FILES[active]);
    let good_end = decoded.get(active).map(|d| d.good_end).unwrap_or(0);
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", LOG_FILES[active]))?;
    let len = if good_end < HEADER.len() as u64 {
        file.set_len(0).map_err(|e| e.to_string())?;
        file.write_all(&HEADER).map_err(|e| e.to_string())?;
        HEADER.len() as u64
    } else {
        file.set_len(good_end).map_err(|e| e.to_string())?;
        good_end
    };
    file.seek(SeekFrom::Start(len)).map_err(|e| e.to_string())?;
    let mut logs = Vec::new();
    for (i, d) in decoded.iter().enumerate() {
        if i == active {
            continue;
        }
        if let Some((first, _)) = d.segments.first() {
            logs.push(LogRef {
                file: LOG_FILES[i].to_string(),
                start_seq: *first,
            });
        }
    }
    let first = decoded
        .get(active)
        .and_then(|d| d.segments.first().map(|(s, _)| *s))
        .unwrap_or(start);
    logs.push(LogRef {
        file: LOG_FILES[active].to_string(),
        start_seq: first,
    });
    logs.sort_by_key(|l| l.start_seq);
    Ok(LogState {
        active,
        file,
        len,
        logs,
    })
}

fn append(
    inner: &Inner,
    hooks: &dyn StoreHooks,
    open: &mut HashMap<PathBuf, LogState>,
    dir: &Path,
    start: u64,
    raw: &[u8],
) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    if !open.contains_key(dir) {
        let st = open_log(dir, start)?;
        let logs = st.logs.clone();
        open.insert(dir.to_path_buf(), st);
        if let Some(meta) = hooks.logs_changed(&uid_of(dir), logs) {
            atomic_write(&dir.join(META_FILE), &meta)?;
        }
    }
    let Some(st) = open.get_mut(dir) else {
        return Ok(());
    };
    let seg = encode_segment(start, raw);
    st.file
        .write_all(&seg)
        .map_err(|e| format!("write {}: {e}", LOG_FILES[st.active]))?;
    st.len += seg.len() as u64;
    if st.len <= inner.log_cap {
        return Ok(());
    }
    // Rotation (§4.3): a fresh snapshot first, so snapshot.seq ≥ the start of what remains.
    let uid = uid_of(dir);
    if let Some(bytes) = hooks.snapshot_bytes(&uid) {
        atomic_write(&dir.join(SNAPSHOT_FILE), &bytes)?;
    }
    let next = 1 - st.active;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join(LOG_FILES[next]))
        .map_err(|e| format!("open {}: {e}", LOG_FILES[next]))?;
    file.write_all(&HEADER).map_err(|e| e.to_string())?;
    let _ = st.file.sync_all();
    let end = start + raw.len() as u64;
    let kept = st
        .logs
        .iter()
        .find(|l| l.file == LOG_FILES[st.active])
        .cloned();
    st.logs = kept.into_iter().collect();
    st.logs.push(LogRef {
        file: LOG_FILES[next].to_string(),
        start_seq: end,
    });
    st.active = next;
    st.file = file;
    st.len = HEADER.len() as u64;
    if let Some(meta) = hooks.logs_changed(&uid, st.logs.clone()) {
        atomic_write(&dir.join(META_FILE), &meta)?;
    }
    hooks.rotated();
    Ok(())
}

fn drop_inactive(hooks: &dyn StoreHooks, open: &mut HashMap<PathBuf, LogState>, dir: &Path) {
    let Some(st) = open.get_mut(dir) else {
        // Not written by this process yet: the file without the newest segment goes.
        let decoded: Vec<Decoded> = LOG_FILES
            .iter()
            .map(|f| read_log_file(&dir.join(f)))
            .collect();
        let newest = |d: &Decoded| d.segments.last().map(|(s, _)| *s).unwrap_or(0);
        let (a, b) = (
            decoded.first().map(newest).unwrap_or(0),
            decoded.get(1).map(newest).unwrap_or(0),
        );
        let inactive = if a >= b { 1 } else { 0 };
        let _ = std::fs::remove_file(dir.join(LOG_FILES[inactive]));
        return;
    };
    let inactive = 1 - st.active;
    let _ = std::fs::remove_file(dir.join(LOG_FILES[inactive]));
    let before = st.logs.len();
    st.logs.retain(|l| l.file != LOG_FILES[inactive]);
    if st.logs.len() != before {
        if let Some(meta) = hooks.logs_changed(&uid_of(dir), st.logs.clone()) {
            let _ = atomic_write(&dir.join(META_FILE), &meta);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Incompressible bytes (xorshift32): deflate never makes them smaller.
    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x.to_be_bytes()[0]
            })
            .collect()
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ptyd-store-{name}-{}-{}",
            std::process::id(),
            tp_ipc::util::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn segment_round_trip_both_codecs() {
        let text = "hello ".repeat(2000);
        let compressible = encode_segment(5, text.as_bytes());
        assert_eq!(compressible[0], CODEC_DEFLATE);
        let random = noise(300, 0x9e37_79b9);
        let stored = encode_segment(9000, &random);
        assert_eq!(stored[0], CODEC_STORED);
        let mut file = HEADER.to_vec();
        file.extend_from_slice(&compressible);
        file.extend_from_slice(&stored);
        let d = decode_log(&file);
        assert_eq!(d.segments.len(), 2);
        assert_eq!(d.segments[0], (5, text.into_bytes()));
        assert_eq!(d.segments[1], (9000, random));
        assert_eq!(d.good_end, file.len() as u64);
    }

    #[test]
    fn torn_tail_and_crc_mismatch_stop_the_reader() {
        let a = encode_segment(0, b"first");
        let b = encode_segment(5, b"second");
        let mut file = HEADER.to_vec();
        file.extend_from_slice(&a);
        let good = file.len();
        file.extend_from_slice(&b[..b.len() - 2]);
        let d = decode_log(&file);
        assert_eq!(d.segments.len(), 1);
        assert_eq!(d.good_end, good as u64);
        let mut bad = HEADER.to_vec();
        let mut c = encode_segment(0, b"payload");
        let last = c.len() - 1;
        c[last] ^= 0xff;
        bad.extend_from_slice(&c);
        assert!(decode_log(&bad).segments.is_empty());
        assert!(decode_log(b"NOTALOG!").segments.is_empty());
    }

    struct Hooks {
        snaps: AtomicUsize,
        order: Mutex<Vec<String>>,
        dir: PathBuf,
    }

    impl StoreHooks for Hooks {
        fn snapshot_bytes(&self, _uid: &str) -> Option<Vec<u8>> {
            self.snaps.fetch_add(1, Ordering::SeqCst);
            let present: Vec<bool> = LOG_FILES
                .iter()
                .map(|f| self.dir.join(f).exists())
                .collect();
            lock(&self.order).push(format!("snapshot {present:?}"));
            Some(b"{\"v\":1,\"seq\":1}".to_vec())
        }
        fn logs_changed(&self, _uid: &str, logs: Vec<LogRef>) -> Option<Vec<u8>> {
            lock(&self.order).push(format!("logs {}", logs.len()));
            serde_json::to_vec(&logs).ok()
        }
        fn failed(&self, _uid: &str, err: &str) {
            lock(&self.order).push(format!("failed {err}"));
        }
        fn rotated(&self) {
            lock(&self.order).push("rotated".into());
        }
    }

    #[test]
    fn torn_tail_then_append_is_readable_and_rotation_snapshots_first() {
        let root = temp("rot");
        let dir = root.join("0123456789abcdef0123456789abcdef");
        std::fs::create_dir_all(&dir).unwrap();
        // A torn tail left by a crash.
        let mut file = HEADER.to_vec();
        file.extend_from_slice(&encode_segment(0, b"before"));
        file.extend_from_slice(&[1, 0, 0, 0, 9, 9]);
        std::fs::write(dir.join("log.0"), &file).unwrap();
        let store = Store::new(Log::none(), 4096, true);
        let hooks = Arc::new(Hooks {
            snaps: AtomicUsize::new(0),
            order: Mutex::new(Vec::new()),
            dir: dir.clone(),
        });
        store.start(hooks.clone()).unwrap();
        // A jump (D7): the next segment starts far past the last one.
        let jump = 8 * 1024 * 1024;
        assert!(store.push(Job::Segment {
            dir: dir.clone(),
            start: jump,
            raw: b"after".to_vec()
        }));
        assert!(store.flush(false, Duration::from_secs(10)));
        let segs = read_history(&dir);
        assert_eq!(
            segs,
            vec![(0, b"before".to_vec()), (jump, b"after".to_vec())]
        );
        // Rotation: incompressible data past the 4 KiB cap.
        let raw = noise(5000, 0x2545_f491);
        assert!(store.push(Job::Segment {
            dir: dir.clone(),
            start: jump + 5,
            raw
        }));
        assert!(store.flush(false, Duration::from_secs(10)));
        assert_eq!(hooks.snaps.load(Ordering::SeqCst), 1);
        let order = lock(&hooks.order).clone();
        let snap_at = order
            .iter()
            .position(|s| s.starts_with("snapshot"))
            .unwrap();
        let logs_at = order.iter().rposition(|s| s.starts_with("logs")).unwrap();
        assert!(snap_at < logs_at, "{order:?}");
        // The snapshot was taken while log.1 did not exist yet (written before the switch).
        assert_eq!(order[snap_at], "snapshot [true, false]");
        assert!(dir.join(SNAPSHOT_FILE).exists());
        let log1 = std::fs::read(dir.join("log.1")).unwrap();
        assert_eq!(log1, HEADER.to_vec());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn snapshot_file_order() {
        let s = SnapshotFile {
            v: 1,
            seq: 3,
            ..SnapshotFile::default()
        };
        let text = serde_json::to_string(&s).unwrap();
        assert!(
            text.starts_with("{\"v\":1,\"seq\":3,\"cols\":0,\"rows\":0,\"alt\":false,\"cursor\":")
        );
        assert!(text.ends_with("\"lines\":0,\"title\":\"\",\"vt\":\"\"}"));
    }
}
