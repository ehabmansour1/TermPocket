//! The apply log of Get and Undo get (M4 §6.7–6.8): `<common>/termpocket/apply-log.jsonl`
//! (append-only JSON lines, each written then `sync_data`) and the exact bytes Get replaced or
//! deleted in `<common>/termpocket/undo/<batch>/<n>` (fsynced before the `file` line that names
//! them, before the write: a crashed Get stays undoable, RV11).

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::error::SvcError;
use crate::fs::set_field;
use crate::svccore::Workspace;
use crate::syncgit::{self, RepoRef};
use crate::util::{atomic_write, display, hex, now_ms, random_bytes, sha256, str_of};

/// Rotation keeps this many groups…
const KEEP_GROUPS: usize = 20;
/// …younger than this.
const KEEP_MS: u64 = 14 * 24 * 3600 * 1000;
/// The log is rotated when it has more lines than this.
const MAX_LINES: usize = 2000;
/// A log larger than this is not read (it is rotated first).
const READ_CAP: u64 = 64 * 1024 * 1024;

fn log_path(common: &Path) -> PathBuf {
    common.join("termpocket").join("apply-log.jsonl")
}

fn io_err(what: &str, path: &Path, e: &std::io::Error) -> SvcError {
    SvcError::new("E_IO", format!("{what} {} failed: {e}", display(path)))
}

/// Appends one line and makes it durable.
fn append(path: &Path, line: &Value) -> Result<(), SvcError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| io_err("create", dir, &e))?;
    }
    let mut text = line.to_string();
    text.push('\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| io_err("open", path, &e))?;
    let written = file.write_all(text.as_bytes());
    written.map_err(|e| io_err("write", path, &e))?;
    file.sync_data().map_err(|e| io_err("write", path, &e))
}

/// Writes a backup and fsyncs it.
fn write_backup(path: &Path, bytes: &[u8]) -> Result<(), SvcError> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| io_err("create", dir, &e))?;
    }
    let mut file = std::fs::File::create(path).map_err(|e| io_err("write", path, &e))?;
    let written = file.write_all(bytes);
    written.map_err(|e| io_err("write", path, &e))?;
    file.sync_all().map_err(|e| io_err("write", path, &e))
}

/// What was on disk before Get touched a file.
#[derive(Debug, Clone)]
pub(crate) struct Before {
    pub exists: bool,
    pub sha256: String,
    pub size: u64,
    pub exec: bool,
    /// `undo/<batch>/<n>` (relative to `<common>/termpocket`), when the file existed.
    pub backup: Option<String>,
}

impl Before {
    fn value(&self) -> Value {
        json!({
            "exists": self.exists, "sha256": self.sha256, "size": self.size, "exec": self.exec,
            "backup": self.backup,
        })
    }
}

/// One Get (or one follow-up call of a Get): lines are written as files are touched.
pub(crate) struct Batch {
    dir: PathBuf,
    log: PathBuf,
    pub id: String,
    pub group: String,
    wt: String,
    started: bool,
    next: u32,
    files: Vec<Value>,
    refs: Vec<Value>,
    /// Files kept as "mine" (dismissed at their version): Undo shows them again (§6.8 step 4).
    mine: Vec<String>,
    /// "get", or (2.4) "ffprep" (C5.6) and "follow" (C5.8).
    kind: &'static str,
    /// The commits an ff-prep or a follow went between: (from, to).
    span: Option<(String, String)>,
    /// The `stage` entries of an ff-prep.
    staged: Vec<Value>,
}

impl Batch {
    /// A new batch; `group` = the group of the Get it continues (RV15), else its own id.
    pub(crate) fn new(common: &Path, wt: &str, group: Option<String>) -> Result<Batch, SvcError> {
        let tag = random_bytes::<8>().map_err(|e| SvcError::new("E_IO", e))?;
        let id = format!("b_{}", hex(&tag));
        let group = group.unwrap_or_else(|| id.clone());
        Ok(Batch {
            dir: common.join("termpocket"),
            log: log_path(common),
            id,
            group,
            wt: wt.to_string(),
            started: false,
            next: 0,
            files: Vec::new(),
            refs: Vec::new(),
            mine: Vec::new(),
            kind: "get",
            span: None,
            staged: Vec::new(),
        })
    }

    /// A batch of `kind` "ffprep" or "follow" (2.4) that goes from the commit `span.0` to
    /// `span.1`.
    pub(crate) fn of_kind(
        common: &Path,
        wt: &str,
        group: Option<String>,
        kind: &'static str,
        span: (&str, &str),
    ) -> Result<Batch, SvcError> {
        let mut b = Batch::new(common, wt, group)?;
        b.kind = kind;
        b.span = Some((span.0.to_string(), span.1.to_string()));
        Ok(b)
    }

    fn span_value(&self) -> Value {
        match &self.span {
            Some((from, to)) => json!({"from": from, "to": to}),
            None => Value::Null,
        }
    }

    /// The `started` line, once, before the first file or ref.
    fn start(&mut self) -> Result<(), SvcError> {
        if self.started {
            return Ok(());
        }
        let line = json!({
            "v": 1, "batch": self.id, "group": self.group, "state": "started", "at": now_ms(),
            "wt": self.wt, "kind": self.kind, "span": self.span_value(),
        });
        append(&self.log, &line)?;
        self.started = true;
        Ok(())
    }

    /// Before a write or removal of `rel`: backs up `current` (fsynced) and appends the `file`
    /// line. Returns what was there, for [`Batch::wrote`].
    pub(crate) fn before(
        &mut self,
        rel: &str,
        how: &str,
        current: Option<(&[u8], bool)>,
    ) -> Result<Before, SvcError> {
        let (n, before) = self.backup(current)?;
        let line = json!({
            "v": 1, "batch": self.id, "state": "file", "n": n, "path": rel, "how": how,
            "before": before.value(),
        });
        append(&self.log, &line)?;
        Ok(before)
    }

