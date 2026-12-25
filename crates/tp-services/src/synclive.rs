//! The live path (M4 §7.4–7.5): "Get directly from an online PC". The PC that has the changes
//! (A) answers `sync.export` with pages of a sealed pack (records + objects, ciphertext only);
//! the window on B passes each page to its own `sync.import`, which checks, stores and finally
//! materialises a `live` stream. Records are sealed for `dev = "live:" + nonce`, `dseq 0`, where
//! the nonce is drawn fresh by B for each export (RV2): a recorded page cannot be replayed.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::error::{SvcError, SvcResult};
use crate::params::{opt_str, req_str, req_str_array};
use crate::svccore::{Caller, Core};
use crate::syncfmt::{
    apply_record, open_record, pack_records, plan_blob, seal_chunk, seal_record, valid_machine,
    validate_body, BlobPlan, Body, FileEntry, Incoming, RelayLine, Sealed, LIVE_CHUNK,
};
use crate::synckey::SyncKey;
use crate::syncstore::{self, StreamState};
use crate::util::{atomic_write, hex, is_lower_hex, lock, now_ms, random_bytes};

/// An export pack is kept this long after its last page; an unfinished import as well.
const KEEP: Duration = Duration::from_secs(300);
/// The sealed objects of one export may not exceed this (ciphertext).
const TOTAL_MAX: u64 = 64 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
/// Unfinished imports kept at once (each holds its decrypted records).
const IMPORTS_MAX: usize = 8;

/// The export being served and the imports being received.
pub(crate) struct LiveState {
    /// An export is being built (one at a time).
    building: bool,
    export: Option<ExportPack>,
    /// By export id.
    imports: HashMap<String, Importing>,
}

impl LiveState {
    pub(crate) fn new() -> LiveState {
        LiveState {
            building: false,
            export: None,
            imports: HashMap::new(),
        }
    }
}

/// A pack written to `<data>/sync/tmp/export-<id>/` (one file per object).
struct ExportPack {
    id: String,
    tags: Vec<String>,
    branch: Option<String>,
    nonce: String,
    dir: PathBuf,
    /// Page 0 carries them: `{dev, dseq, tags, objs, body}`.
    records: Vec<Value>,
    /// The object ids of each page.
    pages: Vec<Vec<String>>,
    kid: String,
    from: Value,
    touched: Instant,
}

/// An import whose first page arrived.
struct Importing {
    nonce: String,
    records: Vec<Incoming>,
    /// Every object id the records list (only those are accepted).
    objs: HashSet<String>,
    files: usize,
    touched: Instant,
}

/// One repository's pack before sealing (from `syncup::export_pack`).
struct LivePack {
    tags: Vec<String>,
    records: Vec<Body>,
    /// (o, raw bytes): a blob oid or `bundle:<hex>`.
    blobs: Vec<(String, Vec<u8>)>,
}

/// What `sync.export` was asked for.
struct ExportReq {
    tags: Vec<String>,
    kid: String,
    nonce: String,
    branch: Option<String>,
    cursor: Option<String>,
}

fn is_hex_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(is_lower_hex)
}

fn expired() -> SvcError {
    let message = "the direct transfer expired: try Get directly again";
    SvcError::new("E_SYNC_EXPIRED", message)
}

fn damaged(why: &str) -> SvcError {
    let message = format!("the direct transfer was damaged ({why}): try Get directly again");
    SvcError::new("E_SYNC_DAMAGED", message)
}

fn this_name(core: &Core) -> String {
    let host = core.engine_host();
    if host.is_empty() {
        return "this computer".to_string();
    }
    host
}

impl ExportReq {
    fn parse(p: &Value) -> Result<ExportReq, SvcError> {
        let tags = req_str_array(p, "tags", 2)?;
        if tags.is_empty() || !tags.iter().all(|t| is_hex_len(t, 32)) {
            return Err(SvcError::bad_param("tags"));
        }
        let kid = req_str(p, "kid")?;
        let nonce = req_str(p, "nonce")?;
        if !is_hex_len(nonce, 32) {
            return Err(SvcError::bad_param("nonce"));
        }
        let branch = opt_str(p, "branch")?.filter(|b| !b.is_empty());
        let cursor = opt_str(p, "cursor")?.filter(|c| !c.is_empty());
        Ok(ExportReq {
            tags,
            kid: kid.to_string(),
            nonce: nonce.to_string(),
            branch: branch.map(str::to_string),
            cursor: cursor.map(str::to_string),
        })
    }
}

