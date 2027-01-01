// fs.* handlers (search and watch live in search.rs and watch.rs): list, read, blob, write with
// conflict detection, stat, mkdir, rename, delete (to the trash by default), the browse roots and
// the browse-mode folder listing. Paths are confined by pathsafe; messages echo the path as the
// client sent it. Behaviour follows the VS Code extension (vscode-extension/src/workspace.js).

use std::cmp::Ordering;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::{blob_range, content_str, hash_param, opt_bool, opt_str, req_str, HashParam};
use crate::pathsafe::{contains_root, is_root, resolve, resolve_param, Access};
use crate::svccore::{Caller, Core, Workspace};
use crate::text;
use crate::util::{
    display, hex, lock, mtime_ms, natural_cmp, random_bytes, same_path, sha256, sha256_file,
};

const MIB: usize = 1024 * 1024;
/// fs.read returns at most this much content.
const READ_CAP: usize = 2 * MIB;
/// Above this size fs.read gives `hash: null` (hashing a multi-GB log on every click is slow).
const HASH_CAP: u64 = 64 * 1024 * 1024;
/// fs.write content limit.
const WRITE_CAP: usize = 12 * MIB;
const LIST_CAP: usize = 10_000;
const LIST_DEADLINE: Duration = Duration::from_secs(20);
#[cfg(windows)]
const ROOTS_BUDGET: Duration = Duration::from_secs(3);
const BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
#[cfg(windows)]
const HOME_VAR: &str = "USERPROFILE";
#[cfg(not(windows))]
const HOME_VAR: &str = "HOME";

// ---- handlers ------------------------------------------------------------------------------

/// `fs.roots {}` → the places to browse from: home, then drives (Windows) or volumes (macOS).
pub fn roots(_core: &Arc<Core>, _p: &Value, _caller: &Caller) -> SvcResult {
    Ok(Value::Array(root_list()))
}

/// `fs.list {ws, path?}` → `{path, entries, truncated?, total?}`.
pub fn list(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    list_in(&w, p)
}

/// `fs.list {path, dirsOnly:true}` without `ws`: folders only, absolute path, no confinement.
pub fn list_dirs_browse(path: &str) -> SvcResult {
    let raw = Path::new(path);
    if path.trim().is_empty() || path.contains('\0') || !raw.is_absolute() {
        return Err(SvcError::bad_param("path"));
    }
    let dir = dunce::canonicalize(raw).map_err(|e| SvcError::io("list", path, &e))?;
    let shown = display(&dir);
    list_dir(&dir, path, &shown, true)
}

/// `fs.read {ws, path}`.
pub fn read(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    read_in(&w, p)
}

/// `fs.blob {ws, path, offset?, length?}` → `{path, size, mtime, offset, data, eof}`: a part of a
/// file as base64 (pictures).
pub fn blob(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    blob_in(&w, p)
}

/// `fs.write {ws, path, content, baseHash?}` → `{path, hash, mtime, size}`.
pub fn write(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let (result, created) = write_in(&w, p)?;
    if created {
        lock(&w.index).mark_dirty();
    }
    Ok(result)
}

/// `fs.stat {ws, path}`.
pub fn stat(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    stat_in(&w, p)
}

/// `fs.mkdir {ws, path}` → `{path}`.
pub fn mkdir(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    mkdir_in(&w, p)
}

/// `fs.rename {ws, from, to, overwrite?}` → `{from, to}`.
pub fn rename(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = rename_in(&w, p)?;
    lock(&w.index).mark_dirty();
    Ok(result)
}

/// `fs.delete {ws, path, recursive?, useTrash?}` → `{path, trash}`.
pub fn delete(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let result = delete_in(&w, p)?;
    lock(&w.index).mark_dirty();
    Ok(result)
}

// ---- roots ---------------------------------------------------------------------------------

fn root_list() -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    if let Some(home) = home_dir() {
        let path = display(&home);
        out.push(json!({"name": base_name(&home), "path": path, "kind": "home"}));
    }
    add_system_roots(&mut out);
    out
}

fn home_dir() -> Option<PathBuf> {
    let home = std::env::var_os(HOME_VAR)?;
    if home.is_empty() {
        return None;
    }
    Some(PathBuf::from(home))
}

fn base_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => display(path),
    }
}

/// Drives `C:`–`Z:` that exist, within a 3 s budget (a disconnected network drive can hang).
#[cfg(windows)]
fn add_system_roots(out: &mut Vec<Value>) {
    let started = Instant::now();
    for letter in 'C'..='Z' {
        if started.elapsed() >= ROOTS_BUDGET {
            break;
        }
        let root = format!("{letter}:\\");
        if Path::new(&root).is_dir() {
            let name = format!("{letter}:");
            out.push(json!({"name": name, "path": root, "kind": "drive"}));
        }
    }
}