    /// Before ff-prep stages `rel` (C5.6): backs up the bytes there (`current`) and appends the
    /// `stage` line with the index entry it had (`index`: mode and oid, `None`: none) and the
    /// sha256 of the file afterwards (`after`, `None`: no file). `how`: "staged" (the bytes are
    /// kept) or "reset" (the tip's version is written).
    pub(crate) fn stage(
        &mut self,
        rel: &str,
        how: &str,
        current: Option<(&[u8], bool)>,
        index: Option<(&str, &str)>,
        after: Option<&str>,
    ) -> Result<(), SvcError> {
        let (n, before) = self.backup(current)?;
        let index = index.map(|(mode, oid)| json!({"mode": mode, "oid": oid}));
        let after = match after {
            Some(sha) => json!({"exists": true, "sha256": sha}),
            None => json!({"exists": false}),
        };
        let entry = json!({
            "n": n, "path": rel, "how": how, "before": before.value(), "index": index,
            "after": after,
        });
        let mut line = json!({"v": 1, "batch": self.id, "state": "stage"});
        for key in ["n", "path", "how", "before", "index", "after"] {
            let value = entry.get(key).cloned().unwrap_or(Value::Null);
            set_field(&mut line, key, value);
        }
        append(&self.log, &line)?;
        self.staged.push(entry);
        Ok(())
    }

    /// Backs up `current` (fsynced) as `undo/<batch>/<n>`: `(n, what was there)`.
    fn backup(&mut self, current: Option<(&[u8], bool)>) -> Result<(u32, Before), SvcError> {
        self.start()?;
        let n = self.next;
        self.next += 1;
        let before = match current {
            Some((bytes, exec)) => {
                let backup = format!("undo/{}/{n}", self.id);
                let path = self.dir.join("undo").join(&self.id).join(n.to_string());
                write_backup(&path, bytes)?;
                Before {
                    exists: true,
                    sha256: hex(&sha256(bytes)),
                    size: bytes.len() as u64,
                    exec,
                    backup: Some(backup),
                }
            }
            None => Before {
                exists: false,
                sha256: String::new(),
                size: 0,
                exec: false,
                backup: None,
            },
        };
        Ok((n, before))
    }

    /// After a successful write (`after` = the sha256 on disk and, for a write, the normalised
    /// oid) or removal (`None`).
    pub(crate) fn wrote(
        &mut self,
        rel: &str,
        how: &str,
        before: &Before,
        after: Option<(&str, &str)>,
    ) {
        let after = match after {
            Some((sha, oid)) => json!({"exists": true, "sha256": sha, "oid": oid}),
            None => json!({"exists": false}),
        };
        let entry = json!({"path": rel, "how": how, "before": before.value(), "after": after});
        self.files.push(entry);
    }

    /// `rel` was kept as "mine" (nothing written; listed in the `done` line).
    pub(crate) fn kept_mine(&mut self, rel: &str) {
        self.mine.push(rel.to_string());
    }

    /// The `ref` line, appended before the ref moves.
    pub(crate) fn ref_line(
        &mut self,
        git_ref: &str,
        before: Option<&str>,
        after: &str,
        how: &str,
    ) -> Result<(), SvcError> {
        self.start()?;
        let entry = json!({"ref": git_ref, "before": before, "after": after, "how": how});
        let mut line = json!({"v": 1, "batch": self.id, "state": "ref"});
        for key in ["ref", "before", "after", "how"] {
            let value = entry.get(key).cloned().unwrap_or(Value::Null);
            set_field(&mut line, key, value);
        }
        append(&self.log, &line)?;
        self.refs.push(entry);
        Ok(())
    }

    /// The last ref line did not happen (the move failed): the `done` line leaves it out.
    pub(crate) fn unref(&mut self) {
        self.refs.pop();
    }

    /// The `done` line (nothing when nothing was written). Returns the batch id when there is one.
    pub(crate) fn finish(
        self,
        stream: &str,
        from: &str,
        branch: &str,
    ) -> Result<Option<String>, SvcError> {
        if !self.started {
            return Ok(None);
        }
        let line = json!({
            "v": 1, "batch": self.id, "state": "done", "at": now_ms(), "wt": self.wt,
            "stream": stream, "from": from, "branch": branch, "files": self.files,
            "refs": self.refs, "mine": self.mine, "kind": self.kind, "span": self.span_value(),
            "staged": self.staged,
        });
        append(&self.log, &line)?;
        Ok(Some(self.id))
    }
}

// ---- reading ---------------------------------------------------------------------------------

/// One batch as the log tells it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Logged {
    pub id: String,
    pub group: String,
    pub wt: String,
    pub at: u64,
    /// The `file` lines (unfinished batches are undone from them).
    pub file_lines: Vec<Value>,
    pub ref_lines: Vec<Value>,
    pub done: Option<Value>,
    pub undone: bool,
    /// Line numbers (0-based) of every line of this batch, for rotation.
    lines: Vec<usize>,
    /// "get" (also for 2.3 logs), "ffprep" or "follow".
    kind: String,
    /// (from, to) of an ff-prep or a follow.
    span: Option<(String, String)>,
    /// The `stage` lines (an unfinished ff-prep is undone from them).
    stage_lines: Vec<Value>,
}

impl Logged {
    /// The ff-prep entries Undo puts back: the `done` list, else the `stage` lines.
    fn staged(&self) -> Vec<Value> {
        match self.done_list("staged") {
            Some(list) => list.clone(),
            None => self.stage_lines.clone(),
        }
    }