// ---- export (on A) ------------------------------------------------------------------------------

/// `sync.export {tags, kid, nonce, branch?, cursor?}` → `ExportPage`. No `ws`: the caller is
/// another PC; the answer is ciphertext only.
pub(crate) fn export(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let req = ExportReq::parse(p)?;
    let key = syncstore::key(core)?;
    if req.kid != key.kid_hex() {
        let message = format!("{} uses a different sync key", this_name(core));
        let data = json!({"kid": key.kid_hex()});
        return Err(SvcError::new("E_SYNC_KEY", message).with_data(data));
    }
    if let Some(cursor) = &req.cursor {
        let Some((id, n)) = parse_cursor(cursor) else {
            return Err(SvcError::bad_param("cursor"));
        };
        return serve(core, &id, n, &req.nonce);
    }
    if let Some(id) = cached(core, &req) {
        return serve(core, &id, 0, &req.nonce);
    }
    let building = Building::start(core)?;
    let packs = collect(core, &req.tags, req.branch.as_deref())?;
    let id = build(core, &key, &req, packs)?;
    drop(building);
    serve(core, &id, 0, &req.nonce)
}

/// `"<export>:<n>"`.
fn parse_cursor(cursor: &str) -> Option<(String, usize)> {
    let (id, n) = cursor.split_once(':')?;
    if !is_hex_len(id, 16) {
        return None;
    }
    let n = n.parse::<usize>().ok()?;
    Some((id.to_string(), n))
}

/// The current pack when it was built for the same (tags, branch, nonce).
fn cached(core: &Core, req: &ExportReq) -> Option<String> {
    let live = lock(&core.sync.live);
    let e = live.export.as_ref()?;
    let same = e.tags == req.tags && e.branch == req.branch && e.nonce == req.nonce;
    same.then(|| e.id.clone())
}

/// One export is built at a time; the flag drops with the guard.
struct Building<'a> {
    core: &'a Core,
}

impl<'a> Building<'a> {
    fn start(core: &'a Core) -> Result<Building<'a>, SvcError> {
        let mut live = lock(&core.sync.live);
        if live.building {
            let message = "another direct transfer is being prepared: try again in a moment";
            return Err(SvcError::new("E_BUSY", message));
        }
        live.building = true;
        Ok(Building { core })
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        lock(&self.core.sync.live).building = false;
    }
}

/// §7.4 step 2–3: the packs of every matching worktree (known repositories and the repositories
/// of loaded workspaces), filtered by branch (exact match first, else all).
fn collect(
    core: &Arc<Core>,
    tags: &[String],
    branch: Option<&str>,
) -> Result<Vec<LivePack>, SvcError> {
    let mut places: Vec<(String, PathBuf)> = Vec::new();
    for entry in syncstore::repos_matching(core, tags) {
        places.push((entry.ws, PathBuf::from(entry.top)));
    }
    for w in core.loaded() {
        for root in &w.roots {
            places.push((w.ws.clone(), root.clone()));
        }
    }
    let mut refs = Vec::new();
    let mut wts: HashSet<String> = HashSet::new();
    for (ws, top) in places {
        let Ok(w) = core.workspace_by_id(&ws) else {
            continue;
        };
        let crate::git::RepoProbe::Repo(loc) = crate::git::repo_loc(&top) else {
            continue;
        };
        let Ok(r) = crate::syncgit::repo_ref(core, &w, &loc) else {
            continue;
        };
        if !r.tags.iter().any(|t| tags.contains(t)) || !wts.insert(r.wt.clone()) {
            continue;
        }
        refs.push(r);
    }
    if refs.is_empty() {
        let message = format!("no matching repository is open on {}", this_name(core));
        return Err(SvcError::new("E_NOREPO", message));
    }
    if let Some(b) = branch {
        if refs.iter().any(|r| r.branch.as_deref() == Some(b)) {
            refs.retain(|r| r.branch.as_deref() == Some(b));
        }
    }
    let mut out = Vec::with_capacity(refs.len());
    for r in &refs {
        let pack = crate::syncup::export_pack(core, r, branch)?;
        let blobs = pack.blobs.into_iter().map(|b| (b.o, b.bytes)).collect();
        out.push(LivePack {
            tags: pack.tags,
            records: pack.records,
            blobs,
        });
    }
    Ok(out)
}

/// Seals the packs into a new export (the previous one is deleted) and returns its id.
fn build(
    core: &Core,
    key: &SyncKey,
    req: &ExportReq,
    packs: Vec<LivePack>,
) -> Result<String, SvcError> {
    let id = hex(&random_bytes::<8>().map_err(|e| SvcError::new("E_IO", e))?);
    let old = lock(&core.sync.live).export.take();
    if let Some(old) = old {
        let _ = std::fs::remove_dir_all(&old.dir);
    }
    let from = json!({"machineId": core.machine_id()?, "name": this_name(core)});
    syncstore::ensure_loaded(core);
    let tmp = syncstore::sync_dir(core).join("tmp");
    let dir = tmp.join(format!("export-{id}"));
    let dev = format!("live:{}", req.nonce);
    let sealed = match seal_packs(key, &dev, packs, &dir, TOTAL_MAX) {
        Ok(sealed) => sealed,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(e);
        }
    };
    let limit = core.sync.page_limit.load(Ordering::Relaxed);
    let pages = paginate(&sealed.records, &sealed.objects, limit);
    let records = sealed
        .records
        .iter()
        .map(|r| json!({"dev": dev, "dseq": 0, "tags": r.tags, "objs": r.objs, "body": r.body}))
        .collect();
    let pack = ExportPack {
        id: id.clone(),
        tags: req.tags.clone(),
        branch: req.branch.clone(),
        nonce: req.nonce.clone(),
        dir,
        records,
        pages,
        kid: key.kid_hex(),
        from,
        touched: Instant::now(),
    };
    lock(&core.sync.live).export = Some(pack);
    let count = sealed.objects.len();
    core.log(&format!(
        "sync: prepared a direct transfer ({count} objects)"
    ));
    Ok(id)
}