/// `/` and every folder in /Volumes.
#[cfg(target_os = "macos")]
fn add_system_roots(out: &mut Vec<Value>) {
    out.push(json!({"name": "/", "path": "/", "kind": "volume"}));
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    names.sort();
    for name in names {
        let path = format!("/Volumes/{name}");
        out.push(json!({"name": name, "path": path, "kind": "volume"}));
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn add_system_roots(out: &mut Vec<Value>) {
    out.push(json!({"name": "/", "path": "/", "kind": "volume"}));
}

// ---- list ----------------------------------------------------------------------------------

fn list_in(w: &Workspace, p: &Value) -> SvcResult {
    let input = opt_str(p, "path")?.filter(|s| !s.trim().is_empty());
    match input {
        Some(input) => {
            let r = resolve(w, input, Access::Read)?;
            list_dir(&r.path, input, &r.display, false)
        }
        None => {
            let root = first_root(w)?;
            let shown = display(root);
            list_dir(root, &shown, &shown, false)
        }
    }
}

fn first_root(w: &Workspace) -> Result<&Path, SvcError> {
    match w.roots.first() {
        Some(root) => Ok(root.as_path()),
        None => Err(SvcError::new("E_NOWS", "this workspace has no folder")),
    }
}

struct Item {
    name: String,
    kind: &'static str,
    size: u64,
    mtime: u64,
}

/// Lists a folder: folders first, then natural order; at most 10 000 entries.
fn list_dir(dir: &Path, input: &str, shown: &str, dirs_only: bool) -> SvcResult {
    let meta = std::fs::metadata(dir).map_err(|e| SvcError::io("list", input, &e))?;
    if !meta.is_dir() {
        return Err(SvcError::new(
            "E_NOTDIR",
            format!("{input} is not a folder"),
        ));
    }
    let entries = std::fs::read_dir(dir).map_err(|e| SvcError::io("list", input, &e))?;
    let deadline = Instant::now() + LIST_DEADLINE;
    let mut items: Vec<Item> = Vec::new();
    let mut until_check: u32 = 0;
    for entry in entries {
        if until_check == 0 {
            until_check = 256;
            if Instant::now() >= deadline {
                return Err(list_timeout(shown));
            }
        }
        until_check -= 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let item = list_item(&entry);
        if dirs_only && item.kind != "dir" {
            continue;
        }
        items.push(item);
    }
    items.sort_by(compare_items);
    let total = items.len();
    let truncated = total > LIST_CAP;
    items.truncate(LIST_CAP);
    let mut list: Vec<Value> = Vec::with_capacity(items.len());
    for item in &items {
        let size = item.size;
        let mtime = item.mtime;
        list.push(json!({"name": item.name, "type": item.kind, "size": size, "mtime": mtime}));
    }
    let mut out = json!({"path": shown, "entries": list});
    if truncated {
        set_field(&mut out, "truncated", Value::Bool(true));
        set_field(&mut out, "total", Value::from(total));
    }
    Ok(out)
}

fn list_timeout(shown: &str) -> SvcError {
    let msg = format!("listing {shown} took longer than 20 s (slow or unreachable file system?)");
    SvcError::timeout(msg)
}

/// A folder, or a link to one, is `dir`; another link (also a broken one) is `symlink`.
fn list_item(entry: &std::fs::DirEntry) -> Item {
    let name = entry.file_name().to_string_lossy().into_owned();
    let file_type = entry.file_type().ok();
    let is_link = file_type.is_some_and(|t| t.is_symlink());
    let is_dir = file_type.is_some_and(|t| t.is_dir());
    let (kind, meta) = if is_link {
        match std::fs::metadata(entry.path()) {
            Ok(followed) if followed.is_dir() => ("dir", Some(followed)),
            _ => ("symlink", entry.metadata().ok()),
        }
    } else if is_dir {
        ("dir", entry.metadata().ok())
    } else {
        ("file", entry.metadata().ok())
    };
    let size = match &meta {
        Some(m) if kind != "dir" => m.len(),
        _ => 0,
    };
    let mtime = meta.as_ref().map_or(0, mtime_ms);
    Item {
        name,
        kind,
        size,
        mtime,
    }
}

fn compare_items(a: &Item, b: &Item) -> Ordering {
    // `false` (a folder) sorts first.
    let a_file = a.kind != "dir";
    let b_file = b.kind != "dir";
    let by_kind = a_file.cmp(&b_file);
    by_kind.then_with(|| natural_cmp(&a.name, &b.name))
}

// ---- read ----------------------------------------------------------------------------------

fn read_in(w: &Workspace, p: &Value) -> SvcResult {
    let input = req_str(p, "path")?;
    let r = resolve(w, input, Access::Read)?;
    let meta = regular_file(&r.path, input)?;
    let size = meta.len();
    let head = read_head(&r.path, READ_CAP).map_err(|e| SvcError::io("read", input, &e))?;
    let (bytes, truncated) = head;
    let hash = if !truncated {
        Some(hex(&sha256(&bytes)))
    } else if size <= HASH_CAP {
        let digest = sha256_file(&r.path).map_err(|e| SvcError::io("read", input, &e))?;
        Some(hex(&digest))
    } else {
        None
    };
    let language = text::language_for(&base_name(&r.path));
    let mtime = mtime_ms(&meta);
    if text::is_binary(&bytes) {
        return Ok(json!({
            "path": r.display, "content": "", "languageId": language, "size": size,
            "mtime": mtime, "hash": hash, "isDirty": false, "truncated": false, "binary": true,
        }));
    }
    let (content, encoding) = text::decode(&bytes, truncated);
    Ok(json!({
        "path": r.display, "content": content, "languageId": language, "size": size,
        "mtime": mtime, "hash": hash, "isDirty": false, "truncated": truncated, "binary": false,
        "encoding": encoding.as_str(),
    }))
}

/// The metadata of a file that can be read: not a folder, nor anything that could block.
fn regular_file(path: &Path, input: &str) -> Result<std::fs::Metadata, SvcError> {
    let meta = std::fs::metadata(path).map_err(|e| SvcError::io("read", input, &e))?;
    if meta.is_dir() {
        return Err(is_dir_error(input));
    }
    if !meta.is_file() {
        return Err(not_regular("read", input));
    }
    Ok(meta)
}

/// At most `cap` bytes from the start of the file, and whether the file is longer.
fn read_head(path: &Path, cap: usize) -> std::io::Result<(Vec<u8>, bool)> {
    let file = std::fs::File::open(path)?;
    let limit = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    let truncated = bytes.len() > cap;
    bytes.truncate(cap);
    Ok((bytes, truncated))
}

fn blob_in(w: &Workspace, p: &Value) -> SvcResult {
    let input = req_str(p, "path")?;
    let (offset, length) = blob_range(p)?;
    let r = resolve(w, input, Access::Read)?;
    regular_file(&r.path, input)?;
    let part = read_part(&r.path, offset, length);
    let (bytes, meta) = part.map_err(|e| SvcError::io("read", input, &e))?;
    let size = meta.len();
    let count = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    let eof = offset.saturating_add(count) >= size;
    let data = STANDARD.encode(bytes);
    Ok(json!({
        "path": r.display, "size": size, "mtime": mtime_ms(&meta), "offset": offset,
        "data": data, "eof": eof,
    }))
}

/// At most `length` bytes from `offset` (none past the end), and the metadata of the same open
/// file: a caller that reads in parts sees from it that the file changed in between.
fn read_part(
    path: &Path,
    offset: u64,
    length: u64,
) -> std::io::Result<(Vec<u8>, std::fs::Metadata)> {
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let wanted = length.min(meta.len().saturating_sub(offset));
    let mut bytes = Vec::new();
    if wanted > 0 {
        file.seek(SeekFrom::Start(offset))?;
        file.take(wanted).read_to_end(&mut bytes)?;
    }
    Ok((bytes, meta))
}

fn is_dir_error(input: &str) -> SvcError {
    SvcError::new("E_ISDIR", format!("{input} is a directory"))
}

/// A FIFO, socket or device: opening or reading one could block this thread for good.
fn not_regular(op: &str, input: &str) -> SvcError {
    let msg = format!("{op} {input} failed: it is not a regular file");
    SvcError::new("E_IO", msg)
}

// ---- write ---------------------------------------------------------------------------------

/// The write itself; also says whether the file was created (the search index is then stale).
fn write_in(w: &Workspace, p: &Value) -> Result<(Value, bool), SvcError> {
    let content = content_str(p, "content")?;
    if content.len() > WRITE_CAP {
        let size = u64::try_from(content.len()).unwrap_or(u64::MAX);
        return Err(SvcError::too_big("content", size, WRITE_CAP as u64));
    }
    let base = hash_param(p, "baseHash")?;
    let input = req_str(p, "path")?;
    let r = resolve(w, input, Access::Write)?;
    let _gate = lock(&w.write_gate);
    let target = write_target(&r.path, input)?;
    let existing = existing_meta(&target, input)?;
    if existing.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(is_dir_error(input));
    }
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(not_regular("write", input));
    }
    check_base(&target, input, &base, existing.as_ref())?;
    let mut bytes: Vec<u8> = Vec::with_capacity(content.len() + BOM.len());
    if let Some(meta) = &existing {
        let had_bom = check_writable(&target, input, meta)?;
        if had_bom && !content.starts_with('\u{feff}') {
            bytes.extend_from_slice(&BOM);
        }
    }
    bytes.extend_from_slice(content.as_bytes());
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SvcError::io("write", input, &e))?;
    }
    let written = replace_file(&target, &bytes, existing.as_ref());
    written.map_err(|e| SvcError::io("write", input, &e))?;
    let mtime = std::fs::metadata(&target).map_or(0, |m| mtime_ms(&m));
    let hash = hex(&sha256(&bytes));
    let result = json!({"path": r.display, "hash": hash, "mtime": mtime, "size": bytes.len()});
    Ok((result, existing.is_none()))
}