    /// The list `key` of the `done` line.
    fn done_list(&self, key: &str) -> Option<&Vec<Value>> {
        let list = self.done.as_ref().and_then(|d| d.get(key));
        list.and_then(Value::as_array)
    }

    /// The files Undo restores: the `done` list, else the `file` lines.
    fn files(&self) -> Vec<Value> {
        match self.done_list("files") {
            Some(list) => list.clone(),
            None => self.file_lines.clone(),
        }
    }

    fn refs(&self) -> Vec<Value> {
        match self.done_list("refs") {
            Some(list) => list.clone(),
            None => self.ref_lines.clone(),
        }
    }
}

/// The ff-prep entries of a batch that reset a file to the tip.
fn resets(b: &Logged) -> usize {
    let is_reset = |s: &&Value| str_of(s, "how") == "reset";
    b.staged().iter().filter(is_reset).count()
}

/// A batch of `wt` with id `id` that is not undone.
fn is_live(b: &Logged, id: &str, wt: &str) -> bool {
    b.id == id && b.wt == wt && !b.undone
}

/// Some batch of the list is not undone.
fn has_live(list: &[Logged]) -> bool {
    list.iter().any(|b| !b.undone)
}

/// The boolean `key` of an object (false when missing).
fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

/// The boolean `key` of an optional object.
fn opt_flag(v: Option<&Value>, key: &str) -> Option<bool> {
    v.and_then(|x| x.get(key)).and_then(Value::as_bool)
}

/// The raw lines and the batches, in log order.
fn read_log(common: &Path) -> (Vec<String>, Vec<Logged>) {
    let path = log_path(common);
    let too_big = std::fs::metadata(&path).is_ok_and(|m| m.len() > READ_CAP);
    let text = if too_big {
        String::new()
    } else {
        std::fs::read_to_string(&path).unwrap_or_default()
    };
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let mut order: Vec<String> = Vec::new();
    let mut batches: HashMap<String, Logged> = HashMap::new();
    for (i, line) in lines.iter().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let id = str_of(&v, "batch").to_string();
        if id.is_empty() {
            continue;
        }
        let b = batches.entry(id.clone()).or_insert_with(|| {
            order.push(id.clone());
            Logged {
                id: id.clone(),
                group: id.clone(),
                ..Logged::default()
            }
        });
        b.lines.push(i);
        match str_of(&v, "state") {
            "started" => {
                let group = str_of(&v, "group");
                if !group.is_empty() {
                    b.group = group.to_string();
                }
                b.wt = str_of(&v, "wt").to_string();
                b.at = v.get("at").and_then(Value::as_u64).unwrap_or(0);
                b.kind = match str_of(&v, "kind") {
                    "" => "get".to_string(),
                    kind => kind.to_string(),
                };
                if let Some(span) = v.get("span").filter(|s| s.is_object()) {
                    let (from, to) = (str_of(span, "from"), str_of(span, "to"));
                    b.span = Some((from.to_string(), to.to_string()));
                }
            }
            "file" => b.file_lines.push(v),
            "ref" => b.ref_lines.push(v),
            "stage" => b.stage_lines.push(v),
            "done" => {
                if b.wt.is_empty() {
                    b.wt = str_of(&v, "wt").to_string();
                }
                b.done = Some(v);
            }
            "undone" => b.undone = true,
            _ => {}
        }
    }
    let list = order.iter().filter_map(|id| batches.remove(id));
    (lines, list.collect())
}

/// The groups of a worktree, oldest first: (group id, its batches in log order).
fn groups_of(batches: &[Logged], wt: &str) -> Vec<(String, Vec<Logged>)> {
    let mut out: Vec<(String, Vec<Logged>)> = Vec::new();
    for b in batches.iter().filter(|b| b.wt == wt) {
        match out.iter_mut().find(|(g, _)| *g == b.group) {
            Some((_, list)) => list.push(b.clone()),
            None => out.push((b.group.clone(), vec![b.clone()])),
        }
    }
    out
}

/// The newest group of `wt`, while one of its batches is not undone (only the last Get can be
/// undone: once it is, there is nothing to undo, §6.8).
fn newest_group(batches: &[Logged], wt: &str) -> Option<(String, Vec<Logged>)> {
    let newest = groups_of(batches, wt).pop()?;
    has_live(&newest.1).then_some(newest)
}

/// The group a follow-up call may join (RV15): the newest group of this worktree.
pub(crate) fn current_group(common: &Path, wt: &str) -> Option<String> {
    let (_, batches) = read_log(common);
    newest_group(&batches, wt).map(|(g, _)| g)
}

/// The log of this worktree has a batch `id` that is not undone.
pub(crate) fn has_batch(common: &Path, wt: &str, id: &str) -> bool {
    let (_, batches) = read_log(common);
    batches.iter().any(|b| is_live(b, id, wt))
}

/// `SyncRepo.lastGet`, or `None`.
pub(crate) fn last_get(common: &Path, wt: &str) -> Option<Value> {
    let (_, batches) = read_log(common);
    let (group, list) = newest_group(&batches, wt)?;
    let live: Vec<&Logged> = list.iter().filter(|b| !b.undone).collect();
    let newest = live.last()?;
    // Files written: ff-prep counts the ones it reset to the tip (staging writes nothing).
    let files: usize = live.iter().map(|b| b.files().len() + resets(b)).sum();
    let dir = common.join("termpocket");
    let undoable = live.iter().all(|b| {
        let mut all = b.files();
        all.extend(b.staged());
        all.iter().all(|f| {
            let before = f.get("before");
            let backup = before.map(|x| str_of(x, "backup")).unwrap_or_default();
            backup.is_empty() || dir.join(backup).is_file()
        })
    });
    let from = live
        .iter()
        .rev()
        .find_map(|b| b.done.as_ref().map(|d| str_of(d, "from").to_string()))
        .unwrap_or_default();
    Some(json!({
        "batch": newest.id, "group": group, "at": newest.at, "from": from, "files": files,
        "undoable": undoable,
    }))
}

