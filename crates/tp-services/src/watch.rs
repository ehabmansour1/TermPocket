// fs.watch and the `fs.changed` events: one notify watcher per workspace while its room has
// members (rpc.rs starts it on the first join, the maintenance tick stops it 60 s after the room
// empties). Events are coalesced (300 ms quiet, 1 s at most), filtered (the services' own data
// folder, safe-save temp files, .git internals) and also drive `git.changed`. When no watcher can
// be created the workspace runs in mode "none": no fs.changed, git status polled every 5 s.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use notify::event::{Event, EventKind, ModifyKind};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::{json, Value};

use crate::error::SvcResult;
use crate::search::rel_after;
use crate::svccore::{Caller, Core, Workspace};
use crate::util::{display, lock, path_starts_with, same_path};

type EventResult = notify::Result<Event>;

const TICK: Duration = Duration::from_millis(300);
const QUIET: Duration = Duration::from_millis(300);
const MAX_WAIT: Duration = Duration::from_secs(1);
const OVERFLOW_GAP: Duration = Duration::from_secs(2);
const POLL_EVERY: Duration = Duration::from_secs(5);
const POLL_STEP: Duration = Duration::from_millis(250);
const MAX_CHANGES: usize = 200;
/// Nested worktrees a filter remembers.
const NESTED_MAX: usize = 256;

/// Files in .git whose change means the status, a branch or HEAD may have changed.
const GIT_STATE: [&str; 5] = [
    ".git/index",
    ".git/HEAD",
    ".git/MERGE_HEAD",
    ".git/ORIG_HEAD",
    ".git/FETCH_HEAD",
];

/// A running watcher. Dropping it stops the thread (it is never joined, so dropping never blocks).
pub struct Watching {
    watcher: Option<RecommendedWatcher>,
    pub(crate) mode: &'static str,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Watching {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Dropping the watcher drops its sender: the thread sees the channel close and exits.
        drop(self.watcher.take());
        drop(self.thread.take());
    }
}

/// Starts watching the workspace unless it already is. Idempotent; called on every room join.
pub fn ensure_started(core: &Arc<Core>, w: &Arc<Workspace>) {
    let mut problems: Vec<String> = Vec::new();
    {
        let mut slot = lock(&w.watch);
        if slot.is_some() {
            return;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let ctx = Ctx {
            core: Arc::downgrade(core),
            ws: Arc::downgrade(w),
            stop: Arc::clone(&stop),
        };
        let short = w.ws.get(..8).unwrap_or(w.ws.as_str());
        let builder = std::thread::Builder::new().name(format!("tp-watch-{short}"));
        let (tx, rx) = mpsc::channel();
        let (watcher, spawned) = match create_native_watcher(&w.roots, tx) {
            Ok(watcher) => {
                let filter = Filter::new(core, w);
                let spawned = builder.spawn(move || run_native(ctx, rx, filter));
                (Some(watcher), spawned)
            }
            Err(e) => {
                problems.push(format!("watch {}: {e}; git status is polled instead", w.ws));
                (None, builder.spawn(move || run_polling(ctx)))
            }
        };
        let thread = match spawned {
            Ok(handle) => Some(handle),
            Err(e) => {
                problems.push(format!("watch {}: no thread: {e}", w.ws));
                None
            }
        };
        let mode = if watcher.is_some() { "native" } else { "none" };
        *slot = Some(Watching {
            watcher,
            mode,
            stop,
            thread,
        });
    }
    for line in problems {
        core.log(&line);
    }
}

/// Stops the watcher of a workspace (the maintenance tick, 60 s after its room emptied).
pub fn stop(w: &Workspace) {
    let taken = lock(&w.watch).take();
    drop(taken);
}

/// "native", or "none" when there is no watcher (also before one was started).
pub(crate) fn mode(w: &Workspace) -> &'static str {
    let slot = lock(&w.watch);
    slot.as_ref().map_or("none", |x| x.mode)
}

/// `fs.watch {ws}` → `{watching, mode}`.
pub fn fs_watch(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    ensure_started(core, &w);
    let current = mode(&w);
    Ok(json!({"watching": current == "native", "mode": current}))
}