/// The sealed records and the (id, size) of every object written.
struct SealedPack {
    records: Vec<Sealed>,
    objects: Vec<(String, u64)>,
}

/// §7.4 step 4: objects sealed with C = 1 047 552 and written to `dir`; the records' entries are
/// pointed at them; `set` records with scope "" (+ bundles) sealed for `dev`, dseq 0. The
/// objects may not exceed `cap` bytes in all.
fn seal_packs(
    key: &SyncKey,
    dev: &str,
    packs: Vec<LivePack>,
    dir: &Path,
    cap: u64,
) -> Result<SealedPack, SvcError> {
    let mut records = Vec::new();
    let mut sink = Sink {
        dir,
        cap,
        total: 0,
        written: HashSet::new(),
        objects: Vec::new(),
    };
    for pack in packs {
        let mut plans: HashMap<String, BlobPlan> = HashMap::new();
        for (o, bytes) in &pack.blobs {
            let plan = plan_blob(key, o, bytes.len() as u64, LIVE_CHUNK);
            seal_blob(key, &plan, bytes, &mut sink)?;
            plans.insert(o.clone(), plan);
        }
        let mut files: Vec<FileEntry> = Vec::new();
        let mut base: Option<Body> = None;
        let mut bundles: Vec<Body> = Vec::new();
        for mut body in pack.records {
            point_at(&mut body, &plans);
            if body.kind == "bundle" {
                bundles.push(body);
                continue;
            }
            files.append(&mut body.files);
            if base.is_none() {
                base = Some(body);
            }
        }
        let sealing = |e: String| {
            let message = format!("could not seal the transfer: {e}");
            SvcError::new("E_IO", message)
        };
        if let Some(mut base) = base {
            base.kind = "set".to_string();
            base.set = None;
            base.paths = Vec::new();
            base.commits = None;
            let tags = &pack.tags;
            let sealed = pack_records(key, dev, 0, tags, &base, files, "set").map_err(sealing)?;
            records.extend(sealed);
        }
        for body in &bundles {
            let sealed = seal_record(key, dev, 0, &pack.tags, body).map_err(sealing)?;
            records.push(sealed);
        }
    }
    Ok(SealedPack {
        records,
        objects: sink.objects,
    })
}