/// Paths Get wrote with conflict markers (not undone), with the normalised oid it wrote: a file
/// whose current oid is still that one shows `markers` (§6.1 step 5).
pub(crate) fn markers(common: &Path, wt: &str) -> HashMap<String, String> {
    let (_, batches) = read_log(common);
    let mut out = HashMap::new();
    for b in batches.iter().filter(|b| b.wt == wt && !b.undone) {
        let files = b.done_list("files");
        for f in files.into_iter().flatten() {
            let path = str_of(f, "path").to_string();
            let oid = f.get("after").map(|a| str_of(a, "oid")).unwrap_or_default();
            if str_of(f, "how") == "markers" && !oid.is_empty() {
                out.insert(path, oid.to_string());
            } else {
                out.remove(&path);
            }
        }
    }
    out
}

// ---- rotation ----------------------------------------------------------------------------------

/// At the start of each apply: when the log has more than 2000 lines, more than 20 groups or
/// batches older than 14 days, keep the newest 20 groups younger than 14 days (whole groups) and
/// delete the backup folders nothing refers to.
pub(crate) fn rotate(common: &Path) -> Result<(), SvcError> {
    let (lines, batches) = read_log(common);
    let now = now_ms();
    let old = |b: &Logged| b.at != 0 && now.saturating_sub(b.at) > KEEP_MS;
    let mut groups: Vec<String> = Vec::new();
    for b in &batches {
        if !groups.contains(&b.group) {
            groups.push(b.group.clone());
        }
    }
    let too_many = lines.len() > MAX_LINES || groups.len() > KEEP_GROUPS;
    if !too_many && !batches.iter().any(old) {
        return Ok(());
    }
    let all_young = |g: &String| batches.iter().filter(|b| &b.group == g).all(|b| !old(b));
    let young: Vec<String> = groups.iter().filter(|g| all_young(g)).cloned().collect();
    let keep: HashSet<String> = young.iter().rev().take(KEEP_GROUPS).cloned().collect();
    let kept: Vec<&Logged> = batches.iter().filter(|b| keep.contains(&b.group)).collect();
    let mut wanted: Vec<usize> = kept.iter().flat_map(|b| b.lines.iter().copied()).collect();
    wanted.sort_unstable();
    let mut text = String::new();
    for i in wanted {
        if let Some(line) = lines.get(i) {
            text.push_str(line);
            text.push('\n');
        }
    }
    let path = log_path(common);
    atomic_write(&path, text.as_bytes()).map_err(|e| io_err("write", &path, &e))?;
    let ids: HashSet<&str> = kept.iter().map(|b| b.id.as_str()).collect();
    let undo = common.join("termpocket").join("undo");
    if let Ok(entries) = std::fs::read_dir(&undo) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !ids.contains(name.as_str()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(())
}

// ---- Undo (M4 §6.8) -----------------------------------------------------------------------------

/// The sha256 of a file now (`None` = no file).
fn current_sha(path: &Path) -> Result<Option<String>, SvcError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(hex(&sha256(&bytes)))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_err("read", path, &e)),
    }
}

/// The newest not-undone group of `wt`, newest batch first; or the one batch asked for.
fn pick(batches: &[Logged], wt: &str, batch: Option<&str>) -> Result<Vec<Logged>, SvcError> {
    let nothing = || SvcError::new("E_NOTFOUND", "nothing to undo");
    if let Some(id) = batch {
        let found = batches.iter().find(|b| is_live(b, id, wt));
        return found.cloned().map(|b| vec![b]).ok_or_else(nothing);
    }
    let (_, list) = newest_group(batches, wt).ok_or_else(nothing)?;
    Ok(list.into_iter().rev().filter(|b| !b.undone).collect())
}

/// What a file needs: `Some(true)` = restore, `Some(false)` = edited since Get, `None` = untouched.
fn file_check(b: &Logged, f: &Value, now: Option<&str>) -> Option<bool> {
    let before = f.get("before");
    let before_sha = before.map(|x| str_of(x, "sha256")).unwrap_or_default();
    let before_exists = opt_flag(before, "exists");
    if b.done.is_none() {
        // Unfinished: a file still as it was before is untouched; anything else needs a choice.
        let same = match now {
            Some(sha) => before_exists == Some(true) && sha == before_sha,
            None => before_exists == Some(false),
        };
        return if same { None } else { Some(false) };
    }
    let after = f.get("after");
    let after_exists = opt_flag(after, "exists");
    let after_sha = after.map(|x| str_of(x, "sha256"));
    let ok = match now {
        Some(sha) => after_exists == Some(true) && after_sha == Some(sha),
        None => after_exists == Some(false),
    };
    Some(ok)
}