fn create_native_watcher(
    roots: &[PathBuf],
    events: Sender<EventResult>,
) -> Result<RecommendedWatcher, String> {
    let mut watcher = notify::recommended_watcher(events).map_err(|e| e.to_string())?;
    for root in roots {
        let watched = watcher.watch(root, RecursiveMode::Recursive);
        watched.map_err(|e| format!("{}: {e}", display(root)))?;
    }
    Ok(watcher)
}

/// What the watch thread holds: weak references, so a watcher never keeps a workspace alive.
struct Ctx {
    core: Weak<Core>,
    ws: Weak<Workspace>,
    stop: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Created,
    Changed,
    Deleted,
    Any,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Created => "created",
            Kind::Changed => "changed",
            Kind::Deleted => "deleted",
            Kind::Any => "any",
        }
    }
}

/// The roots to keep events for, and the folders to drop events from. 2.4 (C6.8): the git files
/// of a root that is a linked worktree (its git dir is outside it), and the linked worktrees
/// inside a main root.
#[derive(Default)]
struct Filter {
    roots: Vec<PathBuf>,
    skip: Vec<PathBuf>,
    git_files: Vec<PathBuf>,
    git_dirs: Vec<PathBuf>,
    nested: RefCell<Vec<PathBuf>>,
}

enum Place {
    Dropped,
    GitInternal,
    Change(PathBuf),
    /// `.git/worktrees/<name>` of a main root (a worktree was added or removed).
    Worktrees(PathBuf),
    /// The `.git` file of a worktree inside a root: its folder.
    Nested(PathBuf),
    /// A change inside a nested worktree (the change, the worktree).
    Inside(PathBuf, PathBuf),
}

impl Filter {
    fn new(core: &Core, w: &Workspace) -> Filter {
        let skip = core.data_paths().into_iter().map(canonical).collect();
        Filter {
            roots: w.roots.clone(),
            skip,
            ..Filter::default()
        }
    }

    fn place(&self, raw: &Path) -> Place {
        let path = dunce::simplified(raw);
        if self.skip.iter().any(|dir| path_starts_with(path, dir)) {
            return Place::Dropped;
        }
        // A linked worktree's HEAD, index and branches are outside its folder.
        let in_dirs = self.git_dirs.iter().any(|d| path_starts_with(path, d));
        if in_dirs || self.git_files.iter().any(|f| same_path(f, path)) {
            return Place::GitInternal;
        }
        let root = match self.roots.iter().find(|r| path_starts_with(path, r)) {
            Some(root) => root,
            None => return Place::Dropped,
        };
        if is_temp_name(path) {
            return Place::Dropped;
        }
        let rel = rel_after(path, root);
        let git_state = GIT_STATE.contains(&rel.as_str()) || rel.starts_with(".git/refs/");
        if rel == ".git" || git_state {
            return Place::GitInternal;
        }
        let admin = rel.strip_prefix(".git/worktrees/");
        if admin.is_some_and(|name| !name.is_empty() && !name.contains('/')) {
            return Place::Worktrees(root.clone());
        }
        if rel.starts_with(".git/") {
            return Place::Dropped;
        }
        // A worktree's `.git` is a file (a nested repository's is a folder, and a submodule's
        // file names a folder under `.git/modules`).
        let dot_git = rel.ends_with("/.git") && !path.is_dir();
        let folder = path.parent().filter(|_| dot_git);
        if let Some(folder) = folder.filter(|f| self.worktree_file(path, f)) {
            return Place::Nested(folder.to_path_buf());
        }
        let nested = self.nested.borrow();
        let hit = nested.iter().find(|n| path_starts_with(path, n));
        match hit {
            Some(n) => Place::Inside(path.to_path_buf(), n.clone()),
            None => Place::Change(path.to_path_buf()),
        }
    }

    /// The `.git` file at `path` makes `folder` a linked worktree: it names a git folder under
    /// `worktrees`. One that cannot be read (deleted) counts for a worktree known here.
    fn worktree_file(&self, path: &Path, folder: &Path) -> bool {
        match std::fs::read_to_string(path) {
            Ok(text) => names_worktree(&text),
            Err(_) => self.nested.borrow().iter().any(|n| same_path(n, folder)),
        }
    }
}