/// Where sealed objects go, and how much was written.
struct Sink<'a> {
    dir: &'a Path,
    cap: u64,
    total: u64,
    /// Each object is written once per export.
    written: HashSet<String>,
    objects: Vec<(String, u64)>,
}

/// Seals the chunks of one blob and counts the cap.
fn seal_blob(
    key: &SyncKey,
    plan: &BlobPlan,
    bytes: &[u8],
    sink: &mut Sink<'_>,
) -> Result<(), SvcError> {
    let c = usize::try_from(plan.chunk).unwrap_or(usize::MAX);
    for (i, id) in plan.ids.iter().enumerate() {
        if !sink.written.insert(id.clone()) {
            continue;
        }
        let start = i.saturating_mul(c).min(bytes.len());
        let end = start.saturating_add(c).min(bytes.len());
        let raw = bytes.get(start..end).unwrap_or_default();
        let n = u32::try_from(i).map_err(|_| SvcError::bad_param("blob"))?;
        let obj = seal_chunk(key, plan, n, raw).map_err(|e| SvcError::new("E_IO", e))?;
        sink.total = sink.total.saturating_add(obj.len() as u64);
        if sink.total > sink.cap {
            let mb = sink.total.div_ceil(MIB);
            let message = format!("too much to send directly ({mb} MB): use Upload");
            return Err(SvcError::new("E_TOOBIG", message));
        }
        let path = sink.dir.join(id);
        if let Err(e) = atomic_write(&path, &obj) {
            return Err(SvcError::io("write", &crate::util::display(&path), &e));
        }
        sink.objects.push((id.clone(), obj.len() as u64));
    }
    Ok(())
}

/// Points the entries and the bundle of `body` at the objects sealed for this export (the live
/// chunk size), whatever the pack builder put there.
fn point_at(body: &mut Body, plans: &HashMap<String, BlobPlan>) {
    for f in &mut body.files {
        if let Some(plan) = f.oid.as_ref().and_then(|o| plans.get(o)) {
            f.chunk = Some(LIVE_CHUNK);
            f.objs = Some(plan.ids.clone());
        }
        if let Some(b) = &mut f.base {
            match plans.get(&b.oid) {
                Some(plan) => {
                    b.objs = Some(plan.ids.clone());
                    f.chunk = Some(LIVE_CHUNK);
                }
                None => b.objs = None,
            }
        }
    }
    if let Some(c) = &mut body.commits {
        if let Some(plan) = plans.get(&c.id) {
            c.chunk = LIVE_CHUNK;
            c.objs = plan.ids.clone();
        }
    }
}

/// The base64 size of `n` bytes.
fn b64_len(n: u64) -> u64 {
    n.div_ceil(3) * 4
}

/// Pages of at most `limit` base64 bytes (records on page 0); every page holds at least one
/// object, so a tiny limit still makes progress.
fn paginate(records: &[Sealed], objects: &[(String, u64)], limit: u64) -> Vec<Vec<String>> {
    let mut pages: Vec<Vec<String>> = vec![Vec::new()];
    let mut size: u64 = records
        .iter()
        .map(|r| r.body.len() as u64 + 67 * r.objs.len() as u64 + 120)
        .sum();
    for (id, len) in objects {
        let cost = b64_len(*len) + 70;
        if size > 0 && size.saturating_add(cost) > limit {
            pages.push(Vec::new());
            size = 0;
        }
        if let Some(page) = pages.last_mut() {
            page.push(id.clone());
        }
        size = size.saturating_add(cost);
    }
    pages
}