/// `sync.undo` for a repository whose lock is held: `(batch, restored rels, refs)`.
pub(crate) fn undo(
    w: &Workspace,
    repo: &RepoRef,
    batch: Option<&str>,
    force: bool,
) -> Result<Value, SvcError> {
    let (_, batches) = read_log(&repo.common);
    let chosen = pick(&batches, &repo.wt, batch)?;
    // Edited since Get?
    let mut plan: Vec<(String, Value)> = Vec::new();
    let mut changed: Vec<String> = Vec::new();
    for (i, b) in chosen.iter().enumerate() {
        // Paths a newer batch of the Get wrote again: their file entries are checked instead of
        // an ff-prep's `stage` entry (the commit's version, then the uploader's newer edit).
        let newer: HashSet<String> = chosen
            .iter()
            .take(i)
            .flat_map(Logged::files)
            .map(|f| str_of(&f, "path").to_string())
            .collect();
        for f in b.files().iter().rev() {
            let rel = str_of(f, "path").to_string();
            let now = current_sha(&repo.abs(&rel))?;
            match file_check(b, f, now.as_deref()) {
                None => {}
                Some(true) => plan.push((b.id.clone(), f.clone())),
                Some(false) => {
                    changed.push(display(&repo.abs(&rel)));
                    plan.push((b.id.clone(), f.clone()));
                }
            }
        }
        for s in &b.staged() {
            let rel = str_of(s, "path");
            if newer.contains(rel) {
                continue;
            }
            let abs = repo.abs(rel);
            let now = current_sha(&abs)?;
            let left = same_as(s.get("after"), now.as_deref());
            if !left && (b.done.is_some() || !same_as(s.get("before"), now.as_deref())) {
                changed.push(display(&abs));
            }
        }
    }
    if !changed.is_empty() && !force {
        let first = changed.first().cloned().unwrap_or_default();
        let msg = format!("{first} was edited after Get");
        let e = SvcError::new("E_CONFLICT", msg);
        return Err(e.with_data(json!({"paths": changed})));
    }
    let dir = repo.common.join("termpocket");
    let mut restored: Vec<String> = Vec::new();
    for (_, f) in &plan {
        let rel = str_of(f, "path");
        let abs = repo.abs(rel);
        let before = f.get("before").cloned().unwrap_or(Value::Null);
        if flag(&before, "exists") {
            let backup = dir.join(str_of(&before, "backup"));
            let bytes = std::fs::read(&backup).map_err(|e| io_err("read", &backup, &e))?;
            let exec = flag(&before, "exec");
            crate::fs::write_bytes(w, &abs, &bytes, exec, None)?;
        } else {
            crate::fs::remove_file(w, &abs, None)?;
        }
        restored.push(display(&abs));
    }
    let mut refs: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for b in &chosen {
        for r in b.refs().iter().rev() {
            match undo_ref(repo, r)? {
                Ok(to) => refs.push(json!({"ref": str_of(r, "ref"), "to": to})),
                Err(reason) => skipped.push(json!({"ref": str_of(r, "ref"), "reason": reason})),
            }
        }
    }
    // ff-prep and follow batches (2.4) after the refs: HEAD is back where they started.
    for b in &chosen {
        if b.kind == "get" || b.staged().is_empty() {
            continue;
        }
        match undo_staged(Some(w), repo, b, None)? {
            Ok(paths) => restored.extend(paths),
            Err(reason) => skipped.push(json!({"ref": "index", "reason": reason})),
        }
    }
    let log = log_path(&repo.common);
    for b in &chosen {
        let mine: Vec<&String> = restored.iter().collect();
        let at = now_ms();
        let line = json!({"v": 1, "batch": b.id, "state": "undone", "at": at, "restored": mine});
        append(&log, &line)?;
    }
    // The files these batches kept as "mine", per stream: the caller shows them again.
    let mut mine: Vec<Value> = Vec::new();
    for b in &chosen {
        let Some(done) = &b.done else {
            continue;
        };
        let paths = done.get("mine").and_then(Value::as_array);
        if paths.is_some_and(|list| !list.is_empty()) {
            mine.push(json!({"stream": str_of(done, "stream"), "paths": paths}));
        }
    }
    let first = chosen.first().map(|b| b.id.clone()).unwrap_or_default();
    Ok(json!({
        "batch": first, "restored": restored, "refs": refs, "skipped": skipped, "mine": mine,
    }))
}

/// Moves one ref back: `Ok(Ok(oid or null))`, or `Ok(Err(reason))` when it cannot be done safely.
fn undo_ref(repo: &RepoRef, r: &Value) -> Result<Result<Value, String>, SvcError> {
    let name = str_of(r, "ref");
    let after = str_of(r, "after");
    let before = r.get("before").and_then(Value::as_str);
    let zero = syncgit::zero_oid(&repo.hash);
    let how = str_of(r, "how");
    if matches!(how, "moved" | "created") && head_branch(repo)?.as_deref() == Some(name) {
        // A follow switched to it and could not switch back.
        return Ok(Err("the branch is checked out here".to_string()));
    }
    match how {
        "switch" => {
            if head_branch(repo)?.as_deref() != Some(after) {
                return Ok(Err("the branch has changed since Get".to_string()));
            }
            let Some(before) = before else {
                return Ok(Err("nothing to undo".to_string()));
            };
            let mut args = vec!["switch", "-q"];
            match before.strip_prefix("refs/heads/") {
                Some(b) => args.push(b),
                None => args.extend(["--detach", before]),
            }
            let out = syncgit::checkout_git(&repo.top, &args)?;
            if out.code != 0 {
                let first = out.stderr.lines().next();
                return Ok(Err(first.unwrap_or("git switch failed").to_string()));
            }
            Ok(Ok(Value::from(before)))
        }
        "ff" => {
            let head = syncgit::rev_parse(&repo.top, "HEAD")?;
            let Some(before) = before else {
                return Ok(Err("the branch had no commit before".to_string()));
            };
            if head.as_deref() != Some(after) {
                return Ok(Err("the branch has moved since Get".to_string()));
            }
            // `reset --keep` reads the index's file times only: a file Undo get just put back
            // would look changed ("not uptodate") although it is the tip's version.
            syncgit::checkout_git(&repo.top, &["update-index", "-q", "--refresh"])?;
            let args = ["reset", "-q", "--keep", before];
            let out = syncgit::checkout_git(&repo.top, &args)?;
            if out.code != 0 {
                let first = out.stderr.lines().next();
                let first = first.unwrap_or("git reset failed").to_string();
                return Ok(Err(first));
            }
            Ok(Ok(Value::from(before)))
        }
        "moved" => {
            let Some(before) = before else {
                return Ok(Err("the branch had no commit before".to_string()));
            };
            let now = syncgit::rev_parse(&repo.top, name)?;
            if now.as_deref() != Some(after) {
                return Ok(Err("the branch has moved since Get".to_string()));
            }
            syncgit::update_ref(&repo.top, name, before, after)?;
            Ok(Ok(Value::from(before)))
        }
        "created" => {
            let now = syncgit::rev_parse(&repo.top, name)?;
            if now.as_deref() != Some(after) {
                return Ok(Err("the branch has moved since Get".to_string()));
            }
            if after != zero {
                syncgit::delete_ref(&repo.top, name, after)?;
            }
            Ok(Ok(Value::Null))
        }
        _ => Ok(Err("nothing to undo".to_string())),
    }
}