/// Writing through a symbolic link writes its target (confined by `Access::Write`).
fn write_target(path: &Path, input: &str) -> Result<PathBuf, SvcError> {
    let link = std::fs::symlink_metadata(path);
    if !link.is_ok_and(|m| m.is_symlink()) {
        return Ok(path.to_path_buf());
    }
    dunce::canonicalize(path).map_err(|e| SvcError::io("write", input, &e))
}

fn existing_meta(target: &Path, input: &str) -> Result<Option<std::fs::Metadata>, SvcError> {
    match std::fs::metadata(target) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(SvcError::io("write", input, &e)),
    }
}

/// The `baseHash` rules: absent = blind write; a hash = the file must still have it; `null` =
/// create only.
fn check_base(
    target: &Path,
    input: &str,
    base: &HashParam,
    existing: Option<&std::fs::Metadata>,
) -> Result<(), SvcError> {
    match (base, existing) {
        (HashParam::Absent, _) | (HashParam::Null, None) => Ok(()),
        (HashParam::Hash(_), None) => {
            let data = json!({"hash": null, "mtime": 0, "exists": false});
            Err(conflict(input).with_data(data))
        }
        (HashParam::Hash(want), Some(meta)) => {
            let current = file_hash(target, input)?;
            if current == *want {
                return Ok(());
            }
            Err(conflict(input).with_data(current_data(&current, meta)))
        }
        (HashParam::Null, Some(meta)) => {
            let current = file_hash(target, input)?;
            let error = SvcError::new("E_CONFLICT", format!("{input} already exists"));
            Err(error.with_data(current_data(&current, meta)))
        }
    }
}

fn conflict(input: &str) -> SvcError {
    let msg = format!("{input} was changed on disk since it was read");
    SvcError::new("E_CONFLICT", msg)
}

fn current_data(hash: &str, meta: &std::fs::Metadata) -> Value {
    json!({"hash": hash, "mtime": mtime_ms(meta), "exists": true})
}

fn file_hash(path: &Path, input: &str) -> Result<String, SvcError> {
    let digest = sha256_file(path).map_err(|e| SvcError::io("read", input, &e))?;
    Ok(hex(&digest))
}

/// Refuses to write text over a binary or non-UTF-8 file; says whether it starts with a BOM.
fn check_writable(target: &Path, input: &str, meta: &std::fs::Metadata) -> Result<bool, SvcError> {
    let whole = usize::try_from(meta.len()).is_ok_and(|n| n <= WRITE_CAP);
    let cap = if whole { WRITE_CAP } else { READ_CAP };
    let head = read_head(target, cap).map_err(|e| SvcError::io("read", input, &e))?;
    let (bytes, partial) = head;
    text::writable_text(&bytes, partial).map_err(|kind| not_text(input, kind))
}

fn not_text(input: &str, kind: &str) -> SvcError {
    let msg = format!("{input} is not UTF-8 text ({kind}); refusing to overwrite it");
    SvcError::new("E_NOTTEXT", msg)
}

/// Safe save: a temp file in the same folder, then a rename over the target. Falls back to an
/// in-place write when the rename is refused (Windows: the file is open in another program).
/// A hard-linked file (Unix) is written in place, so its other names see the edit.
fn replace_file(
    target: &Path,
    bytes: &[u8],
    previous: Option<&std::fs::Metadata>,
) -> std::io::Result<()> {
    if let Some(meta) = previous {
        if meta.permissions().readonly() {
            return Err(read_only_error());
        }
        if is_hard_linked(meta) {
            return write_in_place(target, bytes);
        }
    }
    let tmp = temp_path(target)?;
    if let Err(e) = write_temp_file(&tmp, bytes, previous) {
        let _ = std::fs::remove_file(&tmp);
        // A writable file in a folder where no new file may be created: write it in place.
        // Only then: after any other failure (a full disk) truncating the file would lose it.
        let denied = e.kind() == std::io::ErrorKind::PermissionDenied;
        return match previous {
            Some(_) if denied => write_in_place(target, bytes),
            _ => Err(e),
        };
    }
    match std::fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            match previous {
                Some(_) => write_in_place(target, bytes),
                None => Err(e),
            }
        }
    }
}

fn read_only_error() -> std::io::Error {
    let kind = std::io::ErrorKind::PermissionDenied;
    std::io::Error::new(kind, "the file is read-only")
}

/// `.<name>.tp-<8 hex>.tmp` next to the target (watch.rs drops events for this pattern).
fn temp_path(target: &Path) -> std::io::Result<PathBuf> {
    let name = base_name(target);
    let tag = random_bytes::<4>().map_err(std::io::Error::other)?;
    let file = format!(".{name}.tp-{}.tmp", hex(&tag));
    Ok(target.with_file_name(file))
}

fn write_temp_file(
    tmp: &Path,
    bytes: &[u8],
    previous: Option<&std::fs::Metadata>,
) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Some(meta) = previous {
        std::fs::set_permissions(tmp, meta.permissions())?;
    }
    Ok(())
}