/// Page `n` of export `id` (records on page 0 only).
fn serve(core: &Core, id: &str, n: usize, nonce: &str) -> SvcResult {
    let (dir, ids, records, count, kid, from) = {
        let mut live = lock(&core.sync.live);
        let Some(e) = live.export.as_mut().filter(|e| e.id == id) else {
            return Err(expired());
        };
        if e.nonce != nonce {
            return Err(SvcError::bad_param("nonce"));
        }
        let Some(ids) = e.pages.get(n) else {
            return Err(SvcError::bad_param("cursor"));
        };
        let ids = ids.clone();
        e.touched = Instant::now();
        let records = if n == 0 {
            e.records.clone()
        } else {
            Vec::new()
        };
        let (dir, kid, from) = (e.dir.clone(), e.kid.clone(), e.from.clone());
        let count = e.pages.len();
        (dir, ids, records, count, kid, from)
    };
    let mut objects = Map::new();
    for obj in ids {
        let Ok(bytes) = std::fs::read(dir.join(&obj)) else {
            return Err(expired());
        };
        objects.insert(obj, Value::from(STANDARD.encode(bytes)));
    }
    let next = if n + 1 < count {
        Value::from(format!("{id}:{}", n + 1))
    } else {
        Value::Null
    };
    Ok(
        json!({"v": 1, "kid": kid, "from": from, "export": id, "nonce": nonce,
              "records": records, "objects": objects, "next": next}),
    )
}

/// Called every second by the sync timer: drops packs and imports idle for 5 minutes.
pub(crate) fn cleanup(core: &Core) {
    let old = {
        let mut live = lock(&core.sync.live);
        live.imports.retain(|_, i| i.touched.elapsed() < KEEP);
        let export = live.export.as_ref();
        let idle = export.is_some_and(|e| e.touched.elapsed() >= KEEP);
        if idle {
            live.export.take()
        } else {
            None
        }
    };
    if let Some(old) = old {
        let _ = std::fs::remove_dir_all(&old.dir);
    }
}

// ---- import (on B) --------------------------------------------------------------------------

#[derive(Deserialize)]
struct PageFrom {
    #[serde(rename = "machineId")]
    machine_id: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct Page {
    v: u32,
    kid: String,
    from: PageFrom,
    export: String,
    nonce: String,
    #[serde(default)]
    records: Vec<RelayLine>,
    #[serde(default)]
    objects: BTreeMap<String, String>,
    next: Option<String>,
}

/// `sync.import {ws, page, nonce}` → `{stream, files, done}`.
pub(crate) fn import(core: &Arc<Core>, p: &Value, _caller: &Caller) -> SvcResult {
    let w = core.workspace(p)?;
    let nonce = req_str(p, "nonce")?;
    if !is_hex_len(nonce, 32) {
        return Err(SvcError::bad_param("nonce"));
    }
    let Some(raw) = p.get("page") else {
        return Err(SvcError::bad_param("page"));
    };
    let Ok(page) = serde_json::from_value::<Page>(raw.clone()) else {
        return Err(damaged("not a transfer page"));
    };
    let key = syncstore::key(core)?;
    let result = import_page(core, &key, page, nonce)?;
    if result.get("done").and_then(Value::as_bool) == Some(true) {
        syncstore::emit_changed(core, &w.ws, "incoming");
    }
    Ok(result)
}

/// §7.5 for one page.
fn import_page(core: &Core, key: &SyncKey, page: Page, nonce: &str) -> SvcResult {
    if page.v != 1 {
        return Err(damaged("made by a newer TermPocket"));
    }
    if page.kid != key.kid_hex() {
        let name = crate::syncfmt::clean_text(&page.from.name, 64);
        let message = format!("{name} uses a different sync key");
        let data = json!({"kid": page.kid});
        return Err(SvcError::new("E_SYNC_KEY", message).with_data(data));
    }
    if !valid_machine(&page.from.machine_id) || !is_hex_len(&page.export, 16) {
        return Err(damaged("invalid sender"));
    }
    if page.nonce != nonce {
        return Err(damaged("it answered another request"));
    }
    if !page.records.is_empty() {
        let started = open_records(key, &page.records, nonce)?;
        let mut live = lock(&core.sync.live);
        // A bounded number of unfinished imports: the oldest one gives way.
        let full = live.imports.len() >= IMPORTS_MAX;
        if full && !live.imports.contains_key(&page.export) {
            let oldest = live.imports.iter().min_by_key(|(_, i)| i.touched);
            let oldest = oldest.map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                live.imports.remove(&id);
            }
        }
        live.imports.insert(page.export.clone(), started);
    }
    let allowed = {
        let mut live = lock(&core.sync.live);
        let Some(i) = live.imports.get_mut(&page.export) else {
            return Err(damaged("its first page is missing"));
        };
        if i.nonce != nonce {
            return Err(damaged("it answered another request"));
        }
        i.touched = Instant::now();
        let foreign = page.objects.keys().any(|id| !i.objs.contains(id));
        if foreign {
            return Err(damaged("an object it sent is not listed"));
        }
        i.files
    };
    for (id, b64) in &page.objects {
        let Ok(bytes) = STANDARD.decode(b64) else {
            return Err(damaged("an object is not base64"));
        };
        syncstore::cache_object(core, id, &bytes)?;
    }
    if page.next.is_some() {
        return Ok(json!({"stream": null, "files": allowed, "done": false}));
    }
    let Some(done) = lock(&core.sync.live).imports.remove(&page.export) else {
        return Err(damaged("its first page is missing"));
    };
    let stream = finish(core, done);
    Ok(json!({"stream": stream, "files": allowed, "done": true}))
}