/// The branch HEAD is on (`refs/heads/…`), `None` when detached.
fn head_branch(repo: &RepoRef) -> Result<Option<String>, SvcError> {
    let args = ["symbolic-ref", "-q", "HEAD"];
    let out = syncgit::sgit(&repo.top, &args, None, syncgit::LONG)?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((out.code == 0 && !name.is_empty()).then_some(name))
}

/// The file (sha256 `now`, `None`: no file) is as `side` (an entry's `before` or `after`) tells.
fn same_as(side: Option<&Value>, now: Option<&str>) -> bool {
    let exists = opt_flag(side, "exists");
    match now {
        Some(sha) => exists == Some(true) && side.map(|x| str_of(x, "sha256")) == Some(sha),
        None => exists == Some(false),
    }
}

/// Puts an ff-prep back (C5.6): with HEAD at the commit it started from, the bytes and index
/// entries as they were; with HEAD at its tip, only the files it reset (the index stays at the
/// tip). `Ok(Err(reason))` with HEAD elsewhere. `w`: `None` outside a workspace (the prep's own
/// rollback). `keep`: a file edited since the prep stays as it is and is listed there (an
/// automatic rollback); without it every file goes back (Undo get, which asked first).
fn undo_staged(
    w: Option<&Workspace>,
    repo: &RepoRef,
    b: &Logged,
    mut keep: Option<&mut Vec<String>>,
) -> Result<Result<Vec<String>, String>, SvcError> {
    let head = syncgit::rev_parse(&repo.top, "HEAD")?.unwrap_or_default();
    let Some((from, to)) = &b.span else {
        return Ok(Err("nothing to undo".to_string()));
    };
    let at_from = head == *from;
    if !at_from && head != *to {
        return Ok(Err("the branch has moved since Get".to_string()));
    }
    let dir = repo.common.join("termpocket");
    let zero = syncgit::zero_oid(&repo.hash);
    let mut restored = Vec::new();
    let mut index = String::new();
    for s in b.staged().iter().rev() {
        let rel = str_of(s, "path");
        if !at_from && str_of(s, "how") != "reset" {
            continue;
        }
        let abs = repo.abs(rel);
        let was = s.get("before").cloned().unwrap_or(Value::Null);
        let now = current_sha(&abs)?;
        if !same_as(Some(&was), now.as_deref()) {
            let edited = !same_as(s.get("after"), now.as_deref());
            match keep.as_mut() {
                Some(list) if edited => list.push(display(&abs)),
                _ => {
                    put_back(w, &dir, &abs, &was)?;
                    restored.push(display(&abs));
                }
            }
        }
        if at_from {
            let (mode, oid) = match s.get("index").filter(|i| i.is_object()) {
                Some(i) => (str_of(i, "mode"), str_of(i, "oid")),
                None => ("0", zero.as_str()),
            };
            index.push_str(&format!("{mode} {oid}\t{rel}\0"));
        }
    }
    if !index.is_empty() {
        index_info(repo, index.as_bytes())?;
    }
    Ok(Ok(restored))
}

/// Puts back the file `was` (an entry's `before`) tells: its backup, or no file.
fn put_back(w: Option<&Workspace>, dir: &Path, abs: &Path, was: &Value) -> Result<(), SvcError> {
    if !flag(was, "exists") {
        return match w {
            Some(w) => crate::fs::remove_file(w, abs, None),
            None => remove_plain(abs),
        };
    }
    let backup = dir.join(str_of(was, "backup"));
    let bytes = std::fs::read(&backup).map_err(|e| io_err("read", &backup, &e))?;
    let exec = flag(was, "exec");
    match w {
        Some(w) => crate::fs::write_bytes(w, abs, &bytes, exec, None).map(|_| ()),
        None => write_plain(abs, &bytes, exec),
    }
}

/// Removes a file outside a workspace (gone already: fine).
fn remove_plain(abs: &Path) -> Result<(), SvcError> {
    match std::fs::remove_file(abs) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io_err("delete", abs, &e)),
    }
}

/// Writes `bytes` at `abs` atomically, executable or not, outside a workspace (ff-prep).
pub(crate) fn write_plain(abs: &Path, bytes: &[u8], exec: bool) -> Result<(), SvcError> {
    atomic_write(abs, bytes).map_err(|e| io_err("write", abs, &e))?;
    set_exec(abs, exec).map_err(|e| io_err("write", abs, &e))
}