fn write_in_place(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(target)?;
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(unix)]
fn is_hard_linked(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn is_hard_linked(_meta: &std::fs::Metadata) -> bool {
    false
}

// ---- stat, mkdir ---------------------------------------------------------------------------

/// Follows symbolic links; a broken link is `{exists:true, type:'symlink', size:0, …}`.
fn stat_in(w: &Workspace, p: &Value) -> SvcResult {
    let r = resolve_param(w, p, "path", Access::Read)?;
    let shown = r.display.as_str();
    match std::fs::metadata(&r.path) {
        Ok(meta) => {
            let kind = if meta.is_dir() { "dir" } else { "file" };
            let size = if meta.is_dir() { 0 } else { meta.len() };
            Ok(json!({
                "path": shown, "exists": true, "type": kind, "size": size,
                "mtime": mtime_ms(&meta), "ctime": created_ms(&meta),
                "readonly": meta.permissions().readonly(),
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(stat_missing(&r.path, shown)),
        Err(e) => Err(SvcError::io("stat", shown, &e)),
    }
}

fn stat_missing(path: &Path, shown: &str) -> Value {
    match std::fs::symlink_metadata(path) {
        Ok(link) if link.is_symlink() => json!({
            "path": shown, "exists": true, "type": "symlink", "size": 0,
            "mtime": mtime_ms(&link), "ctime": created_ms(&link), "readonly": false,
        }),
        _ => json!({"path": shown, "exists": false}),
    }
}

fn created_ms(meta: &std::fs::Metadata) -> u64 {
    let created = meta.created().ok();
    let since = created.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
    since.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// Anything already at the path is an error, as in VS Code's explorer; parents are created.
fn mkdir_in(w: &Workspace, p: &Value) -> SvcResult {
    let input = req_str(p, "path")?;
    let r = resolve(w, input, Access::Write)?;
    let _gate = lock(&w.write_gate);
    if std::fs::symlink_metadata(&r.path).is_ok() {
        return Err(SvcError::exists(input));
    }
    std::fs::create_dir_all(&r.path).map_err(|e| SvcError::io("mkdir", input, &e))?;
    Ok(json!({"path": r.display}))
}

// ---- rename, delete ------------------------------------------------------------------------

/// `is` / `contains` a workspace folder → E_REFUSED with `tail` as the advice.
fn refuse_root(w: &Workspace, path: &Path, input: &str, tail: &str) -> Result<(), SvcError> {
    let what = if is_root(w, path) {
        "is"
    } else if contains_root(w, path) {
        "contains"
    } else {
        return Ok(());
    };
    let msg = format!("{input} {what} a workspace folder: {tail}");
    Err(SvcError::new("E_REFUSED", msg))
}

fn rename_in(w: &Workspace, p: &Value) -> SvcResult {
    let from_in = req_str(p, "from")?;
    let to_in = req_str(p, "to")?;
    let overwrite = opt_bool(p, "overwrite", false);
    // The root check first, on the lexical path (Access::Entry checks the parent of `from`,
    // which for a root is outside the workspace).
    let lexical = resolve(w, from_in, Access::Read)?;
    refuse_root(w, &lexical.path, from_in, "rename it on the PC")?;
    let from = resolve(w, from_in, Access::Entry)?;
    let to = resolve(w, to_in, Access::Entry)?;
    let _gate = lock(&w.write_gate);
    if std::fs::symlink_metadata(&from.path).is_err() {
        return Err(SvcError::not_found(from_in));
    }
    let result = json!({"from": from.display, "to": to.display});
    if from.display == to.display {
        return Ok(result);
    }
    let case_only = same_path(&from.path, &to.path);
    if !case_only {
        if let Ok(existing) = std::fs::symlink_metadata(&to.path) {
            if !overwrite || existing.is_dir() {
                return Err(SvcError::exists(to_in));
            }
        }
        if !to.path.parent().is_some_and(Path::is_dir) {
            let parent = to.path.parent().map(display).unwrap_or_default();
            return Err(SvcError::not_found(&parent));
        }
    }
    let renamed = std::fs::rename(&from.path, &to.path);
    renamed.map_err(|e| SvcError::io("rename", from_in, &e))?;
    Ok(result)
}

fn delete_in(w: &Workspace, p: &Value) -> SvcResult {
    let input = req_str(p, "path")?;
    let recursive = opt_bool(p, "recursive", false);
    let use_trash = opt_bool(p, "useTrash", true);
    let lexical = resolve(w, input, Access::Read)?;
    refuse_root(w, &lexical.path, input, "it cannot be deleted from here")?;
    let r = resolve(w, input, Access::Entry)?;
    let _gate = lock(&w.write_gate);
    let meta = std::fs::symlink_metadata(&r.path);
    let meta = meta.map_err(|e| SvcError::io("delete", input, &e))?;
    if meta.is_dir() && !recursive && !dir_is_empty(&r.path, input)? {
        let msg = format!("{input} is a folder that is not empty: pass recursive:true");
        return Err(SvcError::new("E_NOTEMPTY", msg));
    }
    if use_trash {
        let trashed = crate::trash::move_to_trash(&r.path);
        trashed.map_err(|reason| trash_error(input, &reason))?;
    } else {
        let removed = remove_permanently(&r.path, &meta);
        removed.map_err(|e| SvcError::io("delete", input, &e))?;
    }
    Ok(json!({"path": r.display, "trash": use_trash}))
}

fn dir_is_empty(path: &Path, input: &str) -> Result<bool, SvcError> {
    let mut entries = std::fs::read_dir(path).map_err(|e| SvcError::io("delete", input, &e))?;
    Ok(entries.next().is_none())
}

fn trash_error(input: &str, reason: &str) -> SvcError {
    let msg = format!(
        "{input} cannot be moved to the trash here ({reason}); \
         pass useTrash:false to delete it permanently"
    );
    SvcError::new("E_TRASH", msg)
}

/// A link is removed as a link (never its target); a folder with everything in it.
fn remove_permanently(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    if meta.is_symlink() {
        return remove_link(path, meta);
    }
    if meta.is_dir() {
        return std::fs::remove_dir_all(path);
    }
    std::fs::remove_file(path)
}

#[cfg(windows)]
fn remove_link(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if meta.file_type().is_symlink_dir() {
        return std::fs::remove_dir(path);
    }
    std::fs::remove_file(path)
}

#[cfg(not(windows))]
fn remove_link(path: &Path, _meta: &std::fs::Metadata) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

// ---- exact bytes (Upload/Get, Undo get) ----------------------------------------------------

/// What a file looked like when it was read: a write is refused when this changed meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub exists: bool,
    pub size: u64,
    pub mtime: Option<SystemTime>,
}

impl FileStamp {
    /// No file at the path.
    pub(crate) fn missing() -> FileStamp {
        FileStamp {
            exists: false,
            size: 0,
            mtime: None,
        }
    }

    fn of(meta: &std::fs::Metadata) -> FileStamp {
        FileStamp {
            exists: true,
            size: meta.len(),
            mtime: meta.modified().ok(),
        }
    }
}

/// The result of [`write_bytes`].
pub(crate) struct WriteInfo {
    /// sha256 (hex) of the bytes written.
    pub sha256: String,
    /// The file did not exist before (read by the tests).
    #[cfg_attr(not(test), allow(dead_code))]
    pub created: bool,
}

/// The current stamp of `path` (a missing file is `exists:false`).
pub(crate) fn stamp_of(path: &Path) -> std::io::Result<FileStamp> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(FileStamp::of(&meta)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileStamp::missing()),
        Err(e) => Err(e),
    }
}

/// Reads a regular file once: its bytes (at most `limit` + 1, so a caller sees that it is
/// longer) and the stamp from the same open handle. `None` when there is no file.
pub(crate) fn read_stamped(
    path: &Path,
    limit: u64,
) -> std::io::Result<Option<(Vec<u8>, FileStamp)>> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        let kind = std::io::ErrorKind::InvalidInput;
        return Err(std::io::Error::new(kind, "it is not a regular file"));
    }
    let stamp = FileStamp::of(&meta);
    let mut bytes = Vec::new();
    let max = limit.saturating_add(1);
    file.take(max).read_to_end(&mut bytes)?;
    Ok(Some((bytes, stamp)))
}

/// The target must still be what the caller read (inside `write_gate`).
fn check_stamp(target: &Path, shown: &str, expect: Option<FileStamp>) -> Result<(), SvcError> {
    let Some(want) = expect else {
        return Ok(());
    };
    let now = stamp_of(target).map_err(|e| SvcError::io("write", shown, &e))?;
    if now == want {
        return Ok(());
    }
    let msg = format!("{shown} was changed since it was read");
    Err(SvcError::new("E_CONFLICT", msg))
}

/// Writes exact bytes (no text check, no BOM logic): resolved as a write, under the workspace's
/// `write_gate`, refused when `expect` no longer matches the file or the path is a symbolic link,
/// parent folders created, safe save (`replace_file`). An existing file keeps its permissions; a
/// new one gets the executable bits when `mode_exec` (Unix).
pub(crate) fn write_bytes(
    w: &Workspace,
    abs: &Path,
    bytes: &[u8],
    mode_exec: bool,
    expect: Option<FileStamp>,
) -> Result<WriteInfo, SvcError> {
    let input = display(abs);
    let r = resolve(w, &input, Access::Write)?;
    let _gate = lock(&w.write_gate);
    check_stamp(&r.path, &input, expect)?;
    let link = std::fs::symlink_metadata(&r.path);
    if link.as_ref().is_ok_and(|m| m.is_symlink()) {
        let msg = format!("{input} is a symbolic link here: it was not replaced");
        return Err(SvcError::new("E_CONFLICT", msg));
    }
    let existing = existing_meta(&r.path, &input)?;
    if existing.as_ref().is_some_and(|m| m.is_dir()) {
        return Err(is_dir_error(&input));
    }
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        return Err(not_regular("write", &input));
    }
    if let Some(parent) = r.path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SvcError::io("write", &input, &e))?;
    }
    let written = replace_file(&r.path, bytes, existing.as_ref());
    written.map_err(|e| SvcError::io("write", &input, &e))?;
    if existing.is_none() && mode_exec {
        set_executable(&r.path).map_err(|e| SvcError::io("write", &input, &e))?;
    }
    Ok(WriteInfo {
        sha256: hex(&sha256(bytes)),
        created: existing.is_none(),
    })
}