/// Page 0: decrypts and checks the records (AAD with `dev:"live:" + nonce`, dseq 0).
fn open_records(key: &SyncKey, lines: &[RelayLine], nonce: &str) -> Result<Importing, SvcError> {
    let dev = format!("live:{nonce}");
    let mut records = Vec::with_capacity(lines.len());
    let mut objs = HashSet::new();
    let mut files = 0;
    for line in lines {
        if line.dev != dev || line.dseq != 0 || line.tags.is_empty() || line.tags.len() > 2 {
            return Err(damaged("a record does not belong to this request"));
        }
        let mut body = match open_record(key, line) {
            Ok(body) => body,
            Err(e) if e.code == "E_SYNC_KEY" => return Err(e),
            Err(_) => return Err(damaged("a record could not be opened")),
        };
        if let Err(why) = validate_body(&mut body, &line.objs) {
            return Err(damaged(&format!("a record was {why}")));
        }
        files += body.files.len();
        objs.extend(line.objs.iter().cloned());
        records.push(Incoming {
            dev: dev.clone(),
            dseq: 0,
            tags: line.tags.clone(),
            body,
        });
    }
    Ok(Importing {
        nonce: nonce.to_string(),
        records,
        objs,
        files,
        touched: Instant::now(),
    })
}

/// The last page: the live streams replace the ones with the same id; objects that did not
/// arrive are listed in `missing` (those files show as expired).
fn finish(core: &Core, done: Importing) -> Option<String> {
    let now = now_ms();
    let mut streams: BTreeMap<String, StreamState> = BTreeMap::new();
    let mut pending = BTreeMap::new();
    let mut first = None;
    for rec in done.records {
        let changed = apply_record(&mut streams, &mut pending, rec, "live", now);
        if first.is_none() {
            first = changed;
        }
    }
    for st in streams.values_mut() {
        let wanted = syncstore::stream_objs(st);
        let absent = |id: &String| !syncstore::has_object(core, id);
        st.missing = wanted.into_iter().filter(absent).collect();
        if !st.missing.is_empty() {
            st.warning = Some("some files were not received: try Get directly again".to_string());
        }
    }
    let count = streams.len();
    syncstore::put_streams(core, streams);
    core.log(&format!(
        "sync: received a direct transfer ({count} streams)"
    ));
    first
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svccore::test_core;
    use crate::syncfmt::{RepoInfo, StreamInfo};
    use crate::synckey::test_key;

    const ROOT: &str = "d70bb4348da240ef48f3c0c3697b9a99";
    const N1: &str = "0123456789abcdef0123456789abcdef";
    const N2: &str = "fedcba9876543210fedcba9876543210";

    fn entry(path: &str, oid: &str, size: u64) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            op: "put".to_string(),
            orig: None,
            mode: Some("100644".to_string()),
            oid: Some(oid.to_string()),
            size: Some(size),
            chunk: Some(65_536),
            objs: Some(Vec::new()),
            base: None,
            prev: None,
        }
    }

    /// Three files of 40 KiB (one object each) in one set record.
    fn sample() -> LivePack {
        let mut files = Vec::new();
        let mut blobs = Vec::new();
        for (i, c) in ["a", "b", "c"].iter().enumerate() {
            let oid = c.repeat(40);
            // Incompressible bytes (xorshift), so every object is about 41 KB.
            let mut x: u32 = 0x9e37_79b9 ^ (i as u32 + 1);
            let bytes: Vec<u8> = (0..40_960)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    (x >> 24) as u8
                })
                .collect();
            files.push(entry(&format!("src/{c}.txt"), &oid, bytes.len() as u64));
            blobs.push((oid, bytes));
        }
        let body = Body {
            v: 1,
            kind: "set".to_string(),
            at: 5,
            stream: StreamInfo {
                machine: "01JF0000000000000000000000".to_string(),
                name: "DESKTOP-PC".to_string(),
                wt: "8137a7268401bf52".to_string(),
                branch: "main".to_string(),
                ..StreamInfo::default()
            },
            repo: RepoInfo {
                hash: "sha1".to_string(),
            },
            files,
            ..Body::default()
        };
        LivePack {
            tags: vec![ROOT.to_string()],
            records: vec![body],
            blobs,
        }
    }

    fn req(nonce: &str) -> ExportReq {
        ExportReq {
            tags: vec![ROOT.to_string()],
            kid: test_key().kid_hex(),
            nonce: nonce.to_string(),
            branch: None,
            cursor: None,
        }
    }

    fn pages(core: &Core, id: &str, nonce: &str) -> Vec<Value> {
        let mut out = vec![serve(core, id, 0, nonce).unwrap()];
        while let Some(next) = out.last().unwrap()["next"].as_str() {
            let (id, n) = parse_cursor(next).unwrap();
            out.push(serve(core, &id, n, nonce).unwrap());
        }
        out
    }

    fn page(v: &Value) -> Page {
        serde_json::from_value(v.clone()).unwrap()
    }

    #[test]
    fn export_pages_are_reassembled() {
        let (a, base_a) = test_core("synclive-a");
        let (b, base_b) = test_core("synclive-b");
        let key = test_key();
        a.sync.page_limit.store(60_000, Ordering::Relaxed);
        let id = build(&a, &key, &req(N1), vec![sample()]).unwrap();
        let served = pages(&a, &id, N1);
        assert_eq!(served.len(), 3, "one 55 KiB object per page");
        assert_eq!(served[0]["records"].as_array().unwrap().len(), 1);
        assert!(served[1]["records"].as_array().unwrap().is_empty());
        assert_eq!(served[0]["records"][0]["dev"], format!("live:{N1}"));
        assert_eq!(served[0]["from"]["machineId"], crate::svccore::TEST_MACHINE);
        // Another nonce cannot read this pack's pages.
        assert_eq!(serve(&a, &id, 1, N2).unwrap_err().code, "E_BADPARAM");
        let mut last = Value::Null;
        for p in &served {
            last = import_page(&b, &key, page(p), N1).unwrap();
        }
        assert_eq!(last["done"], true);
        assert_eq!(last["files"], 3);
        let stream_id = last["stream"].as_str().unwrap().to_string();
        let streams = syncstore::streams_for(&b, &[ROOT.to_string()], "sha1");
        assert_eq!(streams.len(), 1);
        let st = &streams[0];
        assert_eq!(st.id, stream_id);
        assert_eq!(st.source, "live");
        assert_eq!(st.files.len(), 3);
        assert!(st.missing.is_empty());
        // The objects decrypt to the original bytes.
        let f = &st.files["src/b.txt"];
        let oid = f.oid.as_ref().unwrap();
        let plan = plan_blob(&key, oid, f.size.unwrap(), f.chunk.unwrap());
        let obj = syncstore::object(&b, &plan.ids[0]).unwrap().unwrap();
        let raw = crate::syncfmt::open_chunk(&key, &plan, 0, &obj).unwrap();
        assert_eq!(raw, sample().blobs[1].1);
        // A missing page leaves its files expired.
        let id2 = build(&a, &key, &req(N2), vec![sample()]).unwrap();
        let served = pages(&a, &id2, N2);
        import_page(&b, &key, page(&served[0]), N2).unwrap();
        let mut last_page = page(&served[2]);
        last_page.next = None;
        let _ = std::fs::remove_dir_all(syncstore::sync_dir(&b).join("cache"));
        import_page(&b, &key, last_page, N2).unwrap();
        let streams = syncstore::streams_for(&b, &[ROOT.to_string()], "sha1");
        assert_eq!(streams[0].missing.len(), 2);
        assert!(streams[0].warning.is_some());
        let _ = std::fs::remove_dir_all(&base_a);
        let _ = std::fs::remove_dir_all(&base_b);
    }

    #[test]
    fn foreign_pages_are_refused() {
        let (a, base_a) = test_core("synclive-c");
        let (b, base_b) = test_core("synclive-d");
        let key = test_key();
        a.sync.page_limit.store(60_000, Ordering::Relaxed);
        let id = build(&a, &key, &req(N1), vec![sample()]).unwrap();
        let served = pages(&a, &id, N1);
        // A page sealed for N1 offered with N2: refused.
        let e = import_page(&b, &key, page(&served[0]), N2).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        // The nonce field rewritten to N2: the records no longer decrypt.
        let mut forged = page(&served[0]);
        forged.nonce = N2.to_string();
        for r in &mut forged.records {
            r.dev = format!("live:{N2}");
        }
        let e = import_page(&b, &key, forged, N2).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        // A later page with a foreign export id.
        import_page(&b, &key, page(&served[0]), N1).unwrap();
        let mut other = page(&served[1]);
        other.export = "00000000000000aa".to_string();
        let e = import_page(&b, &key, other, N1).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        // An object that no record lists.
        let mut extra = page(&served[1]);
        extra.objects.insert("e".repeat(64), STANDARD.encode(b"x"));
        let e = import_page(&b, &key, extra, N1).unwrap_err();
        assert_eq!(e.code, "E_SYNC_DAMAGED");
        // Another key.
        let other_key = SyncKey::from_bytes([7u8; 16]).unwrap();
        let e = import_page(&b, &other_key, page(&served[0]), N1).unwrap_err();
        assert_eq!(e.code, "E_SYNC_KEY");
        let _ = std::fs::remove_dir_all(&base_a);
        let _ = std::fs::remove_dir_all(&base_b);
    }

    #[test]
    fn export_requests_are_checked() {
        let (a, base) = test_core("synclive-e");
        let caller = Caller::test(1, "c1");
        crate::syncstore::test_set_key(&a);
        let code = |p: Value| export(&a, &p, &caller).unwrap_err().code;
        let kid = test_key().kid_hex();
        let p = json!({"tags": [ROOT], "kid": "0000000000000000", "nonce": N1});
        assert_eq!(code(p), "E_SYNC_KEY");
        let p = json!({"tags": [ROOT], "kid": kid, "nonce": "short"});
        assert_eq!(code(p), "E_BADPARAM");
        let p = json!({"tags": ["x"], "kid": kid, "nonce": N1});
        assert_eq!(code(p), "E_BADPARAM");
        let p = json!({"tags": [ROOT], "kid": kid, "nonce": N1});
        assert_eq!(code(p), "E_NOREPO");
        let p = json!({"tags": [ROOT], "kid": kid, "nonce": N1, "cursor": "0000000000000001:1"});
        assert_eq!(code(p), "E_SYNC_EXPIRED");
        // Too much to send directly (a small cap here; 64 MiB in use).
        let dir = base.join("pack");
        let sealed = seal_packs(&test_key(), "live:x", vec![sample()], &dir, 100_000);
        let e = sealed.err().unwrap();
        assert_eq!(e.code, "E_TOOBIG");
        assert!(e.message.contains("(1 MB)"));
        assert!(seal_packs(&test_key(), "live:x", vec![sample()], &dir, 200_000).is_ok());
        // One export is built at a time.
        let guard = Building::start(&a).unwrap();
        assert_eq!(Building::start(&a).err().unwrap().code, "E_BUSY");
        drop(guard);
        assert!(Building::start(&a).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn idle_exports_are_removed() {
        let (a, base) = test_core("synclive-f");
        let key = test_key();
        let id = build(&a, &key, &req(N1), vec![sample()]).unwrap();
        let dir = lock(&a.sync.live).export.as_ref().unwrap().dir.clone();
        assert!(dir.is_dir());
        cleanup(&a);
        assert!(dir.is_dir(), "kept while fresh");
        // Instant cannot go before the boot of the machine: skipped right after a boot.
        if let Some(long_ago) = Instant::now().checked_sub(KEEP) {
            lock(&a.sync.live).export.as_mut().unwrap().touched = long_ago;
            cleanup(&a);
            assert!(!dir.exists());
            assert_eq!(serve(&a, &id, 0, N1).unwrap_err().code, "E_SYNC_EXPIRED");
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