#[cfg(unix)]
fn set_exec(abs: &Path, exec: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(abs)?.permissions();
    let mode = perms.mode();
    let mode = if exec {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    };
    perms.set_mode(mode);
    std::fs::set_permissions(abs, perms)
}

#[cfg(not(unix))]
fn set_exec(_abs: &Path, _exec: bool) -> std::io::Result<()> {
    Ok(())
}

/// `update-index -z --index-info`: sets index entries (`<mode> <oid>\t<path>\0`; mode 0
/// removes the path).
pub(crate) fn index_info(repo: &RepoRef, input: &[u8]) -> Result<(), SvcError> {
    let args = ["update-index", "-z", "--index-info"];
    let top = &repo.top;
    syncgit::sgit_ok(top, "update-index", &args, Some(input), syncgit::LONG)?;
    Ok(())
}

/// Undoes one ff-prep or follow batch right away (its merge or switch failed, or it could not
/// finish: its refs, then its `stage` entries) and marks it undone; outside a workspace. A file
/// edited since the batch wrote it stays as it is (`kept` in the `undone` line).
pub(crate) fn roll_back(repo: &RepoRef, id: &str) -> Result<(), SvcError> {
    let (_, batches) = read_log(&repo.common);
    let Some(b) = batches.iter().find(|b| is_live(b, id, &repo.wt)) else {
        return Ok(());
    };
    for r in b.refs().iter().rev() {
        // A ref that cannot go back safely stays where it is.
        let _ = undo_ref(repo, r)?;
    }
    let mut kept = Vec::new();
    let restored = match undo_staged(None, repo, b, Some(&mut kept))? {
        Ok(paths) => paths,
        Err(reason) => return Err(SvcError::new("E_GIT", reason)),
    };
    let at = now_ms();
    let line = json!({
        "v": 1, "batch": b.id, "state": "undone", "at": at, "restored": restored, "kept": kept,
    });
    append(&log_path(&repo.common), &line)
}

/// Puts an ff-prep back when its fast-forward did not happen: HEAD is still at the commit it
/// started from (the pull failed or did nothing, C5.6). True when it was put back.
pub(crate) fn roll_back_unmoved(repo: &RepoRef, id: &str) -> Result<bool, SvcError> {
    let (_, batches) = read_log(&repo.common);
    let Some(b) = batches.iter().find(|b| is_live(b, id, &repo.wt)) else {
        return Ok(false);
    };
    let Some((from, _)) = &b.span else {
        return Ok(false);
    };
    let head = syncgit::rev_parse(&repo.top, "HEAD")?;
    if head.as_deref() != Some(from.as_str()) {
        return Ok(false);
    }
    roll_back(repo, id)?;
    Ok(true)
}

/// The kinds of the batches of `wt`, in log order (tests).
#[cfg(test)]
pub(crate) fn kinds(common: &Path, wt: &str) -> Vec<String> {
    let (_, batches) = read_log(common);
    batches
        .iter()
        .filter(|b| b.wt == wt)
        .map(|b| b.kind.clone())
        .collect()
}