/// A `.git` file's text names a linked worktree's git folder (`gitdir: <common>/worktrees/<x>`),
/// not a submodule's (`gitdir: <common>/modules/<x>`).
fn names_worktree(text: &str) -> bool {
    let Some(target) = text.lines().find_map(|l| l.strip_prefix("gitdir:")) else {
        return false;
    };
    let target = Path::new(target.trim());
    let parent = target.parent().and_then(Path::file_name);
    parent.is_some_and(|name| name == "worktrees")
}

/// C6.8: a root whose git dir is outside it (a linked worktree) also has its HEAD, its index and
/// the repository's branches watched, as git internals; a main root knows the linked worktrees
/// inside it.
fn watch_git_dirs(w: &Workspace, filter: &mut Filter) {
    let mut extra: Vec<(PathBuf, RecursiveMode)> = Vec::new();
    for root in &w.roots {
        let crate::git::RepoProbe::Repo(loc) = crate::git::repo_loc(root) else {
            continue;
        };
        if path_starts_with(&loc.git_dir, root) {
            let inside = |t: &crate::syncgit::Wt| !t.main && path_starts_with(&t.path, root);
            let listed = crate::syncgit::worktrees(&loc.top).unwrap_or_default();
            let nested = listed.into_iter().filter(inside).map(|t| t.path);
            filter.nested.get_mut().extend(nested);
            continue;
        }
        filter.git_files.push(loc.git_dir.join("HEAD"));
        filter.git_files.push(loc.git_dir.join("index"));
        filter.git_files.push(loc.common.join("packed-refs"));
        let heads = loc.common.join("refs").join("heads");
        filter.git_dirs.push(heads.clone());
        extra.push((loc.git_dir.clone(), RecursiveMode::NonRecursive));
        extra.push((loc.common.clone(), RecursiveMode::NonRecursive));
        extra.push((heads, RecursiveMode::Recursive));
    }
    if extra.is_empty() {
        return;
    }
    let mut slot = lock(&w.watch);
    let Some(watcher) = slot.as_mut().and_then(|s| s.watcher.as_mut()) else {
        return;
    };
    for (dir, mode) in extra {
        // One that cannot be watched: the root's own events still come.
        let _ = watcher.watch(&dir, mode);
    }
}

fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// fs.rs's safe-save temp files: `.<name>.tp-<8 hex>.tmp`.
fn is_temp_name(path: &Path) -> bool {
    let name = match path.file_name().and_then(|n| n.to_str()) {
        Some(name) => name.as_bytes(),
        None => return false,
    };
    let n = name.len();
    if n < 18 || name.first() != Some(&b'.') || !name.ends_with(b".tmp") {
        return false;
    }
    let tag = name.get(n - 16..n - 12);
    let hex = name.get(n - 12..n - 4).unwrap_or_default();
    let lower_hex = hex
        .iter()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
    tag == Some(b".tp-".as_slice()) && lower_hex
}

/// The kind an event maps to, or `None` for events that are ignored (access, metadata).
fn event_kind(kind: &EventKind) -> Option<Kind> {
    match kind {
        EventKind::Access(_) => None,
        EventKind::Create(_) => Some(Kind::Created),
        EventKind::Remove(_) => Some(Kind::Deleted),
        EventKind::Modify(ModifyKind::Metadata(_)) => None,
        EventKind::Modify(ModifyKind::Name(_)) => Some(Kind::Any),
        EventKind::Modify(_) => Some(Kind::Changed),
        _ => Some(Kind::Any),
    }
}

#[derive(Default)]
struct Classified {
    changes: Vec<(PathBuf, Kind)>,
    git_internal: bool,
    overflow: bool,
    /// A change of the root's own checkout (not one inside a nested worktree).
    main_change: bool,
    /// Folders whose worktrees to look at (C6.1), and whether soon (a worktree was added or
    /// removed) or within 10 minutes (activity in it).
    worktrees: Vec<(PathBuf, bool)>,
}