/// Removes a file (never a folder): resolved as an entry, under `write_gate`, refused when
/// `expect` no longer matches. A file that is already gone is not an error.
pub(crate) fn remove_file(
    w: &Workspace,
    abs: &Path,
    expect: Option<FileStamp>,
) -> Result<(), SvcError> {
    let input = display(abs);
    let r = resolve(w, &input, Access::Entry)?;
    let _gate = lock(&w.write_gate);
    check_stamp(&r.path, &input, expect)?;
    match std::fs::symlink_metadata(&r.path) {
        Ok(meta) if meta.is_dir() => return Err(is_dir_error(&input)),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(SvcError::io("delete", &input, &e)),
    }
    let removed = std::fs::remove_file(&r.path);
    removed.map_err(|e| SvcError::io("delete", &input, &e))
}

#[cfg(unix)]
fn set_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    let mode = perms.mode();
    // Execute wherever read is allowed (as `git checkout` does for 100755).
    perms.set_mode(mode | ((mode & 0o444) >> 2));
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

// ---- shared --------------------------------------------------------------------------------

/// Sets `key` on a JSON object (no-op on anything else).
pub(crate) fn set_field(target: &mut Value, key: &str, value: Value) {
    if let Some(obj) = target.as_object_mut() {
        obj.insert(key.to_string(), value);
    }
}