/// Every batch id with its group, for tests and checks: newest group of `wt` → its batch ids.
#[cfg(test)]
fn group_ids(common: &Path, wt: &str) -> std::collections::BTreeMap<String, Vec<String>> {
    let (_, batches) = read_log(common);
    let mut out = std::collections::BTreeMap::new();
    for (g, list) in groups_of(&batches, wt) {
        out.insert(g, list.into_iter().map(|b| b.id).collect());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syncgit::{test_ref, test_repo, tgit, twrite};

    fn read(dir: &Path, rel: &str) -> Vec<u8> {
        std::fs::read(dir.join(rel)).unwrap()
    }

    fn ws_for(dir: &Path) -> Workspace {
        crate::fs::test_workspace(vec![dir.to_path_buf()])
    }

    /// Writes like Get does: backup + file line, then the write, then `wrote`.
    fn get_write(b: &mut Batch, w: &Workspace, repo: &RepoRef, rel: &str, bytes: Option<&[u8]>) {
        let abs = repo.abs(rel);
        let current = std::fs::read(&abs).ok();
        let now = current.as_deref().map(|c| (c, false));
        let before = b.before(rel, "clean", now).unwrap();
        match bytes {
            Some(new) => {
                let info = crate::fs::write_bytes(w, &abs, new, false, None).unwrap();
                b.wrote(rel, "clean", &before, Some((&info.sha256, "oid")));
            }
            None => {
                crate::fs::remove_file(w, &abs, None).unwrap();
                b.wrote(rel, "deleted", &before, None);
            }
        }
    }

    #[test]
    fn undo_restores_files_and_refs() {
        let Some(dir) = test_repo("alog-undo", &["a.txt", "gone.txt", "old.txt"]) else {
            return;
        };
        let repo = test_ref(&dir);
        let w = ws_for(&dir);
        let head = tgit(&dir, &["rev-parse", "HEAD"]);
        let mut b = Batch::new(&repo.common, &repo.wt, None).unwrap();
        get_write(&mut b, &w, &repo, "a.txt", Some(b"merged\n"));
        get_write(&mut b, &w, &repo, "gone.txt", None);
        // A rename: the new name written, the old one removed.
        get_write(&mut b, &w, &repo, "new.txt", Some(b"old.txt\n"));
        get_write(&mut b, &w, &repo, "old.txt", None);
        // A created branch.
        let branch = "refs/heads/x-from-pc";
        b.ref_line(branch, None, &head, "created").unwrap();
        let zero = syncgit::zero_oid("sha1");
        syncgit::update_ref(&dir, branch, &head, &zero).unwrap();
        let id = b.finish("stream", "LAPTOP-A", "main").unwrap().unwrap();
        let last = last_get(&repo.common, &repo.wt).unwrap();
        assert_eq!(last["batch"], id.as_str());
        assert_eq!(last["files"], 4);
        assert_eq!(last["undoable"], true);
        assert_eq!(last["from"], "LAPTOP-A");
        // Edited after Get: refused, then forced.
        twrite(&dir, "a.txt", b"edited after get\n");
        let e = undo(&w, &repo, None, false).err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        assert_eq!(e.data.unwrap()["paths"].as_array().map(Vec::len), Some(1));
        let res = undo(&w, &repo, None, true).unwrap();
        assert_eq!(res["batch"], id.as_str());
        assert_eq!(read(&dir, "a.txt"), b"a.txt\n");
        assert_eq!(read(&dir, "gone.txt"), b"gone.txt\n");
        assert_eq!(read(&dir, "old.txt"), b"old.txt\n");
        assert!(!dir.join("new.txt").exists());
        assert_eq!(res["refs"].as_array().map(Vec::len), Some(1));
        let gone = syncgit::rev_parse(&dir, branch).unwrap();
        assert_eq!(gone, None);
        assert!(last_get(&repo.common, &repo.wt).is_none());
        let again = undo(&w, &repo, None, false).err().unwrap();
        assert_eq!(again.code, "E_NOTFOUND");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_crashed_batch_is_undoable() {
        let Some(dir) = test_repo("alog-crash", &["a.txt"]) else {
            return;
        };
        let repo = test_ref(&dir);
        let w = ws_for(&dir);
        twrite(&dir, "run.sh", b"#!/bin/sh\necho old\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exec = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(dir.join("run.sh"), exec).unwrap();
        }
        let mut b = Batch::new(&repo.common, &repo.wt, None).unwrap();
        // `started` + `file` lines, the write done, then a crash (no `done`).
        let old = std::fs::read(dir.join("run.sh")).unwrap();
        b.before("run.sh", "clean", Some((&old, true))).unwrap();
        std::fs::remove_file(dir.join("run.sh")).unwrap();
        let a = Some((&b"a.txt\n"[..], false));
        b.before("a.txt", "clean", a).unwrap();
        let last = last_get(&repo.common, &repo.wt).unwrap();
        assert_eq!(last["undoable"], true);
        // run.sh was removed (changed), a.txt untouched: forced undo restores run.sh only.
        let e = undo(&w, &repo, None, false).err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        let res = undo(&w, &repo, None, true).unwrap();
        assert_eq!(res["restored"].as_array().map(Vec::len), Some(1));
        assert_eq!(std::fs::read(dir.join("run.sh")).unwrap(), old);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(dir.join("run.sh")).unwrap();
            let mode = meta.permissions().mode();
            assert_ne!(mode & 0o111, 0, "the exec bit is back");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_group_of_two_batches_is_undone_at_once() {
        let Some(dir) = test_repo("alog-group", &["a.txt", "b.txt"]) else {
            return;
        };
        let repo = test_ref(&dir);
        let w = ws_for(&dir);
        let mut first = Batch::new(&repo.common, &repo.wt, None).unwrap();
        get_write(&mut first, &w, &repo, "a.txt", Some(b"A\n"));
        let group = first.group.clone();
        first.finish("s", "PC", "main").unwrap();
        let now = current_group(&repo.common, &repo.wt);
        assert_eq!(now.as_deref(), Some(group.as_str()));
        let mut follow = Batch::new(&repo.common, &repo.wt, Some(group.clone())).unwrap();
        get_write(&mut follow, &w, &repo, "b.txt", Some(b"B\n"));
        follow.finish("s", "PC", "main").unwrap();
        assert_eq!(group_ids(&repo.common, &repo.wt)[&group].len(), 2);
        assert_eq!(last_get(&repo.common, &repo.wt).unwrap()["files"], 2);
        let res = undo(&w, &repo, None, false).unwrap();
        assert_eq!(res["restored"].as_array().map(Vec::len), Some(2));
        assert_eq!(read(&dir, "a.txt"), b"a.txt\n");
        assert_eq!(read(&dir, "b.txt"), b"b.txt\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_keeps_twenty_groups_and_markers_are_tracked() {
        let Some(dir) = test_repo("alog-rotate", &["a.txt"]) else {
            return;
        };
        let repo = test_ref(&dir);
        let w = ws_for(&dir);
        let mut ids = Vec::new();
        for i in 0..25 {
            let mut b = Batch::new(&repo.common, &repo.wt, None).unwrap();
            let body = format!("v{i}\n");
            let abs = repo.abs("a.txt");
            let current = std::fs::read(&abs).unwrap();
            let cur = Some((current.as_slice(), false));
            let before = b.before("a.txt", "markers", cur).unwrap();
            let info = crate::fs::write_bytes(&w, &abs, body.as_bytes(), false, None).unwrap();
            let oid = format!("{i:040}");
            let after = Some((info.sha256.as_str(), oid.as_str()));
            b.wrote("a.txt", "markers", &before, after);
            ids.push(b.finish("s", "PC", "main").unwrap().unwrap());
        }
        let undo_dir = repo.common.join("termpocket").join("undo");
        assert_eq!(std::fs::read_dir(&undo_dir).unwrap().count(), 25);
        rotate(&repo.common).unwrap();
        let groups = group_ids(&repo.common, &repo.wt);
        assert_eq!(groups.len(), 20);
        assert!(!groups.contains_key(&ids[0]));
        assert!(groups.contains_key(&ids[24]));
        assert_eq!(std::fs::read_dir(&undo_dir).unwrap().count(), 20);
        let m = markers(&repo.common, &repo.wt);
        let want = format!("{:040}", 24);
        assert_eq!(m.get("a.txt"), Some(&want));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