fn classify(filter: &Filter, event: &Event) -> Classified {
    let mut out = Classified::default();
    if event.need_rescan() {
        out.overflow = true;
        return out;
    }
    let kind = match event_kind(&event.kind) {
        Some(kind) => kind,
        None => return out,
    };
    let structural = kind != Kind::Changed;
    for path in &event.paths {
        match filter.place(path) {
            Place::Dropped => {}
            Place::GitInternal => out.git_internal = true,
            Place::Change(p) => {
                out.changes.push((p, kind));
                out.main_change = true;
            }
            Place::Worktrees(root) if structural => out.worktrees.push((root, true)),
            Place::Worktrees(_) => {}
            Place::Nested(folder) => {
                // Known by the text of its file, on any event (git may write the text just after
                // the event that made the file).
                let mut nested = filter.nested.borrow_mut();
                if nested.len() < NESTED_MAX && !nested.contains(&folder) {
                    nested.push(folder.clone());
                }
                out.worktrees.push((folder, true));
            }
            Place::Inside(p, folder) => {
                out.changes.push((p, kind));
                out.worktrees.push((folder, false));
            }
        }
    }
    out
}

/// Changes collected since the last flush.
#[derive(Default)]
struct Pending {
    changes: BTreeMap<PathBuf, Kind>,
    overflow: bool,
    git_internal: bool,
    main_change: bool,
    worktrees: BTreeMap<PathBuf, bool>,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Pending {
    fn add(&mut self, c: Classified) {
        let nothing = c.changes.is_empty() && c.worktrees.is_empty();
        if !c.overflow && !c.git_internal && nothing {
            return;
        }
        self.overflow = self.overflow || c.overflow;
        self.git_internal = self.git_internal || c.git_internal;
        self.main_change = self.main_change || c.main_change;
        for (folder, soon) in c.worktrees {
            let slot = self.worktrees.entry(folder).or_insert(soon);
            *slot = *slot || soon;
        }
        if !self.overflow {
            for (path, kind) in c.changes {
                let slot = self.changes.entry(path).or_insert(kind);
                if *slot != kind {
                    *slot = Kind::Any;
                }
            }
            if self.changes.len() > MAX_CHANGES {
                self.overflow = true;
            }
        }
        if self.overflow {
            self.changes.clear();
        }
        let now = Instant::now();
        if self.first.is_none() {
            self.first = Some(now);
        }
        self.last = Some(now);
    }

    fn due(&self) -> bool {
        match (self.first, self.last) {
            (Some(first), Some(last)) => last.elapsed() >= QUIET || first.elapsed() >= MAX_WAIT,
            _ => false,
        }
    }

    fn has_changes(&self) -> bool {
        self.overflow || !self.changes.is_empty()
    }

    /// Created, deleted or renamed files (or an overflow) make the search index stale.
    fn reindex(&self) -> bool {
        self.overflow || self.changes.values().any(|k| *k != Kind::Changed)
    }

    fn payload(&self) -> Value {
        if self.overflow {
            return json!({"overflow": true, "changes": []});
        }
        let mut changes: Vec<Value> = Vec::with_capacity(self.changes.len());
        for (path, kind) in &self.changes {
            changes.push(json!({"path": display(path), "kind": kind.as_str()}));
        }
        json!({ "changes": changes })
    }
}

fn run_native(ctx: Ctx, rx: Receiver<EventResult>, mut filter: Filter) {
    if let Some(w) = ctx.ws.upgrade() {
        watch_git_dirs(&w, &mut filter);
    }
    let mut pending = Pending::default();
    let mut last_overflow: Option<Instant> = None;
    loop {
        if ctx.stop.load(Ordering::Relaxed) {
            return;
        }
        match rx.recv_timeout(TICK) {
            Ok(Ok(event)) => pending.add(classify(&filter, &event)),
            Ok(Err(_)) => pending.add(overflowed()),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if !pending.due() {
            continue;
        }
        // Overflow storms (npm install, a build): one overflow event per 2 s at most; what
        // comes in meanwhile is merged into the next one.
        let recent = last_overflow.is_some_and(|t| t.elapsed() < OVERFLOW_GAP);
        if pending.overflow && recent {
            continue;
        }
        if pending.overflow {
            last_overflow = Some(Instant::now());
        }
        let batch = std::mem::take(&mut pending);
        if !flush(&ctx, &batch) {
            return;
        }
    }
}

fn overflowed() -> Classified {
    Classified {
        overflow: true,
        ..Classified::default()
    }
}

/// Emits the batch; `false` once the services or the workspace are gone.
fn flush(ctx: &Ctx, batch: &Pending) -> bool {
    let (core, w) = match (ctx.core.upgrade(), ctx.ws.upgrade()) {
        (Some(core), Some(w)) => (core, w),
        _ => return false,
    };
    let changed = batch.has_changes();
    if changed {
        core.emit_ws(&w.ws, "fs.changed", batch.payload());
        if batch.reindex() {
            lock(&w.index).mark_dirty();
        }
    }
    // A change inside a nested worktree is not one of the main checkout (C6.8).
    let main_changed = changed && (batch.overflow || batch.main_change);
    if main_changed || batch.git_internal {
        crate::git::on_activity(&core, &w);
    }
    // Worktree discovery at once (C6.1), while handoff is on.
    if !batch.worktrees.is_empty() && crate::syncpub::flags(&core).on {
        for (folder, soon) in &batch.worktrees {
            crate::syncwt::trigger(&core, folder, *soon);
        }
    }
    true
}

/// Mode "none": git status every 5 s while somebody has the workspace open.
fn run_polling(ctx: Ctx) {
    let mut last = Instant::now();
    loop {
        std::thread::sleep(POLL_STEP);
        if ctx.stop.load(Ordering::Relaxed) {
            return;
        }
        if last.elapsed() < POLL_EVERY {
            continue;
        }
        last = Instant::now();
        let (core, w) = match (ctx.core.upgrade(), ctx.ws.upgrade()) {
            (Some(core), Some(w)) => (core, w),
            _ => return,
        };
        if core.room_size(&w.ws) > 0 {
            crate::git::on_activity(&core, &w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{
        AccessKind, CreateKind, DataChange, Flag, MetadataKind, RemoveKind, RenameMode,
    };

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    fn filter(root: &Path, data: &Path) -> Filter {
        Filter {
            roots: vec![root.to_path_buf()],
            skip: vec![data.to_path_buf()],
            ..Filter::default()
        }
    }

    #[test]
    fn worktree_git_files_and_nested_worktrees() {
        let tmp = std::env::temp_dir();
        let data = tmp.join("tp-svc-classify-data3");
        // A root that is a linked worktree: its git files are elsewhere.
        let main = tmp.join("tp-svc-classify-main");
        let dot_git = main.join(".git");
        let git_dir = dot_git.join("worktrees").join("wt");
        let heads = dot_git.join("refs").join("heads");
        let mut f = filter(&tmp.join("tp-svc-classify-wt"), &data);
        f.git_files = vec![
            git_dir.join("HEAD"),
            git_dir.join("index"),
            dot_git.join("packed-refs"),
        ];
        f.git_dirs = vec![heads.clone()];
        let kind = EventKind::Modify(ModifyKind::Any);
        let watched = [
            git_dir.join("HEAD"),
            git_dir.join("index"),
            dot_git.join("packed-refs"),
            heads.join("feature").join("x"),
        ];
        for p in watched {
            let got = one(&f, kind, p.clone());
            assert!(got.git_internal && got.changes.is_empty(), "{p:?}");
        }
        let other = one(&f, kind, git_dir.join("ORIG_HEAD"));
        assert!(!other.git_internal && other.changes.is_empty());
        // A main root: its worktrees' admin folders, a new `.git` file, a nested worktree.
        let m = filter(&main, &data);
        let made = EventKind::Create(CreateKind::Folder);
        let file = EventKind::Create(CreateKind::File);
        let admin = one(&m, made, git_dir.clone());
        assert_eq!(admin.worktrees, vec![(main.clone(), true)]);
        assert!(one(&m, kind, git_dir.clone()).worktrees.is_empty());
        assert!(one(&m, made, git_dir.join("index")).worktrees.is_empty());
        let nested = main.join(".claude").join("worktrees").join("x");
        let _ = std::fs::remove_dir_all(&main);
        std::fs::create_dir_all(&nested).unwrap();
        let points = format!("gitdir: {}\n", display(&git_dir.with_file_name("x")));
        std::fs::write(nested.join(".git"), points).unwrap();
        let added = one(&m, file, nested.join(".git"));
        assert_eq!(added.worktrees, vec![(nested.clone(), true)]);
        assert!(added.changes.is_empty() && !added.main_change);
        // A change inside it is listed, but it is not a change of the main checkout.
        let inside = one(&m, kind, nested.join("a.txt"));
        assert_eq!(inside.worktrees, vec![(nested.clone(), false)]);
        assert_eq!(inside.changes.len(), 1);
        assert!(!inside.main_change);
        let outside = one(&m, kind, main.join("b.txt"));
        assert!(outside.worktrees.is_empty() && outside.main_change);
        // Coalesced: soon wins.
        let mut pending = Pending::default();
        pending.add(inside);
        pending.add(added);
        assert_eq!(pending.worktrees.get(&nested), Some(&true));
        assert!(pending.has_changes() && !pending.main_change);
        pending.add(outside);
        assert!(pending.main_change);
        // A submodule's `.git` file names a folder under `.git/modules`: it is no worktree, and
        // its changes stay the main checkout's.
        let sub = main.join("lib");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../.git/modules/lib\n").unwrap();
        let module = one(&m, file, sub.join(".git"));
        assert!(module.worktrees.is_empty(), "{:?}", module.worktrees);
        assert!(module.main_change);
        let edit = one(&m, kind, sub.join("b.txt"));
        assert!(edit.worktrees.is_empty() && edit.main_change);
        assert!(names_worktree("gitdir: ../.git/worktrees/x\n"));
        assert!(!names_worktree("gitdir: /src/app/.git/modules/lib\n"));
        assert!(!names_worktree("not a link\n"));
        // A `.git` file that is gone counts only for a worktree known here.
        let removed = EventKind::Remove(RemoveKind::File);
        std::fs::remove_file(nested.join(".git")).unwrap();
        let gone = one(&m, removed, nested.join(".git"));
        assert_eq!(gone.worktrees, vec![(nested.clone(), true)]);
        std::fs::remove_file(sub.join(".git")).unwrap();
        assert!(one(&m, removed, sub.join(".git")).worktrees.is_empty());
        let _ = std::fs::remove_dir_all(&main);
    }

    fn one(f: &Filter, kind: EventKind, path: PathBuf) -> Classified {
        classify(f, &Event::new(kind).add_path(path))
    }

    #[test]
    fn event_kinds_map_to_change_kinds() {
        let root = std::env::temp_dir().join("tp-svc-classify-root");
        let f = filter(&root, &std::env::temp_dir().join("tp-svc-classify-data"));
        let a = root.join("a.txt");
        let cases = [
            (EventKind::Create(CreateKind::File), Some(Kind::Created)),
            (EventKind::Remove(RemoveKind::File), Some(Kind::Deleted)),
            (
                EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                Some(Kind::Changed),
            ),
            (EventKind::Modify(ModifyKind::Any), Some(Kind::Changed)),
            (
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                Some(Kind::Any),
            ),
            (
                EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
                None,
            ),
            (EventKind::Access(AccessKind::Any), None),
            (EventKind::Any, Some(Kind::Any)),
            (EventKind::Other, Some(Kind::Any)),
        ];
        for (kind, expected) in cases {
            let got = one(&f, kind, a.clone());
            let kinds: Vec<Kind> = got.changes.iter().map(|(_, k)| *k).collect();
            assert_eq!(kinds, expected.into_iter().collect::<Vec<Kind>>());
            assert!(!got.overflow && !got.git_internal);
        }
        let got = one(&f, EventKind::Create(CreateKind::File), a.clone());
        assert_eq!(got.changes.first().map(|(p, _)| p.clone()), Some(a));
    }

    #[test]
    fn git_internals_temp_files_and_data_paths() {
        let root = std::env::temp_dir().join("tp-svc-classify-root2");
        let data = root.join("AppData").join("TermPocketData");
        let f = filter(&root, &data);
        let kind = EventKind::Modify(ModifyKind::Any);

        let index = one(&f, kind, root.join(".git").join("index"));
        assert!(index.git_internal && index.changes.is_empty());
        let refs = root.join(".git").join("refs").join("heads").join("main");
        assert!(one(&f, kind, refs).git_internal);
        let objects = one(&f, kind, root.join(".git").join("objects").join("ab"));
        assert!(!objects.git_internal && objects.changes.is_empty());
        let lock_file = one(&f, kind, root.join(".git").join("index.lock"));
        assert!(!lock_file.git_internal && lock_file.changes.is_empty());

        let temp = one(&f, kind, root.join(".a.txt.tp-0a1b2c3d.tmp"));
        assert!(temp.changes.is_empty());
        let not_temp = one(&f, kind, root.join(".a.txt.tp-0A1B2C3D.tmp"));
        assert_eq!(not_temp.changes.len(), 1);
        let under_data = one(&f, kind, data.join("workspaces").join("x.json"));
        assert!(under_data.changes.is_empty());
        let outside = one(&f, kind, std::env::temp_dir().join("elsewhere.txt"));
        assert!(outside.changes.is_empty());

        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert!(classify(&f, &rescan).overflow);
    }

    #[test]
    fn temp_names() {
        assert!(is_temp_name(Path::new(".a.txt.tp-0a1b2c3d.tmp")));
        assert!(is_temp_name(Path::new(".x.tp-ffffffff.tmp")));
        assert!(!is_temp_name(Path::new("a.txt.tp-0a1b2c3d.tmp")));
        assert!(!is_temp_name(Path::new(".a.txt.tp-0a1b2c3.tmp")));
        assert!(!is_temp_name(Path::new(".a.txt.tmp")));
    }

    #[test]
    fn pending_coalesces_and_overflows() {
        let root = std::env::temp_dir().join("tp-svc-pending");
        let mut pending = Pending::default();
        assert!(!pending.due());
        let a = root.join("a.txt");
        let mut c = Classified::default();
        c.changes.push((a.clone(), Kind::Created));
        c.changes.push((a.clone(), Kind::Changed));
        pending.add(c);
        assert_eq!(pending.changes.get(&a), Some(&Kind::Any));
        assert!(pending.reindex());
        let payload = pending.payload();
        assert_eq!(payload["changes"][0]["kind"], "any");
        assert_eq!(payload["changes"][0]["path"], display(&a));

        let mut many = Classified::default();
        for i in 0..=MAX_CHANGES {
            many.changes
                .push((root.join(format!("f{i}")), Kind::Changed));
        }
        pending.add(many);
        assert!(pending.overflow && pending.changes.is_empty());
        assert_eq!(pending.payload(), json!({"overflow": true, "changes": []}));
    }

    #[test]
    fn a_live_watcher_reports_a_new_file() {
        let root = temp_root("watch-live");
        let data = std::env::temp_dir().join("tp-svc-watch-live-data-none");
        let f = filter(&root, &data);
        let (tx, rx) = mpsc::channel();
        let watcher = create_native_watcher(std::slice::from_ref(&root), tx).unwrap();
        // FSEvents may report events from just before the watch started: give it a moment.
        std::thread::sleep(Duration::from_millis(200));
        let file = root.join("live.txt");
        std::fs::write(&file, "x").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = false;
        while !seen && Instant::now() < deadline {
            let event = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(event)) => event,
                _ => continue,
            };
            let got = classify(&f, &event);
            seen = got.overflow || got.changes.iter().any(|(p, _)| p.ends_with("live.txt"));
        }
        drop(watcher);
        assert!(seen, "no event for {}", display(&file));
        let _ = std::fs::remove_dir_all(&root);
    }
}