/// A workspace for unit tests (no Core needed): the handlers' `*_in` functions take it directly.
#[cfg(test)]
pub(crate) fn test_workspace(roots: Vec<PathBuf>) -> Workspace {
    let dir = std::env::temp_dir().join("tp-svc-test-workspace");
    let ws = "0123456789abcdef".to_string();
    let machine = "01TESTMACHINE0000000000000".to_string();
    Workspace::new(ws, roots, "test".to_string(), machine, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tp-svc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dunce::canonicalize(&dir).unwrap()
    }

    fn setup(name: &str) -> (PathBuf, Workspace) {
        let root = temp_root(name);
        let w = test_workspace(vec![root.clone()]);
        (root, w)
    }

    /// The error code of a call that must fail.
    fn code(r: SvcResult) -> &'static str {
        match r {
            Ok(v) => panic!("expected an error, got {v}"),
            Err(e) => e.code,
        }
    }

    fn names(v: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for e in v["entries"].as_array().unwrap() {
            let kind = e["type"].as_str().unwrap();
            let name = e["name"].as_str().unwrap();
            out.push(format!("{kind}:{name}"));
        }
        out
    }

    fn bytes(root: &Path, rel: &str) -> Vec<u8> {
        std::fs::read(crate::search::join_rel(root, rel)).unwrap()
    }

    #[test]
    fn list_sorts_folders_first_then_natural_order() {
        let (root, w) = setup("fs-list");
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::create_dir(root.join("Zdir")).unwrap();
        for name in ["b.txt", "a.txt", "blob.dat", "file10", "file2"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        let listed = list_in(&w, &json!({})).unwrap();
        assert_eq!(listed["path"], display(&root));
        let expected = [
            "dir:sub",
            "dir:Zdir",
            "file:a.txt",
            "file:b.txt",
            "file:blob.dat",
            "file:file2",
            "file:file10",
        ];
        assert_eq!(names(&listed), expected);
        assert!(listed.get("truncated").is_none());
        let sub = list_in(&w, &json!({"path": "sub"})).unwrap();
        assert_eq!(sub["entries"], json!([]));
        let e = code(list_in(&w, &json!({"path": "a.txt"})));
        assert_eq!(e, "E_NOTDIR");
        let e = code(list_in(&w, &json!({"path": "nope"})));
        assert_eq!(e, "E_NOTFOUND");

        let browse = list_dirs_browse(&display(&root)).unwrap();
        assert_eq!(names(&browse), ["dir:sub", "dir:Zdir"]);
        assert_eq!(code(list_dirs_browse("relative/x")), "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_truncates_at_ten_thousand() {
        let (root, w) = setup("fs-list-cap");
        for i in 0..(LIST_CAP + 5) {
            std::fs::write(root.join(format!("f{i}")), "").unwrap();
        }
        let listed = list_in(&w, &json!({})).unwrap();
        let shown = listed["entries"].as_array().map(Vec::len);
        assert_eq!(shown, Some(LIST_CAP));
        assert_eq!(listed["truncated"], true);
        assert_eq!(listed["total"], LIST_CAP + 5);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_hash_encodings_and_cap() {
        let (root, w) = setup("fs-read");
        std::fs::write(root.join("a.js"), "let a = 1;\r\n").unwrap();
        let r = read_in(&w, &json!({"path": "a.js"})).unwrap();
        assert_eq!(r["content"], "let a = 1;\r\n");
        assert_eq!(r["hash"], hex(&sha256(b"let a = 1;\r\n")));
        assert_eq!(r["encoding"], "utf8");
        assert_eq!(r["languageId"], "javascript");
        assert_eq!(r["path"], display(&root.join("a.js")));
        assert_eq!(r["truncated"], false);
        assert_eq!(r["binary"], false);

        std::fs::write(root.join("bom.txt"), b"\xEF\xBB\xBFhi").unwrap();
        let r = read_in(&w, &json!({"path": "bom.txt"})).unwrap();
        assert_eq!(r["content"], "hi");
        assert_eq!(r["encoding"], "utf8bom");

        std::fs::write(root.join("old.txt"), b"caf\xE9").unwrap();
        let r = read_in(&w, &json!({"path": "old.txt"})).unwrap();
        assert_eq!(r["content"], "caf\u{e9}");
        assert_eq!(r["encoding"], "windows-1252");

        std::fs::write(root.join("bin.dat"), b"a\0b").unwrap();
        let r = read_in(&w, &json!({"path": "bin.dat"})).unwrap();
        assert_eq!(r["binary"], true);
        assert_eq!(r["content"], "");
        assert!(r.get("encoding").is_none());
        assert_eq!(r["hash"], hex(&sha256(b"a\0b")));

        let big = vec![b'a'; READ_CAP + 1000];
        std::fs::write(root.join("big.txt"), &big).unwrap();
        let r = read_in(&w, &json!({"path": "big.txt"})).unwrap();
        assert_eq!(r["truncated"], true);
        assert_eq!(r["content"].as_str().map(str::len), Some(READ_CAP));
        assert_eq!(r["hash"], hex(&sha256(&big)));
        assert_eq!(r["size"], big.len());

        let e = code(read_in(&w, &json!({"path": "nope.txt"})));
        assert_eq!(e, "E_NOTFOUND");
        std::fs::create_dir(root.join("d")).unwrap();
        assert_eq!(code(read_in(&w, &json!({"path": "d"}))), "E_ISDIR");
        let _ = std::fs::remove_dir_all(&root);
    }

    fn blob_bytes(r: &Value) -> Vec<u8> {
        STANDARD.decode(r["data"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn blob_parts_join_to_the_file() {
        let (root, w) = setup("fs-blob");
        let data: Vec<u8> = (0..=255u8).cycle().take(2500).collect();
        std::fs::write(root.join("p.png"), &data).unwrap();
        let st = stat_in(&w, &json!({"path": "p.png"})).unwrap();
        let mut joined: Vec<u8> = Vec::new();
        let mut ends: Vec<Option<bool>> = Vec::new();
        for offset in [0, 1000, 2000] {
            let p = json!({"path": "p.png", "offset": offset, "length": 1000});
            let r = blob_in(&w, &p).unwrap();
            assert_eq!(r["path"], display(&root.join("p.png")));
            assert_eq!(r["size"], 2500);
            assert_eq!(r["mtime"], st["mtime"]);
            assert_eq!(r["offset"], offset);
            joined.extend(blob_bytes(&r));
            ends.push(r["eof"].as_bool());
        }
        assert_eq!(joined, data);
        assert_eq!(ends, [Some(false), Some(false), Some(true)]);

        // Without offset and length: a small file at once.
        let r = blob_in(&w, &json!({"path": "p.png"})).unwrap();
        assert_eq!(r["offset"], 0);
        assert_eq!(r["eof"], true);
        assert_eq!(blob_bytes(&r), data);
        // A part that stops exactly at the end is the last one.
        let p = json!({"path": "p.png", "offset": 2400, "length": 100});
        let r = blob_in(&w, &p).unwrap();
        assert_eq!(r["eof"], true);
        assert_eq!(blob_bytes(&r).len(), 100);

        for offset in [2500, 9999, u64::MAX] {
            let p = json!({"path": "p.png", "offset": offset});
            let r = blob_in(&w, &p).unwrap();
            assert_eq!(r["data"], "");
            assert_eq!(r["size"], 2500);
            assert_eq!(r["eof"], true);
        }
        std::fs::write(root.join("empty.png"), "").unwrap();
        let r = blob_in(&w, &json!({"path": "empty.png"})).unwrap();
        assert_eq!(r["data"], "");
        assert_eq!(r["eof"], true);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn blob_errors_are_those_of_read() {
        let (root, w) = setup("fs-blob-err");
        std::fs::write(root.join("p.png"), b"a\0b").unwrap();
        std::fs::create_dir(root.join("d")).unwrap();
        for length in [0, 1_048_577] {
            let p = json!({"path": "p.png", "length": length});
            assert_eq!(code(blob_in(&w, &p)), "E_BADPARAM");
        }
        let p = json!({"path": "p.png", "offset": -1});
        assert_eq!(code(blob_in(&w, &p)), "E_BADPARAM");
        assert_eq!(code(blob_in(&w, &json!({}))), "E_BADPARAM");
        let outside = display(&root.parent().unwrap().join("outside.png"));
        for path in ["../p.png", outside.as_str()] {
            assert_eq!(code(blob_in(&w, &json!({"path": path}))), "E_OUTSIDE");
        }
        assert_eq!(code(blob_in(&w, &json!({"path": "d"}))), "E_ISDIR");
        let e = code(blob_in(&w, &json!({"path": "nope.png"})));
        assert_eq!(e, "E_NOTFOUND");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_with_base_hash() {
        let (root, w) = setup("fs-write");
        std::fs::write(root.join("a.txt"), "one").unwrap();
        let old = hex(&sha256(b"one"));

        // A matching baseHash writes and returns the new hash.
        let p = json!({"path": "a.txt", "content": "two", "baseHash": old});
        let (r, created) = write_in(&w, &p).unwrap();
        assert!(!created);
        assert_eq!(r["hash"], hex(&sha256(b"two")));
        assert_eq!(r["size"], 3);
        assert_eq!(bytes(&root, "a.txt"), b"two");

        // A stale baseHash: E_CONFLICT with the current hash, the file unchanged.
        let p = json!({"path": "a.txt", "content": "three", "baseHash": old});
        let e = write_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_CONFLICT");
        let data = e.data.unwrap();
        assert_eq!(data["hash"], hex(&sha256(b"two")));
        assert_eq!(data["exists"], true);
        assert_eq!(bytes(&root, "a.txt"), b"two");

        // A hash for a file that is gone.
        let p = json!({"path": "gone.txt", "content": "x", "baseHash": old});
        let e = write_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_CONFLICT");
        let gone = json!({"hash": null, "mtime": 0, "exists": false});
        assert_eq!(e.data.unwrap(), gone);

        // null = create only.
        let p = json!({"path": "a.txt", "content": "x", "baseHash": null});
        let e = write_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_CONFLICT");
        assert!(e.message.contains("already exists"));
        let p = json!({"path": "new/deep/b.txt", "content": "b", "baseHash": null});
        let (_, created) = write_in(&w, &p).unwrap();
        assert!(created);
        assert_eq!(bytes(&root, "new/deep/b.txt"), b"b");

        let p = json!({"path": "..", "content": "x"});
        assert_eq!(write_in(&w, &p).unwrap_err().code, "E_OUTSIDE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn write_keeps_the_bom_and_refuses_legacy_files() {
        let (root, w) = setup("fs-write-enc");
        std::fs::write(root.join("bom.txt"), b"\xEF\xBB\xBFold").unwrap();
        write_in(&w, &json!({"path": "bom.txt", "content": "new"})).unwrap();
        assert_eq!(bytes(&root, "bom.txt"), b"\xEF\xBB\xBFnew");
        // No safe-save temp file is left behind.
        let listed = list_in(&w, &json!({})).unwrap();
        assert_eq!(names(&listed), ["file:bom.txt"]);

        let legacy = b"caf\xE9";
        std::fs::write(root.join("old.txt"), legacy).unwrap();
        let p = json!({"path": "old.txt", "content": "x"});
        let e = write_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_NOTTEXT");
        assert!(e.message.contains("not UTF-8"));
        assert_eq!(bytes(&root, "old.txt"), legacy);

        std::fs::write(root.join("bin.dat"), b"a\0b").unwrap();
        let p = json!({"path": "bin.dat", "content": "x"});
        assert_eq!(write_in(&w, &p).unwrap_err().code, "E_NOTTEXT");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_linked_file_is_written_in_place() {
        let (root, w) = setup("fs-hardlink");
        std::fs::write(root.join("a.txt"), "one").unwrap();
        std::fs::hard_link(root.join("a.txt"), root.join("b.txt")).unwrap();
        write_in(&w, &json!({"path": "a.txt", "content": "two"})).unwrap();
        assert_eq!(bytes(&root, "b.txt"), b"two");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_is_refused_instead_of_blocking() {
        let (root, w) = setup("fs-fifo");
        let fifo = root.join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&fifo).status();
        if made.is_ok_and(|s| s.success()) {
            assert_eq!(code(read_in(&w, &json!({"path": "pipe"}))), "E_IO");
            assert_eq!(code(blob_in(&w, &json!({"path": "pipe"}))), "E_IO");
            let p = json!({"path": "pipe", "content": "x"});
            assert_eq!(write_in(&w, &p).unwrap_err().code, "E_IO");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stat_and_mkdir() {
        let (root, w) = setup("fs-stat");
        std::fs::write(root.join("a.txt"), "abcdef").unwrap();
        let st = stat_in(&w, &json!({"path": "a.txt"})).unwrap();
        assert_eq!(st["exists"], true);
        assert_eq!(st["type"], "file");
        assert_eq!(st["size"], 6);
        assert_eq!(st["readonly"], false);
        assert!(st["mtime"].as_u64().unwrap_or(0) > 0);
        let missing = stat_in(&w, &json!({"path": "nope.txt"})).unwrap();
        let shown = display(&root.join("nope.txt"));
        assert_eq!(missing, json!({"path": shown, "exists": false}));
        assert_eq!(code(stat_in(&w, &json!({}))), "E_BADPARAM");

        let p = json!({"path": "made/inner"});
        let made = mkdir_in(&w, &p).unwrap();
        assert_eq!(made["path"], display(&root.join("made").join("inner")));
        assert!(root.join("made").join("inner").is_dir());
        assert_eq!(code(mkdir_in(&w, &p)), "E_EXISTS");
        let p = json!({"path": "a.txt"});
        assert_eq!(code(mkdir_in(&w, &p)), "E_EXISTS");
        let st = stat_in(&w, &json!({"path": "made"})).unwrap();
        assert_eq!(st["type"], "dir");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rename_rules() {
        let (root, w) = setup("fs-rename");
        std::fs::write(root.join("r1.txt"), "one").unwrap();
        let p = json!({"from": "r1.txt", "to": "r2.txt"});
        let r = rename_in(&w, &p).unwrap();
        assert_eq!(r["to"], display(&root.join("r2.txt")));
        assert_eq!(bytes(&root, "r2.txt"), b"one");

        // Case only.
        let p = json!({"from": "r2.txt", "to": "R2.txt"});
        rename_in(&w, &p).unwrap();
        let listed = list_in(&w, &json!({})).unwrap();
        assert_eq!(names(&listed), ["file:R2.txt"]);

        std::fs::write(root.join("o.txt"), "old").unwrap();
        let p = json!({"from": "R2.txt", "to": "o.txt"});
        assert_eq!(code(rename_in(&w, &p)), "E_EXISTS");
        let p = json!({"from": "R2.txt", "to": "o.txt", "overwrite": true});
        rename_in(&w, &p).unwrap();
        assert_eq!(bytes(&root, "o.txt"), b"one");

        let p = json!({"from": "ghost.txt", "to": "g2.txt"});
        assert_eq!(code(rename_in(&w, &p)), "E_NOTFOUND");
        let p = json!({"from": "o.txt", "to": "no/such/dir/o.txt"});
        assert_eq!(code(rename_in(&w, &p)), "E_NOTFOUND");
        let p = json!({"from": display(&root), "to": "elsewhere"});
        let e = rename_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.contains("is a workspace folder"));
        let p = json!({"from": "o.txt"});
        assert_eq!(code(rename_in(&w, &p)), "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn delete_refusals_and_permanent_delete() {
        let root = temp_root("fs-delete");
        let inner = root.join("x").join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        let w = test_workspace(vec![root.clone(), inner]);

        let p = json!({"path": display(&root)});
        let e = delete_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.contains("is a workspace folder"));
        let p = json!({"path": "x", "recursive": true});
        let e = delete_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_REFUSED");
        assert!(e.message.contains("contains a workspace folder"));

        std::fs::create_dir_all(root.join("full").join("deep")).unwrap();
        std::fs::write(root.join("full").join("deep").join("f.txt"), "x").unwrap();
        let p = json!({"path": "full", "useTrash": false});
        let e = delete_in(&w, &p).unwrap_err();
        assert_eq!(e.code, "E_NOTEMPTY");
        assert!(e.message.contains("not empty: pass recursive:true"));
        let p = json!({"path": "full", "recursive": true, "useTrash": false});
        let r = delete_in(&w, &p).unwrap();
        assert_eq!(r["trash"], false);
        assert!(!root.join("full").exists());

        std::fs::create_dir(root.join("empty")).unwrap();
        let p = json!({"path": "empty", "useTrash": false});
        delete_in(&w, &p).unwrap();
        assert!(!root.join("empty").exists());
        std::fs::write(root.join("f.txt"), "x").unwrap();
        let p = json!({"path": "f.txt", "useTrash": false});
        delete_in(&w, &p).unwrap();
        assert!(!root.join("f.txt").exists());

        let p = json!({"path": "gone.txt", "useTrash": false});
        assert_eq!(code(delete_in(&w, &p)), "E_NOTFOUND");
        assert_eq!(code(delete_in(&w, &json!({}))), "E_BADPARAM");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn delete_moves_to_the_trash() {
        let (root, w) = setup("fs-trash");
        std::fs::write(root.join("del.txt"), "x").unwrap();
        let r = delete_in(&w, &json!({"path": "del.txt"})).unwrap();
        assert_eq!(r["trash"], true);
        assert!(!root.join("del.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_bytes_with_a_stamp_check() {
        let (root, w) = setup("fs-bytes");
        let file = root.join("deep").join("x.bin");
        let info = write_bytes(&w, &file, b"a\r\nb\0", false, None).unwrap();
        assert!(info.created);
        assert_eq!(info.sha256, hex(&sha256(b"a\r\nb\0")));
        assert_eq!(bytes(&root, "deep/x.bin"), b"a\r\nb\0");
        let (read, stamp) = read_stamped(&file, 100).unwrap().unwrap();
        assert_eq!(read, b"a\r\nb\0");
        assert_eq!(stamp, stamp_of(&file).unwrap());
        let nope = root.join("nope");
        assert!(read_stamped(&nope, 10).unwrap().is_none());
        assert_eq!(stamp_of(&nope).unwrap(), FileStamp::missing());
        let (cut, _) = read_stamped(&file, 2).unwrap().unwrap();
        assert_eq!(cut.len(), 3, "limit + 1 bytes: it is longer");

        // Changed after the read: refused, untouched.
        std::fs::write(&file, b"edited meanwhile").unwrap();
        let res = write_bytes(&w, &file, b"new", false, Some(stamp));
        let e = res.err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        assert_eq!(bytes(&root, "deep/x.bin"), b"edited meanwhile");
        let e = remove_file(&w, &file, Some(stamp)).err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        let now = stamp_of(&file).unwrap();
        let info = write_bytes(&w, &file, b"new", false, Some(now)).unwrap();
        assert!(!info.created);
        // A create-only stamp refuses a file that appeared.
        let e = write_bytes(&w, &file, b"x", false, Some(FileStamp::missing()));
        assert_eq!(e.err().unwrap().code, "E_CONFLICT");
        remove_file(&w, &file, Some(stamp_of(&file).unwrap())).unwrap();
        assert!(!file.exists());
        remove_file(&w, &file, None).unwrap();
        let outside = root.parent().unwrap().join("outside.bin");
        let res = write_bytes(&w, &outside, b"x", false, None);
        assert_eq!(res.err().unwrap().code, "E_OUTSIDE");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn exact_bytes_set_the_exec_bit_of_new_files_only() {
        use std::os::unix::fs::PermissionsExt;
        let (root, w) = setup("fs-bytes-exec");
        let file = root.join("run.sh");
        write_bytes(&w, &file, b"#!/bin/sh\n", true, None).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_ne!(mode & 0o111, 0);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        write_bytes(&w, &file, b"#!/bin/sh\necho\n", true, None).unwrap();
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644, "an existing file keeps its mode");
        let link = root.join("link.sh");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let e = write_bytes(&w, &link, b"x", false, None).err().unwrap();
        assert_eq!(e.code, "E_CONFLICT");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn exact_writes_serialise_with_fs_write() {
        let (root, w) = setup("fs-bytes-gate");
        let w = std::sync::Arc::new(w);
        let file = root.join("g.txt");
        let gate = lock(&w.write_gate);
        let other = std::sync::Arc::clone(&w);
        let target = file.clone();
        let handle = std::thread::spawn(move || {
            write_bytes(&other, &target, b"from get", false, None).unwrap();
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!file.exists(), "the write waits for write_gate");
        drop(gate);
        handle.join().unwrap();
        assert_eq!(bytes(&root, "g.txt"), b"from get");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn roots_start_with_home() {
        let listed = root_list();
        if let Some(home) = home_dir() {
            let first = listed.first().unwrap();
            assert_eq!(first["path"], display(&home));
            assert_eq!(first["kind"], "home");
        }
        assert!(listed.iter().any(|r| r["kind"] != "home"));
    }
}
